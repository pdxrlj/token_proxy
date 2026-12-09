use crate::proxy::config::{AppConfig, Candidate, ProviderConfig, RouteConfig};
use crate::proxy::db::{build_finetune_jsonl, spawn_insert, InsertRecord};
use crate::proxy::headers::apply_upstream_response_headers;
use crate::proxy::lb;
use crate::proxy::retry::{ErrorContext, ProxyError};
use crate::proxy::state::{AppState, RequestLog};
use crate::proxy::upstream::{
    call_upstream, detect_cache_hit, extract_cached_tokens, forward_raw, forward_sse,
    UpstreamOutcome,
};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(list_models))
        // 兼容客户端把 base 配成不含 /v1 的情况
        .route("/chat/completions", post(chat_completions))
        .route("/completions", post(chat_completions))
        .route("/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(chat_completions))
        .route("/v1/embeddings", post(chat_completions))
        // 客户端协议兼容层：Claude Code（Anthropic API）与 Codex（Responses API）。
        // 注意 `/v1/responses` 不能映射到 chat_completions——Responses 格式的请求体
        // 发给上游 /chat/completions 必然报错，必须走协议翻译。
        .route("/v1/messages", post(crate::proxy::compat::anthropic::messages))
        .route("/messages", post(crate::proxy::compat::anthropic::messages))
        .route(
            "/v1/messages/count_tokens",
            post(crate::proxy::compat::anthropic::count_tokens),
        )
        .route(
            "/v1/responses",
            post(crate::proxy::compat::responses_api::responses),
        )
        .route(
            "/responses",
            post(crate::proxy::compat::responses_api::responses),
        )
        .route("/v1/{*path}", post(fallback_proxy))
        .with_state(state)
        // 允许任意来源调用（本地代理场景）
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any),
        )
}

async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let cfg = state.config.read();
    Json(serde_json::json!({
        "status": "ok",
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "port": cfg.server.port,
        "providers": cfg.providers.iter().filter(|p| p.enabled).count(),
    }))
}

async fn list_models(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let cfg = state.config.read();
    let mut seen = std::collections::HashSet::new();
    let mut data = Vec::new();
    for p in &cfg.providers {
        if !p.enabled {
            continue;
        }
        for m in &p.models {
            if seen.insert(m.clone()) {
                data.push(serde_json::json!({
                    "id": m,
                    "object": "model",
                    "created": 0,
                    "owned_by": p.id,
                }));
            }
        }
    }
    Json(serde_json::json!({ "object": "list", "data": data }))
}

/// 从请求头中提取客户端令牌。
///
/// 优先 `Authorization: Bearer <token>`；缺失时回落 `x-api-key`
/// （Claude Code 以 ANTHROPIC_API_KEY 方式接入时用该头携带令牌）。
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let from_auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty());
    from_auth.or_else(|| {
        headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    })
}

