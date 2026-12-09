use serde::{Deserialize, Serialize};
use std::fs;
use std::net::ToSocketAddrs;
use std::path::PathBuf;

use super::config::AppConfig;

/// 配置文件路径（桌面应用配置目录 /config.json）
pub fn config_path() -> PathBuf {
    let dir = directories::ProjectDirs::from("dev", "tokenproxy", "token-proxy")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    dir.join("config.json")
}

/// 读取配置；不存在时写默认配置并返回
pub fn load_config(path: &PathBuf) -> Result<AppConfig, String> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let cfg = AppConfig::default();
        save_config(path, &cfg)?;
        return Ok(cfg);
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read config: {e}"))?;
    let mut cfg: AppConfig = serde_json::from_str(&text).map_err(|e| format!("parse config: {e}"))?;
    // 读取即清理历史遗留的重复路由（并回写磁盘），避免界面上出现
    // 同一转发目标的多条"看起来一模一样"的路由
    if normalize_routes(&mut cfg) > 0 {
        save_config(path, &cfg)?;
    }
    Ok(cfg)
}

/// 规范化路由表，返回被合并（删除）的重复条数。
///
/// 去重口径与前端一致：`model + provider + upstream_model` 相同即同一条路由；
/// 其中 **`upstream_model == model` 与空串等价**（两者都不改写请求里的模型名，
/// 转发目标完全相同），统一规范为空串，避免同一目标出现两条重复路由。
/// 重复时优先保留启用中的那条，其余丢弃。
pub fn normalize_routes(cfg: &mut AppConfig) -> usize {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut out: Vec<super::config::RouteConfig> = Vec::with_capacity(cfg.routes.len());
    let mut removed = 0;
    for route in cfg.routes.drain(..) {
        let upstream = route.upstream_model.trim();
        // 与 model 相同 → 空串（跟随请求模型），否则保留（去首尾空白）
        let canonical_upstream = if upstream == route.model {
            String::new()
        } else {
            upstream.to_string()
        };
        let key = format!("{}|{}|{}", route.model, route.provider, canonical_upstream);
        match seen.get(&key) {
            Some(&idx) => {
                // 已存在等价路由：若现有的是停用态而新的是启用态，用新的替换
                if out[idx].disabled && !route.disabled {
                    out[idx] = super::config::RouteConfig {
                        upstream_model: canonical_upstream,
                        ..route
                    };
                }
                removed += 1;
            }
            None => {
                seen.insert(key, out.len());
                out.push(super::config::RouteConfig {
                    upstream_model: canonical_upstream,
                    ..route
                });
            }
        }
    }
    cfg.routes = out;
    removed
}

/// 原子写配置（临时文件 + rename）
pub fn save_config(path: &PathBuf, cfg: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|e| format!("write config: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename config: {e}"))?;
    Ok(())
}

