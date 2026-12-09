//! 负载均衡选择器：从候选路由中按加权轮询选一个，并维护运行时统计。
//!
//! 设计原则（与简化后的故障转移流程配套）：
//! - **正常选择**：只在"未冷却"的候选中按加权轮询（SWRR）分配，权重取 `route.weight`
//! - **粘性命中**：同一会话优先复用上次成功的上游（目标冷却中/配置变更时自动重选）
//! - **冷却表**：上游失败后由 `api` 写入冷却截止时刻，本模块负责查询/清理
//! - **运行统计**：累计请求次数（全部故障时挑"最少使用"节点）与 EWMA 延迟（挑"最快"节点）
//!
//! 这里不再有策略枚举、慢启动、熔断状态机等复杂状态判断。

use crate::proxy::config::{Candidate, StickyConfig};
use crate::proxy::state::{AppState, StickyEntry};
use axum::http::HeaderMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::debug;

// ─────────────────────────── 路由标识 ───────────────────────────

/// 生成路由唯一标识：`{model}|{provider_id}|{upstream_model}`。
pub fn route_key(model: &str, provider_id: &str, upstream_model: &str) -> String {
    format!("{model}|{provider_id}|{upstream_model}")
}

/// 从候选路由中提取 `route_key`（upstream_model 为空时取空串）。
pub fn route_key_for_candidate(model: &str, candidate: &Candidate<'_>) -> String {
    let upstream_model = candidate
        .route
        .map(|r| r.upstream_model.as_str())
        .unwrap_or("");
    route_key(model, &candidate.provider.id, upstream_model)
}

// ─────────────────────────── 冷却表 ───────────────────────────

/// 候选是否处于冷却中（冷却到期即视为可用）。
pub fn is_cooling(state: &AppState, key: &str) -> bool {
    state
        .cooldowns
        .get(key)
        .map(|until| *until > Instant::now())
        .unwrap_or(false)
}

/// 冷却剩余秒数（向上取整）；0 表示未冷却。
pub fn cooldown_remaining_secs(state: &AppState, key: &str) -> u64 {
    state
        .cooldowns
        .get(key)
        .map(|until| {
            let now = Instant::now();
            if *until <= now {
                0
            } else {
                let d = *until - now;
                d.as_secs() + u64::from(d.subsec_nanos() > 0)
            }
        })
        .unwrap_or(0)
}

/// 标记某个路由进入冷却（已冷却时取较晚的截止时刻，不会被并发请求缩短）。
pub fn mark_cooldown(state: &AppState, key: &str, secs: u64) {
    if secs == 0 {
        return;
    }
    let until = Instant::now() + Duration::from_secs(secs);
    state
        .cooldowns
        .entry(key.to_string())
        .and_modify(|cur| {
            if until > *cur {
                *cur = until;
            }
        })
        .or_insert(until);
}

/// 清除冷却（成功请求后调用）。
pub fn clear_cooldown(state: &AppState, key: &str) {
    state.cooldowns.remove(key);
}

// ─────────────────────────── 运行统计 ───────────────────────────