/// 本地鉴权 + 用户配额校验。
///
/// # 规则
///
/// **严格模式**（`server.require_api_key = true`）：只接受已配置且启用用户的 API Key，
/// 未携带或未登记的 Key 一律 401。要让配额真正生效必须开启此模式。
///
/// **宽松模式**（默认）：
/// 1. 携带了 Key 且命中用户表 → 按 `max_requests` 校验并原子消耗配额，
///    超出上限返回 429；无上限则直接放行。
/// 2. 未命中用户表：
///    - 设置了「本地访问令牌」→ Key 必须与之匹配，否则 401
///    - 未设置 → 当作匿名请求放行
///
///    之所以放行未登记的 Key，是因为多数 OpenAI SDK 连本地代理时也会带上自己的
///    key（如 `sk-...`），若一律拒绝会导致这些客户端全部不可用。
///    代价是配额可被"改用随机 Key"绕过，故需要强制时请开启严格模式。
/// 3. 未携带 Key：同 2 —— 未设置本地令牌时放行且不计配额（即"不携带 Key 不限次数"）。
pub(crate) fn check_auth(state: &AppState, cfg: &AppConfig, headers: &HeaderMap) -> Result<(), ProxyError> {
    let local_key = cfg.server.local_api_key.trim();
    let strict = cfg.server.require_api_key;

    match bearer_token(headers) {
        None => {
            if strict {
                return Err(ProxyError::Unauthorized);
            }
            if local_key.is_empty() {
                Ok(())
            } else {
                Err(ProxyError::Unauthorized)
            }
        }
        Some(token) => {
            // 命中用户表 → 走配额
            if let Some(u) = cfg.users.iter().find(|u| u.enabled && u.key == token) {
                if state.consume_user_quota(&u.id, u.max_requests) {
                    return Ok(());
                }
                let limit = u.max_requests.unwrap_or(0);
                let name = if u.name.trim().is_empty() {
                    u.id.clone()
                } else {
                    u.name.clone()
                };
                return Err(ProxyError::QuotaExceeded(name, limit));
            }

            // 未命中
            if strict {
                return Err(ProxyError::Unauthorized);
            }
            if local_key.is_empty() || token == local_key {
                Ok(())
            } else {
                Err(ProxyError::Unauthorized)
            }
        }
    }
}

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let started = Instant::now();
    let mut log = RequestLog::new();
    log.method = "POST".into();
    log.path = "/v1/chat/completions".into();
    log.model = body
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    log.stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);
    log.tokens_in = estimate_input_tokens(&body);

    // 本地鉴权
    {
        let cfg = state.config.read();
        if let Err(e) = check_auth(&state, &cfg, &headers) {
            return (e.http_status(), Json(e.openai_error())).into_response();
        }
    }

    // 请求开始即推送"进行中"日志（status=0 表示进行中）
    state.metrics.record(log.clone());
    state.emit_log(&log);

    let result = route_and_call(&state, &headers, "/chat/completions", &body, &mut log).await;

    // route_and_call 之外的错误（如 model 缺失）在此补挂结构化详情
    if let Err(e) = &result {
        if log.error_detail.is_none() {
            attach_error(
                &mut log,
                e,
                ErrorContext {
                    endpoint: Some("/chat/completions".to_string()),
                    ..Default::default()
                },
            );
        }
    }

    match result {
        Ok(UpstreamOutcome::Json(out)) => {
            state.metrics.inc_total();
            state.metrics.inc_success();
            state
                .metrics
                .add_latency(started.elapsed().as_millis() as u64);
            log.status = 200;
            log.latency_ms = started.elapsed().as_millis() as u64;
            log.ttfb_ms = Some(log.latency_ms);
            let resp_bytes = serde_json::to_vec(&out.value)
                .map(|b| b.len() as u64)
                .unwrap_or(0);
            log.response_bytes = Some(resp_bytes);
            // 统计请求体大小到 bytes_in（之前始终为 0）
            let req_bytes = serde_json::to_vec(&body)
                .map(|b| b.len() as u64)
                .unwrap_or(0);
            state.metrics.add_bytes(req_bytes, resp_bytes);
            let usage = out.value.get("usage");
            // 用上游返回的真实 prompt_tokens 覆盖估算值
            if let Some(pt) = usage
                .and_then(|u| u.get("prompt_tokens"))
                .and_then(|t| t.as_u64())
            {
                log.tokens_in = Some(pt);
            }
            log.tokens_out = usage
                .and_then(|u| u.get("completion_tokens"))
                .and_then(|t| t.as_u64());
            // 缓存命中检测：基于 usage 中的 cached_tokens 等字段
            let cache_hit = usage.map(|u| detect_cache_hit(u)).unwrap_or(false);
            log.cache_hit = cache_hit;
            let cached_tokens = usage.map(|u| extract_cached_tokens(u)).filter(|v| *v > 0);
            log.cached_tokens = cached_tokens;
            if cache_hit {
                state.metrics.inc_cache_hit();
            }
            state
                .metrics
                .add_tokens(log.tokens_in.unwrap_or(0), log.tokens_out.unwrap_or(0));
            save_to_db(&state, &log, &body, &out.value, false);
            finalize_log(&state, log);
            // 回传上游响应头（x-request-id / 限流余量等），让客户端看到的世界与直连一致
            let mut res = (StatusCode::OK, Json(out.value)).into_response();
            apply_upstream_response_headers(&mut res, &out.headers);
            res
        }
        // 裸 Stream 不应出现在业务层（route_and_call 总会包装成 StreamWithGuard）
        Ok(UpstreamOutcome::Stream(resp)) => {
            let upstream_headers = resp.headers().clone();
            sse_response(
                forward_sse(
                    state.clone(),
                    log.provider.clone().unwrap_or_default(),
                    log.model.clone(),
                    resp,
                    log.id.clone(),
                    body.clone(),
                    log.ts,
                    log.model.clone(),
                    log.upstream_model.clone(),
                    log.provider.clone(),
                    log.tokens_in,
                    None,
                    None,
                ),
                &upstream_headers,
            )
        }
        Ok(UpstreamOutcome::StreamWithGuard { resp, guard }) => {
            // 流式响应：头部返回即视为成功，流内错误走 error 事件
            let provider_name = log.provider.clone().unwrap_or_default();
            let model = log.model.clone();
            let log_id = log.id.clone();
            state.metrics.inc_total();
            state.metrics.inc_success();
            state
                .metrics
                .add_latency(started.elapsed().as_millis() as u64);
            log.status = 200;
            log.latency_ms = started.elapsed().as_millis() as u64;
            log.ttfb_ms = Some(log.latency_ms);
            // 流式存库：把请求体 clone 传入 forward_sse，流结束后异步写入
            let req_body = body.clone();
            let log_ts = log.ts;
            let log_model = log.model.clone();
            let log_upstream_model = log.upstream_model.clone();
            let log_provider = log.provider.clone();
            let log_tokens_in = log.tokens_in;
            // 断流记熔断失败用的 route_key：从在途 guard 透传（与 route_and_call 一致）
            let inflight_key = guard.key().to_string();
            finalize_log(&state, log);
            let upstream_headers = resp.headers().clone();
            sse_response(
                forward_sse(
                    state.clone(),
                    provider_name,
                    model,
                    resp,
                    log_id,
                    req_body,
                    log_ts,
                    log_model,
                    log_upstream_model,
                    log_provider,
                    log_tokens_in,
                    Some(inflight_key),
                    Some(guard),
                ),
                &upstream_headers,
            )
        }
        Err(e) => {
            state.metrics.inc_total();
            state.metrics.inc_failed();
            state
                .metrics
                .add_latency(started.elapsed().as_millis() as u64);
            log.status = e.http_status().as_u16();
            log.latency_ms = started.elapsed().as_millis() as u64;
            log.ttfb_ms = Some(log.latency_ms);
            log.error = Some(e.to_string());
            finalize_log(&state, log);
            let mut res = (e.http_status(), Json(e.openai_error())).into_response();
            // 上游错误也回传其响应头：429 的 retry-after、限流余量、x-request-id 等
            if let Some(h) = e.upstream_headers() {
                apply_upstream_response_headers(&mut res, h);
            }
            res
        }
    }
}