/// 配置校验（GUI 保存前调用）
pub fn validate(cfg: &AppConfig) -> Result<(), String> {
    if !(1..=65535).contains(&cfg.server.port) {
        return Err("端口必须在 1-65535 之间".into());
    }
    let host = cfg.server.host.trim();
    if host.is_empty() {
        return Err("监听地址不能为空".into());
    }
    // 校验监听地址可解析；避免保存后服务重启失败
    if format!("{host}:{}", cfg.server.port)
        .to_socket_addrs()
        .map(|mut a| a.next().is_none())
        .unwrap_or(true)
    {
        return Err(format!(
            "监听地址 '{host}' 不是合法的 IP 或域名"
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for p in &cfg.providers {
        if p.id.trim().is_empty() {
            return Err("Provider id 不能为空".into());
        }
        if !ids.insert(p.id.clone()) {
            return Err(format!("Provider id '{}' 重复", p.id));
        }
        if p.base_url.trim().is_empty() {
            return Err(format!("Provider '{}' 的 base_url 不能为空", p.name));
        }
        if !p.base_url.starts_with("http://") && !p.base_url.starts_with("https://") {
            return Err(format!(
                "Provider '{}' 的 base_url 必须是 http(s):// 开头",
                p.name
            ));
        }
        // 常见误填：把完整端点当成 base_url
        for bad in [
            "/chat/completions",
            "/v1/models",
            "/embeddings",
            "/completions",
        ] {
            if p.base_url.ends_with(bad) {
                return Err(format!(
                    "Provider '{}' 的 base_url 应填服务商根地址（如 https://api.openai.com/v1），不要带端点路径（{bad}）",
                    p.name
                ));
            }
        }
    }
    // 用户校验：id 与 key 均需唯一，否则鉴权时会命中歧义条目
    let mut user_ids = std::collections::HashSet::new();
    let mut user_keys = std::collections::HashSet::new();
    for u in &cfg.users {
        if u.id.trim().is_empty() {
            return Err("用户 id 不能为空".into());
        }
        if !user_ids.insert(u.id.clone()) {
            return Err(format!("用户 id '{}' 重复", u.id));
        }
        if u.key.trim().is_empty() {
            return Err(format!("用户 '{}' 的 API Key 不能为空", u.id));
        }
        if !user_keys.insert(u.key.clone()) {
            return Err(format!("用户 '{}' 的 API Key 与其它用户重复", u.id));
        }
        if let Some(0) = u.max_requests {
            return Err(format!(
                "用户 '{}' 的请求上限不能为 0（请留空表示不限，或填正整数）",
                u.id
            ));
        }
    }

    for r in &cfg.routes {
        if r.model.trim().is_empty() {
            return Err("路由 model 不能为空".into());
        }
        if !cfg.providers.iter().any(|p| p.id == r.provider) {
            return Err(format!(
                "路由 '{}' 指向不存在的 provider '{}'",
                r.model, r.provider
            ));
        }
        // weight = 0 是合法配置：表示该路由不参与常规分发，
        // 仅在上游全部失败时作为 failover 兜底使用（配合 disabled=false）。
        // 这里只拦截超出 u32 范围或明显异常的数值。
        if r.weight > 1_000_000 {
            return Err(format!("路由 '{}' 的 weight 过大（上限 1000000）", r.model));
        }
    }

    // ── 故障转移参数边界 ──
    if cfg.retry.cooldown_secs == 0 || cfg.retry.cooldown_secs > 3600 {
        return Err("上游冷却时长（秒）必须在 1-3600 之间".into());
    }
    if cfg.retry.total_timeout_secs == 0 || cfg.retry.total_timeout_secs > 3600 {
        return Err("单次请求总时限（秒）必须在 1-3600 之间".into());
    }
    if cfg.retry.all_failed_retry_interval_secs == 0
        || cfg.retry.all_failed_retry_interval_secs > 600
    {
        return Err("全部上游不可用时的重试间隔（秒）必须在 1-600 之间".into());
    }
    Ok(())
}

/// 状态快照（供 GUI 展示）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusDto {
    pub running: bool,
    pub host: String,
    pub port: u16,
    pub config_path: String,
    pub uptime_secs: u64,
    pub providers: usize,
    pub routes: usize,
    pub total_requests: u64,
    /// 服务启动失败的原因（如端口被占用）；正常运行时为 null。
    ///
    /// 加 `default` 是为了兼容旧版前端/配置中不含该字段的场景。
    #[serde(default)]
    pub server_error: Option<String>,
    /// 本机局域网 IPv4 地址（不含回环）；供前端展示局域网访问入口。
    #[serde(default)]
    pub lan_ips: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::config::{ProviderConfig, RouteConfig};

    fn route(model: &str, provider: &str, upstream: &str, disabled: bool) -> RouteConfig {
        RouteConfig {
            model: model.into(),
            provider: provider.into(),
            upstream_model: upstream.into(),
            disabled,
            ..RouteConfig::default()
        }
    }

    fn cfg_with(routes: Vec<RouteConfig>) -> AppConfig {
        AppConfig {
            providers: vec![ProviderConfig {
                id: "p".into(),
                models: vec!["m".into()],
                ..ProviderConfig::demo()
            }],
            routes,
            ..AppConfig::default()
        }
    }

    #[test]
    fn normalize_merges_upstream_equal_model_into_empty() {
        // 空串（跟随请求模型）与 upstream == model 是同一转发目标 → 合并为一条
        let mut cfg = cfg_with(vec![
            route("m", "p", "", false),
            route("m", "p", "m", false),
            route("m", "p", "m-alias", false),
        ]);
        assert_eq!(normalize_routes(&mut cfg), 1);
        assert_eq!(cfg.routes.len(), 2);
        assert_eq!(cfg.routes[0].upstream_model, "");
        assert_eq!(cfg.routes[1].upstream_model, "m-alias");
    }

    #[test]
    fn normalize_prefers_enabled_duplicate() {
        // 重复时优先保留启用中的那条
        let mut cfg = cfg_with(vec![
            route("m", "p", "", true),
            route("m", "p", "m", false),
        ]);
        assert_eq!(normalize_routes(&mut cfg), 1);
        assert_eq!(cfg.routes.len(), 1);
        assert!(!cfg.routes[0].disabled);
        assert_eq!(cfg.routes[0].upstream_model, "");
    }

    #[test]
    fn normalize_keeps_distinct_routes() {
        // 不同 provider / 不同 upstream 的路由不受影响
        let mut cfg = cfg_with(vec![
            route("m", "p", "", false),
            route("m", "p2", "", false),
            route("m", "p", "m-2024", false),
        ]);
        assert_eq!(normalize_routes(&mut cfg), 0);
        assert_eq!(cfg.routes.len(), 3);
    }
}