/// 记录一次对上游的请求（累计使用次数），返回累计值。
pub fn record_usage(state: &AppState, key: &str) -> u64 {
    state
        .route_usage
        .entry(key.to_string())
        .or_insert_with(|| std::sync::atomic::AtomicU64::new(0))
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

/// 累计请求次数。
pub fn usage_count(state: &AppState, key: &str) -> u64 {
    state
        .route_usage
        .get(key)
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(0)
}

/// EWMA 平均响应耗时（毫秒）；无样本时为 `None`。
pub fn avg_latency_ms(state: &AppState, key: &str) -> Option<u64> {
    state.route_latency.get(key).and_then(|s| {
        if s.sample_count() > 0 {
            Some(s.avg_ms())
        } else {
            None
        }
    })
}

/// 记录一次成功请求的延迟样本。
pub fn record_latency(state: &AppState, key: &str, latency_ms: u64) {
    state
        .route_latency
        .entry(key.to_string())
        .or_insert_with(crate::proxy::state::RouteLatencyStats::new)
        .record_latency(latency_ms);
}

// ─────────────────────────── 主选择入口 ───────────────────────────

/// 从候选列表中选择一个索引（相对传入的完整候选列表）。
///
/// # 选择顺序
/// 1. **粘性优先**：命中且目标在 `eligible` 内 → 直接复用
/// 2. **加权轮询**：在 `eligible` 子集上按 `route.weight` 做平滑加权轮询
///
/// # 参数
/// - `eligible`：本轮可参与选择的候选索引（已过滤冷却中的候选）；`None` 表示不过滤
pub fn select(
    state: &AppState,
    candidates: &[Candidate<'_>],
    model: &str,
    session_key: Option<&str>,
    sticky_cfg: &StickyConfig,
    eligible: Option<&[usize]>,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }

    let pool: Vec<usize> = match eligible {
        Some(e) => e.to_vec(),
        None => (0..candidates.len()).collect(),
    };
    if pool.is_empty() {
        return None;
    }
    if pool.len() == 1 {
        return Some(pool[0]);
    }

    // 1. 粘性优先（命中且目标可参与选择时直接复用）
    if sticky_cfg.enabled {
        if let Some(key) = session_key {
            if let Some(idx) = lookup_sticky(state, key, candidates, sticky_cfg, model) {
                if pool.contains(&idx) {
                    return Some(idx);
                }
                // 粘性目标已冷却：视为未命中，走轮询重选
            }
        }
    }

    // 2. 加权轮询
    let subset: Vec<Candidate<'_>> = pool.iter().map(|&i| candidates[i]).collect();
    let pos = smooth_weighted_round_robin(state, &subset, model)?;
    let orig = pool[pos];

    // 3. 记录粘性（记录完整列表索引，下次校验 route_key 用）
    if sticky_cfg.enabled {
        if let Some(key) = session_key {
            record_sticky(state, key, orig, &candidates[orig], model);
        }
    }

    Some(orig)
}

// ─────────────────────────── 粘性会话 ───────────────────────────

/// 粘性映射的存储键：session_key 与 model 组合。
///
/// 同一会话常会请求多个模型（主模型 + 小模型摘要等），按会话 + 模型各存一条，
/// 互不覆盖。
fn sticky_map_key(session_key: &str, model: &str) -> String {
    format!("{session_key}\n{model}")
}

/// 查找粘性映射，命中且未过期时返回候选索引。
fn lookup_sticky(
    state: &AppState,
    session_key: &str,
    candidates: &[Candidate<'_>],
    sticky_cfg: &StickyConfig,
    model: &str,
) -> Option<usize> {
    enum Verdict {
        Hit(usize),
        Expired,
        Stale,
    }

    let map_key = sticky_map_key(session_key, model);
    let verdict = match state.sticky_sessions.get_mut(&map_key) {
        None => return None,
        Some(mut entry) => {
            if entry.created_at.elapsed().as_secs() >= sticky_cfg.ttl_secs {
                Verdict::Expired
            } else if entry.candidate_index >= candidates.len() {
                Verdict::Stale
            } else {
                let expected = route_key_for_candidate(model, &candidates[entry.candidate_index]);
                if entry.route_key != expected {
                    Verdict::Stale
                } else {
                    // 命中即续期（滑动过期）
                    entry.created_at = Instant::now();
                    Verdict::Hit(entry.candidate_index)
                }
            }
        }
    };

    if matches!(verdict, Verdict::Expired | Verdict::Stale) {
        state.sticky_sessions.remove(&map_key);
        return None;
    }

    let index = match verdict {
        Verdict::Hit(i) => i,
        _ => unreachable!(),
    };

    debug!(session_key = %session_key, index = index, "sticky session hit");
    Some(index)
}

/// 将选中结果写入粘性映射（按会话 + 模型各存一条）。
pub fn record_sticky(
    state: &AppState,
    session_key: &str,
    index: usize,
    candidate: &Candidate<'_>,
    model: &str,
) {
    state.sticky_sessions.insert(
        sticky_map_key(session_key, model),
        StickyEntry {
            candidate_index: index,
            route_key: route_key_for_candidate(model, candidate),
            created_at: Instant::now(),
        },
    );
}

// ─────────────────────────── 加权轮询（SWRR） ───────────────────────────

/// SWRR 平滑加权轮询（Nginx 算法）。
///
/// 每轮：`cw[i] += w[i]`；取 `cw` 最大者（并列取靠前者）；`cw[winner] -= Σw`。
/// 分配序列均匀无突发、权重感知、候选集热变化时自然过渡。
fn smooth_weighted_round_robin(
    state: &AppState,
    candidates: &[Candidate<'_>],
    model: &str,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }

    let weights: Vec<i64> = candidates
        .iter()
        .map(|c| c.route.map(|r| r.weight).unwrap_or(1).max(1) as i64)
        .collect();
    let total: i64 = weights.iter().sum();
    if total <= 0 {
        return Some(0);
    }

    // 整轮「累加 → 取最大 → 减 total」在同一把锁内完成，保证并发下序列不乱
    let mut swrr = state.swrr_weights.lock();

    let mut winner = 0;
    let mut winner_cw = i64::MIN;
    for (i, c) in candidates.iter().enumerate() {
        let key = route_key_for_candidate(model, c);
        let cw = swrr.entry(key).or_insert(0);
        *cw += weights[i];
        if *cw > winner_cw {
            winner_cw = *cw;
            winner = i;
        }
    }

    let winner_key = route_key_for_candidate(model, &candidates[winner]);
    if let Some(cw) = swrr.get_mut(&winner_key) {
        *cw -= total;
    }

    Some(winner)
}

// ─────────────────────────── 会话 Key 提取 ───────────────────────────

/// 从请求中提取会话标识（header / body 字段 / 消息哈希）。
pub fn extract_session_key(
    headers: &HeaderMap,
    body: &serde_json::Value,
    source: &crate::proxy::config::SessionKeySource,
) -> Option<String> {
    use crate::proxy::config::SessionKeySource;
    match source {
        SessionKeySource::Header(name) => headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        SessionKeySource::BodyField(field) => body
            .get(field)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        SessionKeySource::FirstUserMessage => {
            body.get("messages")
                .and_then(|m| m.as_array())
                .and_then(|msgs| {
                    msgs.iter()
                        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
                })
                .and_then(|m| m.get("content"))
                .and_then(|c| {
                    c.as_str().or_else(|| {
                        c.as_array().and_then(|arr| {
                            arr.iter()
                                .find_map(|p| p.get("text").and_then(|t| t.as_str()))
                        })
                    })
                })
                .map(|s| hash_str(s))
        }
        SessionKeySource::MessagesHash => body.get("messages").map(|m| hash_str(&m.to_string())),
    }
}

/// 用 `DefaultHasher` 对字符串做哈希，返回 16 位十六进制。
fn hash_str(s: &str) -> String {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

// ─────────────────────────── 在途统计 ───────────────────────────

/// 在途请求计数 +1。
pub fn inc_in_flight(state: &AppState, key: &str) {
    state
        .in_flight
        .entry(key.to_string())
        .or_insert_with(|| std::sync::atomic::AtomicU64::new(0))
        .fetch_add(1, Ordering::Relaxed);
}

/// 在途请求计数 -1（饱和减法，异常重复归还不下溢）。
pub fn dec_in_flight(state: &AppState, key: &str) {
    if let Some(counter) = state.in_flight.get(key) {
        counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            })
            .ok();
    }
}

/// 在途计数 RAII guard：构造时 +1，析构时 -1。
///
/// 流式请求的 guard 随 SSE 流转移到后台任务，在流真正结束时才归还。
pub struct InFlightGuard {
    state: Option<std::sync::Arc<AppState>>,
    key: String,
}

impl InFlightGuard {
    pub fn new(state: std::sync::Arc<AppState>, key: &str) -> Self {
        inc_in_flight(&state, key);
        Self {
            state: Some(state),
            key: key.to_string(),
        }
    }

    /// 本 guard 对应的 route_key（`model|provider_id|upstream_model`）。
    pub fn key(&self) -> &str {
        &self.key
    }

    /// 立即归还计数（之后析构不再重复归还）。
    pub fn release(mut self) {
        if let Some(state) = self.state.take() {
            dec_in_flight(&state, &self.key);
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            dec_in_flight(&state, &self.key);
        }
    }
}

// ─────────────────────────── 后台清理 ───────────────────────────

/// 启动后台定时任务，每 60 秒清理过期的 sticky 会话、失效的 SWRR 条目与冷却表。
pub fn spawn_sticky_cleanup(state: std::sync::Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            let (ttl_secs, valid_keys) = {
                let cfg = state.config.read();
                (cfg.load_balance.sticky.ttl_secs, valid_route_keys(&cfg))
            };
            let now = Instant::now();
            state
                .sticky_sessions
                .retain(|_, entry| now.duration_since(entry.created_at).as_secs() < ttl_secs);

            // 回收失效的 SWRR 条目与已到期的冷却记录
            {
                let mut swrr = state.swrr_weights.lock();
                swrr.retain(|k, _| valid_keys.contains(k));
                if swrr.len() > SWRR_MAP_MAX {
                    swrr.clear();
                }
            }
            state.cooldowns.retain(|k, until| {
                valid_keys.contains(k) && *until > now
            });
            state
                .route_usage
                .retain(|k, _| valid_keys.contains(k));
        }
    })
}