/// 兜底：其它 /v1/* 端点透传到上游（保持 OpenAI 格式）
async fn fallback_proxy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(path): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let mut log = RequestLog::new();
    log.method = "POST".into();
    log.path = format!("/v1/{path}");
    log.model = body
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    log.stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);

    // 本地鉴权
    {
        let cfg = state.config.read();
        if let Err(e) = check_auth(&state, &cfg, &headers) {
            return (e.http_status(), Json(e.openai_error())).into_response();
        }
    }

    let started = Instant::now();
    // 请求开始即推送"进行中"日志（status=0 表示进行中）
    state.metrics.record(log.clone());
    state.emit_log(&log);

    let outcome = route_and_call(&state, &headers, &path, &body, &mut log).await;

    // route_and_call 之外的错误（如 model 缺失）在此补挂结构化详情
    if let Err(e) = &outcome {
        if log.error_detail.is_none() {
            attach_error(
                &mut log,
                e,
                ErrorContext {
                    endpoint: Some(format!("/v1/{path}")),
                    ..Default::default()
                },
            );
        }
    }

    match outcome {
        Ok(UpstreamOutcome::Json(out)) => {
            state.metrics.inc_total();
            state.metrics.inc_success();
            state
                .metrics
                .add_latency(started.elapsed().as_millis() as u64);
            log.status = 200;
            log.latency_ms = started.elapsed().as_millis() as u64;
            log.ttfb_ms = Some(log.latency_ms);
            let resp_bytes = serde_json::to_vec(&out.value)
                .map(|b| b.len() as u64)
                .unwrap_or(0);
            log.response_bytes = Some(resp_bytes);
            // 统计请求体大小到 bytes_in（之前始终为 0）
            let req_bytes = serde_json::to_vec(&body)
                .map(|b| b.len() as u64)
                .unwrap_or(0);
            state.metrics.add_bytes(req_bytes, resp_bytes);
            // 缓存命中检测
            let usage = out.value.get("usage");
            // 用上游返回的真实 token 数覆盖估算值。chat 格式用
            // prompt_tokens / completion_tokens；Images API（gpt-image-1）用
            // input_tokens / output_tokens，兜底端点两种命名都读。
            let usage_num = |name: &str| {
                usage
                    .and_then(|u| u.get(name))
                    .and_then(|t| t.as_u64())
            };
            if let Some(pt) = usage_num("prompt_tokens").or_else(|| usage_num("input_tokens")) {
                log.tokens_in = Some(pt);
            }
            log.tokens_out = usage_num("completion_tokens").or_else(|| usage_num("output_tokens"));
            let cache_hit = usage.map(|u| detect_cache_hit(u)).unwrap_or(false);
            log.cache_hit = cache_hit;
            let cached_tokens = usage
                .map(|u| extract_cached_tokens(u))
                .filter(|val| *val > 0);
            log.cached_tokens = cached_tokens;
            if cache_hit {
                state.metrics.inc_cache_hit();
            }
            state
                .metrics
                .add_tokens(log.tokens_in.unwrap_or(0), log.tokens_out.unwrap_or(0));
            save_to_db(&state, &log, &body, &out.value, false);
            finalize_log(&state, log);
            // 回传上游响应头（x-request-id / 限流余量等）
            let mut res = (StatusCode::OK, Json(out.value)).into_response();
            apply_upstream_response_headers(&mut res, &out.headers);
            res
        }
        // 裸 Stream 不应出现在业务层（route_and_call 总会包装成 StreamWithGuard）
        Ok(UpstreamOutcome::Stream(resp)) => forward_sse(
            state.clone(),
            log.provider.clone().unwrap_or_default(),
            log.model.clone(),
            resp,
            log.id.clone(),
            body.clone(),
            log.ts,
            log.model.clone(),
            log.upstream_model.clone(),
            log.provider.clone(),
            log.tokens_in,
            None,
            None,
        )
        .into_response(),
        Ok(UpstreamOutcome::StreamWithGuard { resp, guard }) => {
            state.metrics.inc_total();
            state.metrics.inc_success();
            state
                .metrics
                .add_latency(started.elapsed().as_millis() as u64);
            log.status = 200;
            log.latency_ms = started.elapsed().as_millis() as u64;
            log.ttfb_ms = Some(log.latency_ms);
            let provider_name = log.provider.clone().unwrap_or_default();
            let model = log.model.clone();
            let log_id = log.id.clone();
            let log_ts = log.ts;
            let log_model = log.model.clone();
            let log_upstream_model = log.upstream_model.clone();
            let log_provider = log.provider.clone();
            let log_tokens_in = log.tokens_in;
            // 断流记熔断失败用的 route_key：从在途 guard 透传（与 route_and_call 一致）
            let inflight_key = guard.key().to_string();
            let req_body = body.clone();
            finalize_log(&state, log);
            let upstream_headers = resp.headers().clone();
            let ct = upstream_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/event-stream")
                .to_string();
            // SSE 流式：走 forward_sse 以统计字节数和 usage
            if ct.contains("text/event-stream") {
                return sse_response(
                    forward_sse(
                        state.clone(),
                        provider_name,
                        model,
                        resp,
                        log_id,
                        req_body,
                        log_ts,
                        log_model,
                        log_upstream_model,
                        log_provider,
                        log_tokens_in,
                        Some(inflight_key),
                        Some(guard),
                    ),
                    &upstream_headers,
                );
            }
            // 非 SSE 流：响应体由 axum 直接消费，此处立即归还在途计数
            drop(guard);
            let mut res = (
                StatusCode::OK,
                [(header::CONTENT_TYPE, ct)],
                forward_raw(resp),
            )
                .into_response();
            apply_upstream_response_headers(&mut res, &upstream_headers);
            res
        }
        Err(e) => {
            state.metrics.inc_total();
            state.metrics.inc_failed();
            state
                .metrics
                .add_latency(started.elapsed().as_millis() as u64);
            log.status = e.http_status().as_u16();
            log.latency_ms = started.elapsed().as_millis() as u64;
            log.ttfb_ms = Some(log.latency_ms);
            log.error = Some(e.to_string());
            finalize_log(&state, log);
            let mut res = (e.http_status(), Json(e.openai_error())).into_response();
            // 上游错误也回传其响应头：429 的 retry-after、限流余量、x-request-id 等
            if let Some(h) = e.upstream_headers() {
                apply_upstream_response_headers(&mut res, h);
            }
            res
        }
    }
}

/// 把 SSE 流包装为响应，并回传上游响应头。
///
/// `content-type` 固定为 `text/event-stream`：SSE 帧由本层重新生成，
/// 上游声明的值透传过来可能与实际的帧格式不符（如 gzip 之类已被解压）。
pub(crate) fn sse_response<S, E>(sse: axum::response::sse::Sse<S>, upstream: &HeaderMap) -> Response
where
    S: futures_util::Stream<Item = Result<axum::response::sse::Event, E>> + Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + Send + 'static,
{
    let mut res = sse.into_response();
    apply_upstream_response_headers(&mut res, upstream);
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    res
}

// ─────────────────────────── 路由上下文 ───────────────────────────

/// 路由上下文：候选列表 + 简化的故障转移配置 + 会话粘性信息。
struct RoutingContext {
    lb_enabled: bool,
    sticky_cfg: crate::proxy::config::StickyConfig,
    retry_cfg: crate::proxy::config::RetryConfig,
    /// 候选列表（已 clone 出 read lock）：(provider, route)
    candidates: Vec<(ProviderConfig, Option<RouteConfig>)>,
    /// 会话标识（粘性路由用；未启用或提取失败时为 None）
    session_key: Option<String>,
}

/// 解析路由上下文：候选路由 + 故障转移/粘性配置。
fn resolve_routing_context(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    body: &serde_json::Value,
    model: &str,
) -> Result<RoutingContext, ProxyError> {
    let cfg = state.config.read();
    let candidates = cfg.resolve_candidates(model);
    if candidates.is_empty() {
        // 区分两种原因，让用户知道该去哪里修：
        // - 完全没配这个模型 → 去路由页添加
        // - 配了但渠道被禁用 → 去渠道页启用
        let known_model = cfg.routes.iter().any(|r| r.model == model)
            || cfg
                .providers
                .iter()
                .any(|p| p.models.iter().any(|m| m == model));
        let e = if known_model {
            ProxyError::RouteNotFound(format!("{model}（已配置，但对应渠道未启用或路由被禁用）"))
        } else {
            ProxyError::RouteNotFound(model.to_string())
        };
        return Err(e);
    }

    let lb_enabled = cfg.load_balance.enabled;
    let sticky_cfg = cfg.load_balance.sticky.clone();
    let retry_cfg = cfg.retry.clone();

    // 提取会话 Key（用于粘性路由）
    let session_key = if sticky_cfg.enabled {
        lb::extract_session_key(headers, body, &sticky_cfg.session_key_source)
    } else {
        None
    };

    // Clone 候选数据出 read lock
    let candidates: Vec<(ProviderConfig, Option<RouteConfig>)> = candidates
        .into_iter()
        .map(|c| (c.provider.clone(), c.route.cloned()))
        .collect();

    Ok(RoutingContext {
        lb_enabled,
        sticky_cfg,
        retry_cfg,
        candidates,
        session_key,
    })
}