/// 当前配置可能产生的全部 route_key 集合（清理用）。
fn valid_route_keys(cfg: &crate::proxy::config::AppConfig) -> std::collections::HashSet<String> {
    let mut keys = std::collections::HashSet::new();
    for r in &cfg.routes {
        keys.insert(route_key(&r.model, &r.provider, &r.upstream_model));
    }
    for p in &cfg.providers {
        for m in &p.models {
            keys.insert(route_key(m, &p.id, ""));
        }
    }
    keys
}

/// `swrr_weights` 条目数上限；超过后整体清空重建，防止无界增长。
const SWRR_MAP_MAX: usize = 4096;

// ─────────────────────────── 单元测试 ───────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::config::{
        AppConfig, LoadBalanceConfig, ProviderConfig, RouteConfig, SessionKeySource,
    };
    use crate::proxy::state::AppState;
    use std::path::PathBuf;

    fn make_state() -> AppState {
        AppState::new(AppConfig::default(), PathBuf::from("/tmp/test.json"))
    }

    fn make_candidates<'a>(cfg: &'a AppConfig, model: &'a str) -> Vec<Candidate<'a>> {
        cfg.resolve_candidates(model)
    }

    fn two_providers() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.providers = vec![
            ProviderConfig {
                id: "a".into(),
                models: vec!["m".into()],
                ..ProviderConfig::demo()
            },
            ProviderConfig {
                id: "b".into(),
                models: vec!["m".into()],
                ..ProviderConfig::demo()
            },
        ];
        cfg
    }

    fn sticky_cfg(enabled: bool) -> StickyConfig {
        StickyConfig {
            enabled,
            session_key_source: SessionKeySource::Header("x-session-id".into()),
            ttl_secs: 1800,
        }
    }

    #[test]
    fn round_robin_cycles() {
        let cfg = two_providers();
        let state = make_state();
        let candidates = make_candidates(&cfg, "m");
        assert_eq!(candidates.len(), 2);

        let lb = sticky_cfg(false);
        let i1 = select(&state, &candidates, "m", None, &lb, None).unwrap();
        let i2 = select(&state, &candidates, "m", None, &lb, None).unwrap();
        let i3 = select(&state, &candidates, "m", None, &lb, None).unwrap();
        assert_ne!(i1, i2);
        assert_eq!(i1, i3);
    }

    #[test]
    fn sticky_session_hits_same_upstream() {
        let cfg = two_providers();
        let state = make_state();
        let candidates = make_candidates(&cfg, "m");
        let lb = sticky_cfg(true);

        let i1 = select(&state, &candidates, "m", Some("sess-1"), &lb, None).unwrap();
        let i2 = select(&state, &candidates, "m", Some("sess-1"), &lb, None).unwrap();
        assert_eq!(i1, i2, "sticky session should hit same upstream");
    }

    #[test]
    fn swrr_weighted_distribution_exact() {
        // 权重 9:1 → SWRR 每 10 次恰好 9:1
        let mut cfg = two_providers();
        cfg.routes = vec![
            RouteConfig {
                model: "m".into(),
                provider: "a".into(),
                weight: 9,
                ..Default::default()
            },
            RouteConfig {
                model: "m".into(),
                provider: "b".into(),
                weight: 1,
                ..Default::default()
            },
        ];
        let state = make_state();
        let candidates = make_candidates(&cfg, "m");
        let lb = sticky_cfg(false);

        let mut a_count = 0;
        for _ in 0..10 {
            let idx = select(&state, &candidates, "m", None, &lb, None).unwrap();
            if candidates[idx].provider.id == "a" {
                a_count += 1;
            }
        }
        assert_eq!(a_count, 9, "SWRR 权重 9:1 应在 10 次内恰好分配 9:1");
    }

    #[test]
    fn select_restricted_to_eligible() {
        // 候选 [a, b, c]，b 冷却中（eligible=[0,2]）→ 选择永远不落到 b
        let mut cfg = AppConfig::default();
        cfg.providers = vec![
            ProviderConfig {
                id: "a".into(),
                models: vec!["m".into()],
                ..ProviderConfig::demo()
            },
            ProviderConfig {
                id: "b".into(),
                models: vec!["m".into()],
                ..ProviderConfig::demo()
            },
            ProviderConfig {
                id: "c".into(),
                models: vec!["m".into()],
                ..ProviderConfig::demo()
            },
        ];
        let state = make_state();
        let candidates = make_candidates(&cfg, "m");
        assert_eq!(candidates.len(), 3);

        mark_cooldown(&state, &route_key("m", "b", ""), 60);
        assert!(is_cooling(&state, &route_key("m", "b", "")));

        let lb = sticky_cfg(false);
        let eligible = [0usize, 2];
        for _ in 0..20 {
            let idx = select(&state, &candidates, "m", None, &lb, Some(&eligible)).unwrap();
            assert_ne!(candidates[idx].provider.id, "b", "冷却候选不应被选中");
        }

        // 粘性指向已冷却的 b：命中但不在 eligible 内 → 视为未命中重选
        let sticky_lb = sticky_cfg(true);
        state.sticky_sessions.insert(
            sticky_map_key("sess-b", "m"),
            crate::proxy::state::StickyEntry {
                candidate_index: 1,
                route_key: route_key("m", "b", ""),
                created_at: Instant::now(),
            },
        );
        let idx = select(
            &state,
            &candidates,
            "m",
            Some("sess-b"),
            &sticky_lb,
            Some(&eligible),
        )
        .unwrap();
        assert_ne!(candidates[idx].provider.id, "b", "粘性目标冷却中应重选");
    }

    #[test]
    fn cooldown_helpers_work() {
        let state = make_state();
        let key = route_key("m", "p", "");
        assert!(!is_cooling(&state, &key));
        assert_eq!(cooldown_remaining_secs(&state, &key), 0);

        mark_cooldown(&state, &key, 30);
        assert!(is_cooling(&state, &key));
        let remaining = cooldown_remaining_secs(&state, &key);
        assert!((29..=30).contains(&remaining), "剩余冷却约 30s：{remaining}");

        // 重复标记只延不缩
        mark_cooldown(&state, &key, 5);
        assert!(cooldown_remaining_secs(&state, &key) >= 29);

        clear_cooldown(&state, &key);
        assert!(!is_cooling(&state, &key));
    }

    #[test]
    fn usage_and_latency_stats() {
        let state = make_state();
        let key = route_key("m", "p", "");
        assert_eq!(usage_count(&state, &key), 0);
        assert!(avg_latency_ms(&state, &key).is_none());

        assert_eq!(record_usage(&state, &key), 1);
        assert_eq!(record_usage(&state, &key), 2);
        assert_eq!(usage_count(&state, &key), 2);

        record_latency(&state, &key, 120);
        assert_eq!(avg_latency_ms(&state, &key), Some(120));
    }

    #[test]
    fn dec_in_flight_never_underflows() {
        let state = make_state();
        let key = route_key("m", "p", "");
        dec_in_flight(&state, &key);
        dec_in_flight(&state, &key);
        inc_in_flight(&state, &key);
        dec_in_flight(&state, &key);
        dec_in_flight(&state, &key);
        let v = state
            .in_flight
            .get(&key)
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(0);
        assert_eq!(v, 0, "在途计数不应下溢");
    }

    #[test]
    fn sticky_miss_when_route_key_stale() {
        let cfg = two_providers();
        let state = make_state();
        let candidates = make_candidates(&cfg, "m");

        state.sticky_sessions.insert(
            sticky_map_key("sess-x", "m"),
            crate::proxy::state::StickyEntry {
                candidate_index: 1,
                route_key: "m|stale-provider|".into(),
                created_at: Instant::now(),
            },
        );

        let lb = sticky_cfg(true);
        let idx = select(&state, &candidates, "m", Some("sess-x"), &lb, None).unwrap();
        let entry = state
            .sticky_sessions
            .get(&sticky_map_key("sess-x", "m"))
            .unwrap();
        assert_eq!(
            entry.candidate_index, idx,
            "stale sticky entry should be re-selected and overwritten"
        );
        assert_eq!(
            entry.route_key,
            route_key_for_candidate("m", &candidates[idx])
        );
    }

    #[test]
    fn sticky_hit_renews_ttl() {
        let cfg = two_providers();
        let state = make_state();
        let candidates = make_candidates(&cfg, "m");

        let old = Instant::now() - Duration::from_secs(100);
        state.sticky_sessions.insert(
            sticky_map_key("sess-r", "m"),
            crate::proxy::state::StickyEntry {
                candidate_index: 0,
                route_key: route_key("m", "a", ""),
                created_at: old,
            },
        );

        let lb = sticky_cfg(true);
        let idx = select(&state, &candidates, "m", Some("sess-r"), &lb, None).unwrap();
        assert_eq!(idx, 0, "未过期且 route_key 匹配应命中");
        let entry = state
            .sticky_sessions
            .get(&sticky_map_key("sess-r", "m"))
            .unwrap();
        assert!(entry.created_at > old, "命中后 created_at 应被刷新（滑动过期）");
    }

    #[test]
    fn sticky_survives_other_model_in_same_session() {
        let mut cfg = AppConfig::default();
        cfg.providers = vec![
            ProviderConfig {
                id: "a".into(),
                models: vec!["m1".into(), "m2".into()],
                ..ProviderConfig::demo()
            },
            ProviderConfig {
                id: "b".into(),
                models: vec!["m1".into(), "m2".into()],
                ..ProviderConfig::demo()
            },
        ];
        let state = make_state();
        let cands_m1 = make_candidates(&cfg, "m1");
        let cands_m2 = make_candidates(&cfg, "m2");
        let lb = sticky_cfg(true);

        let i1 = select(&state, &cands_m1, "m1", Some("sess-1"), &lb, None).unwrap();
        let i2 = select(&state, &cands_m1, "m1", Some("sess-1"), &lb, None).unwrap();
        assert_eq!(i1, i2, "m1 的粘性应命中");

        let _ = select(&state, &cands_m2, "m2", Some("sess-1"), &lb, None).unwrap();

        let i3 = select(&state, &cands_m1, "m1", Some("sess-1"), &lb, None).unwrap();
        assert_eq!(i1, i3, "同会话其它模型的请求不应破坏 m1 的粘性");
    }

    #[test]
    fn extract_session_key_from_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", "abc123".parse().unwrap());
        let body = serde_json::json!({});
        let key = extract_session_key(
            &headers,
            &body,
            &SessionKeySource::Header("x-session-id".into()),
        );
        assert_eq!(key.as_deref(), Some("abc123"));
    }

    #[test]
    fn extract_session_key_from_first_user_message() {
        let headers = HeaderMap::new();
        let body = serde_json::json!({
            "messages": [
                {"role": "system", "content": "you are helpful"},
                {"role": "user", "content": "hello world"},
            ]
        });
        let key = extract_session_key(&headers, &body, &SessionKeySource::FirstUserMessage);
        assert!(key.is_some());
        let key2 = extract_session_key(&headers, &body, &SessionKeySource::FirstUserMessage);
        assert_eq!(key, key2);
    }

    #[test]
    fn load_balance_default_enabled() {
        let lb = LoadBalanceConfig::default();
        assert!(lb.enabled);
    }
}