/// 把候选表包装为 `Candidate` 视图（供负载均衡选择）。
fn candidate_view(
    candidates: &[(ProviderConfig, Option<RouteConfig>)],
) -> Vec<Candidate<'_>> {
    candidates
        .iter()
        .enumerate()
        .map(|(i, (p, r))| Candidate {
            provider: p,
            route: r.as_ref(),
            index: i,
        })
        .collect()
}

/// 候选的 route_key（`model|provider_id|upstream_model`）。
fn candidate_key(
    model: &str,
    candidate: &(ProviderConfig, Option<RouteConfig>),
) -> String {
    let upstream = candidate
        .1
        .as_ref()
        .map(|r| r.upstream_model.as_str())
        .unwrap_or("");
    lb::route_key(model, &candidate.0.id, upstream)
}

// ─────────────────────────── 失败分类 ───────────────────────────

/// 上游失败的处置方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    /// 请求本身不合法：换渠道也不会成功，直接返回客户端
    Request,
    /// 上游临时性故障（限流 / 无响应 / 拒绝连接 / 5xx）：冷却 + 切换，可低频重试
    Transient,
    /// 上游节点配置性问题（认证 / 余额 / 模型不存在等）：冷却 + 切换，但不做低频重试
    NodeConfig,
}

/// 对错误分类。
fn classify_failure(e: &ProxyError) -> FailureKind {
    match e {
        ProxyError::Network(_) | ProxyError::Timeout(_) => FailureKind::Transient,
        ProxyError::Upstream { status, .. } => match *status {
            // 请求参数类：同一条请求换渠道也不会成功
            400 | 405 | 409 | 413 | 415 | 422 => FailureKind::Request,
            // 上游临时性故障
            408 | 425 | 429 | 500..=599 => FailureKind::Transient,
            // 该渠道的 Key / 余额 / 模型权限问题：换渠道有机会成功
            401 | 402 | 403 | 404 => FailureKind::NodeConfig,
            _ => FailureKind::Transient,
        },
        // 其它错误（路由不存在 / 鉴权 / 配额 / IO）不属于上游故障
        _ => FailureKind::Request,
    }
}

/// 全部上游不可用时的低频重试上限（内部固定参数，避免无限等待）。
const MAX_ALL_FAILED_RETRIES: u32 = 3;

/// 全部上游不可用时，按「累计请求最少 → 平均响应最快 → 索引最小」挑选节点。
fn pick_degraded_candidate(
    state: &AppState,
    model: &str,
    candidates: &[(ProviderConfig, Option<RouteConfig>)],
) -> usize {
    let mut best = 0usize;
    let mut best_key = (u64::MAX, u64::MAX);
    for (i, candidate) in candidates.iter().enumerate() {
        let key = candidate_key(model, candidate);
        let usage = lb::usage_count(state, &key);
        // 无延迟样本视为最慢（u64::MAX）；有样本按 EWMA 平均耗时比较
        let latency = lb::avg_latency_ms(state, &key).unwrap_or(u64::MAX);
        if (usage, latency) < best_key {
            best_key = (usage, latency);
            best = i;
        }
    }
    best
}

// ─────────────────────────── 路由主循环 ───────────────────────────

/// 路由 + 故障转移循环（简化版）。
///
/// # 流程
/// 1. 在"未冷却"的候选里按加权轮询选一个（粘性命中优先）；
/// 2. 调用上游，成功即返回；
/// 3. 失败时按错误分类处理：
///    - 请求类错误（400/422 等）→ 直接返回客户端（重试无意义）；
///    - 上游故障 → 该候选进入冷却，**立即切换**到下一个可用候选；
/// 4. 全部候选不可用 → 按「累计请求最少 + 平均响应最快」挑一个节点，
///    以 `all_failed_retry_interval_secs` 低频等待后重试（最多 [`MAX_ALL_FAILED_RETRIES`] 次）；
/// 5. 全程受 `total_timeout_secs` 总时限约束，超时返回最后一次错误。
pub(crate) async fn route_and_call(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    path: &str,
    body: &serde_json::Value,
    log: &mut RequestLog,
) -> Result<UpstreamOutcome, ProxyError> {
    let model = body
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| ProxyError::BadRequest("model is required".into()))?;

    // ── 1. 解析候选与配置 ──
    let ctx = resolve_routing_context(state, headers, body, model)?;
    let RoutingContext {
        lb_enabled,
        sticky_cfg,
        retry_cfg,
        candidates,
        session_key,
    } = ctx;

    let total_candidates = candidates.len();
    let deadline = Instant::now() + Duration::from_secs(retry_cfg.total_timeout_secs.max(1));
    let cooldown_secs = retry_cfg.cooldown_secs;
    let retry_interval = Duration::from_secs(retry_cfg.all_failed_retry_interval_secs.max(1));

    // 本请求内已尝试过的候选：正常选择时跳过（它们已进入冷却），
    // 避免同一请求反复撞同一节点；进入"全部故障"低频重试阶段后按评分重新挑。
    let mut tried: Vec<usize> = Vec::with_capacity(total_candidates);
    let mut attempts: u32 = 0;
    let mut degraded_retries: u32 = 0;
    // 是否出现过"临时性故障"：全部节点只剩配置类错误（401/404 等）时无需低频重试
    let mut saw_transient = false;
    let mut last_ctx = ErrorContext::default();
    let mut last_error: Option<ProxyError> = None;

    let fail = |e: ProxyError,
                ctx: &ErrorContext,
                log: &mut RequestLog|
     -> Result<UpstreamOutcome, ProxyError> {
        attach_error(log, &e, ctx.clone());
        Err(e)
    };

    loop {
        // 总时限兜底：即使候选/冷却状态复杂，也保证请求在有限时间内结束
        if Instant::now() >= deadline {
            let e = last_error.unwrap_or_else(|| {
                ProxyError::Timeout(format!(
                    "单个请求总耗时超过 {}s 上限",
                    retry_cfg.total_timeout_secs
                ))
            });
            return fail(e, &last_ctx, log);
        }

        // ── 2. 选择候选 ──
        let healthy: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(i, candidate)| {
                !tried.contains(i) && !lb::is_cooling(state, &candidate_key(model, candidate))
            })
            .map(|(i, _)| i)
            .collect();

        let current_idx = if !healthy.is_empty() {
            // 正常路径：多候选用加权轮询（含粘性），单候选直接使用
            if lb_enabled && healthy.len() > 1 {
                let view = candidate_view(&candidates);
                lb::select(
                    state,
                    &view,
                    model,
                    session_key.as_deref(),
                    &sticky_cfg,
                    Some(&healthy),
                )
                .unwrap_or(healthy[0])
            } else {
                healthy[0]
            }
        } else {
            // ── 3. 全部候选不可用：低频等待重试 ──
            // 只有"临时性故障"才值得等待重试；全是配置类错误时直接返回，
            // 避免让客户端白等一个冷却周期。
            if degraded_retries >= MAX_ALL_FAILED_RETRIES || !saw_transient {
                let e = last_error
                    .unwrap_or_else(|| ProxyError::CircuitOpen("全部上游冷却中".into()));
                return fail(e, &last_ctx, log);
            }
            let idx = pick_degraded_candidate(state, model, &candidates);
            let key = candidate_key(model, &candidates[idx]);
            // 至少等到冷却结束，并保持低频节奏（避免频繁轮询进一步触发限流）
            let wait = Duration::from_secs(lb::cooldown_remaining_secs(state, &key))
                .max(retry_interval);
            if Instant::now() + wait >= deadline {
                // 剩余总时限不够再试一次：直接返回最后一次错误，避免无效等待
                let e = last_error
                    .unwrap_or_else(|| ProxyError::CircuitOpen("全部上游冷却中".into()));
                return fail(e, &last_ctx, log);
            }
            warn!(
                provider = %candidates[idx].0.id,
                model = %model,
                wait_secs = wait.as_secs(),
                "all candidates unavailable, degraded retry after cooldown"
            );
            tokio::time::sleep(wait).await;
            degraded_retries += 1;
            // 低频阶段允许重新尝试此前失败的候选（冷却已结束或被主动放行）
            tried.clear();
            idx
        };

        let (provider, route) = &candidates[current_idx];
        let body = apply_overrides(body, route.as_ref());

        log.provider = Some(provider.name.clone());
        log.provider_id = Some(provider.id.clone());
        // 记录实际转发给上游的模型名（经 upstream_model 改写后）
        if let Some(m) = body.get("model").and_then(|m| m.as_str()) {
            if m != model {
                log.upstream_model = Some(m.to_string());
            }
        }

        let route_key = candidate_key(model, &candidates[current_idx]);
        last_ctx = ErrorContext {
            provider: Some(provider.name.clone()),
            provider_id: Some(provider.id.clone()),
            upstream_model: route
                .as_ref()
                .map(|r| r.upstream_model.clone())
                .filter(|u| !u.is_empty()),
            endpoint: Some(provider.endpoint(path)),
            candidates_tried: Some(tried.len().max(1)),
            total_candidates: Some(total_candidates),
            retries: Some(attempts.saturating_sub(1)),
            consecutive_failures: None,
            cooldown_remaining_secs: Some(lb::cooldown_remaining_secs(state, &route_key)),
        };

        // ── 4. 调用上游 ──
        attempts += 1;
        if attempts > 1 {
            state.metrics.inc_retries();
            log.retries = attempts - 1;
            state.metrics.record(log.clone());
            state.emit_log(log);
        }
        lb::record_usage(state, &route_key);
        let inflight = lb::InFlightGuard::new(state.clone(), &route_key);
        let started = Instant::now();
        // 单次调用超时封顶：不超过渠道配置，也不超过请求剩余总时限
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_cap = Duration::from_secs(provider.timeout_secs.max(30)).min(remaining);

        match call_upstream(state, provider, path, body, headers, timeout_cap).await {
            Ok(outcome) => {
                lb::clear_cooldown(state, &route_key);
                lb::record_latency(state, &route_key, started.elapsed().as_millis() as u64);
                if sticky_cfg.enabled {
                    if let Some(key) = session_key.as_deref() {
                        let cand = Candidate {
                            provider,
                            route: route.as_ref(),
                            index: current_idx,
                        };
                        lb::record_sticky(state, key, current_idx, &cand, model);
                    }
                }
                log.retries = attempts.saturating_sub(1);
                if matches!(outcome, UpstreamOutcome::Stream(_)) {
                    // 流式：guard 随 SSE 流转移，在流真正结束时归还在途计数
                    return Ok(UpstreamOutcome::StreamWithGuard {
                        resp: match outcome {
                            UpstreamOutcome::Stream(r) => r,
                            _ => unreachable!(),
                        },
                        guard: inflight,
                    });
                }
                inflight.release();
                return Ok(outcome);
            }
            Err(e) => {
                drop(inflight);
                let kind = classify_failure(&e);
                if kind == FailureKind::Request {
                    // 请求本身不合法：换渠道也不会成功，直接返回客户端
                    return fail(e, &last_ctx, log);
                }
                if kind == FailureKind::Transient {
                    saw_transient = true;
                }
                if !tried.contains(&current_idx) {
                    tried.push(current_idx);
                }
                // 冷却该上游：后续请求会跳过它；本请求立即切换到其它健康候选
                lb::mark_cooldown(state, &route_key, cooldown_secs);
                // 错误详情里同步最新的候选/冷却信息，便于前端定位
                last_ctx.cooldown_remaining_secs = Some(cooldown_secs);
                last_ctx.candidates_tried = Some(tried.len().max(1));
                last_ctx.retries = Some(attempts.saturating_sub(1));
                warn!(
                    provider = %provider.id,
                    model = %model,
                    error = %e,
                    cooldown_secs,
                    "upstream failed, cooling down and failing over"
                );
                last_error = Some(e);
                // 回到循环顶部：还有可用候选则立即切换，否则进入低频重试
            }
        }
    }
}

/// 为请求日志附加结构化错误详情。
///
/// 所有失败出口统一走这里，保证 `error`（简短文本）与 `error_detail`（结构化）
/// 成对写入，前端详情弹窗才能展示完整的诊断信息。
pub(crate) fn attach_error(log: &mut RequestLog, e: &ProxyError, ctx: ErrorContext) {
    log.error = Some(e.to_string());
    log.error_detail = Some(e.to_detail(ctx));
}

/// 路由参数改写：`upstream_model` 覆盖 `model` 字段，`route.overrides` 覆盖其余字段。
///
/// 应用顺序：先 `upstream_model`，再 `overrides`（后者可进一步覆盖任意字段，包括 model）。
fn apply_overrides(
    body: &serde_json::Value,
    route: Option<&crate::proxy::config::RouteConfig>,
) -> serde_json::Value {
    let mut b = body.clone();
    if let Some(r) = route {
        if let Some(obj) = b.as_object_mut() {
            // 先应用 upstream_model（非空时改写请求体的 model）
            if !r.upstream_model.is_empty() {
                obj.insert(
                    "model".into(),
                    serde_json::Value::String(r.upstream_model.clone()),
                );
            }
            // 再合并 overrides（可进一步覆盖任意字段，包括 model）
            for (k, v) in &r.overrides {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    b
}

fn estimate_input_tokens(body: &serde_json::Value) -> Option<u64> {
    // 粗略估计：JSON 字节数 / 4
    body.to_string().len().checked_div(4).map(|v| v as u64)
}

pub(crate) fn finalize_log(state: &Arc<AppState>, log: RequestLog) {
    state.metrics.record(log.clone());
    state.emit_log(&log);
}

/// 把成功请求的 prompt + completion 存入 SQLite（用于数据存储）
pub(crate) fn save_to_db(
    state: &Arc<AppState>,
    log: &RequestLog,
    request_body: &serde_json::Value,
    response_body: &serde_json::Value,
    stream: bool,
) {
    let db = match state.db.lock().clone() {
        Some(db) => db,
        None => return,
    };
    let req_str = serde_json::to_string(request_body).unwrap_or_default();
    let resp_str = serde_json::to_string(response_body).unwrap_or_default();
    let finetune = build_finetune_jsonl(request_body, response_body, stream);
    spawn_insert(
        db,
        InsertRecord {
            ts: log.ts,
            model: log.model.clone(),
            upstream_model: log.upstream_model.clone(),
            provider: log.provider.clone(),
            stream,
            tokens_in: log.tokens_in,
            tokens_out: log.tokens_out,
            cache_hit: log.cache_hit,
            cached_tokens: log.cached_tokens,
            request_body: req_str,
            response_body: resp_str,
            finetune_jsonl: finetune,
        },
    );
}
