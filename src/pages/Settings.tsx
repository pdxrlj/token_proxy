import { useEffect, useRef, useState } from "react";
import type { AppData } from "../hooks/useAppData";
import type {
  AppConfig,
  CompatIntegrationStatus,
  SessionKeySource,
} from "../lib/types";
import { api } from "../lib/tauri";
import { Button, Field, Switch, useToast } from "../components/ui";
import {
  Check,
  Download,
  FileCog,
  Flame,
  Network,
  RotateCcw,
  Server,
  Sparkles,
  Unplug,
  Upload,
  Zap,
} from "lucide-react";

export function Settings({ data }: { data: AppData }) {
  const { config, status, save } = data;
  const toast = useToast();
  const [draft, setDraft] = useState(() => migrateCb(JSON.parse(JSON.stringify(config))));
  const [dirty, setDirty] = useState(false);
  const [importSummary, setImportSummary] = useState<string | null>(null);
  const [exportPath, setExportPath] = useState<string | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);

  // Claude Code / Codex 一键接入状态
  const [compat, setCompat] = useState<CompatIntegrationStatus | null>(null);
  const [compatBusy, setCompatBusy] = useState<string | null>(null);
  useEffect(() => {
    api.getCompatStatus().then(setCompat).catch(() => {});
  }, []);

  const doCompat = async (
    action: "integrate" | "disconnect",
    target: "claude" | "codex",
  ) => {
    setCompatBusy(`${action}:${target}`);
    try {
      const next =
        action === "integrate"
          ? await api.compatIntegrate(target)
          : await api.compatDisconnect(target);
      setCompat(next);
      const tool = target === "claude" ? "Claude Code" : "Codex";
      if (action === "disconnect") {
        toast(`${tool} 已断开，配置已恢复到接入前`);
      } else {
        const refreshing = compat?.[target]?.integrated;
        toast(
          refreshing
            ? `${tool} 配置已刷新（模型槽位等已按当前代理配置更新），重启 ${tool} 生效`
            : `${tool} 已接入本代理，重启 ${tool} 后生效`,
        );
      }
    } catch (e) {
      toast(`操作失败：${e}`, "err");
    } finally {
      setCompatBusy(null);
    }
  };

  const set = (patch: unknown) => {
    setDraft((d: typeof config) => merge(d, patch));
    setDirty(true);
  };

  // 监听地址与当前生效地址不同 → 保存后需要重新绑定端口
  const addrChanged =
    status != null &&
    (status.host !== draft.server.host || status.port !== draft.server.port);

  const persist = async () => {
    try {
      await save(draft);
      setDirty(false);
      toast(addrChanged ? "设置已保存，代理已在新地址重新监听" : "设置已保存，代理立即生效");
      // 立即刷新状态，拿回真实监听端口（如端口被占用可及时提示）
      await data.refresh();
    } catch (e) {
      toast(`保存失败：${e}`, "err");
    }
  };

  // ── 配置导入导出 ──
  // 由用户选择保存位置，导出后在下方回显完整路径（敏感文件，位置必须明确）
  const doExport = async () => {
    const stamp = new Date().toISOString().slice(0, 19).replace(/[:T]/g, "-");
    try {
      const saved = await api.exportConfigToFile(`token-proxy-config-${stamp}.json`);
      if (saved) {
        setExportPath(saved);
        toast("配置已导出");
      } else {
        toast("已取消导出");
      }
    } catch (e) {
      toast(`导出失败：${e}`, "err");
    }
  };

  const onFilePicked = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    // 先清空 value，保证连续选择同一个文件时也能触发 change
    e.target.value = "";
    if (!file) return;

    if (file.size > 5 * 1024 * 1024) {
      toast("文件过大（超过 5MB），可能不是配置文件", "err");
      return;
    }
    let text: string;
    try {
      text = await file.text();
    } catch {
      toast("读取文件失败", "err");
      return;
    }
    // 前端先做一次 JSON 解析，给出更友好的错误定位
    let parsed: unknown;
    try {
      parsed = JSON.parse(text);
    } catch {
      toast("导入失败：文件不是合法的 JSON", "err");
      setImportSummary(null);
      return;
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      toast("导入失败：配置内容应是一个 JSON 对象", "err");
      setImportSummary(null);
      return;
    }
    if (!("server" in parsed)) {
      toast("导入失败：缺少 server 字段，可能不是本应用的配置文件", "err");
      setImportSummary(null);
      return;
    }
    if (
      !window.confirm(
        "导入将整体替换当前配置（含 Provider、路由、API Key 等），且无法撤销。\n\n确定继续吗？",
      )
    ) {
      return;
    }

    try {
      const cfg = await api.importConfig(text);
      setImportSummary(
        [
          `已导入：${file.name}`,
          `Provider ${cfg.providers.length} 个 · 路由 ${cfg.routes.length} 条 · 用户 ${(cfg.users ?? []).length} 个`,
          `监听 ${cfg.server.host}:${cfg.server.port}`,
        ].join("\n"),
      );
      toast("配置导入成功，已即时生效");
      await data.refresh();
    } catch (err) {
      const msg = String(err);
      toast(`导入失败：${msg}`, "err");
      setImportSummary(null);
    }
  };

  return (
    <>
      <div className="grid-2">
        {/* 服务配置 */}
        <div className="card">
          <div className="card-header">
            <span className="card-title" style={{ display: "flex", alignItems: "center", gap: 7 }}>
              <Server size={13} /> 服务配置
            </span>
          </div>
          <div className="section">
            <div className="form-row">
              <Field label="监听地址" help="127.0.0.1 仅本机；0.0.0.0 允许局域网访问">
                <input
                  className="input mono"
                  value={draft.server.host}
                  placeholder="127.0.0.1"
                  onChange={(e) => set({ server: { ...draft.server, host: e.target.value.trim() } })}
                />
              </Field>
              <Field label="端口">
                <input
                  className="input mono"
                  type="number"
                  min={1}
                  max={65535}
                  value={draft.server.port}
                  onChange={(e) => set({ server: { ...draft.server, port: Number(e.target.value) || 8787 } })}
                />
              </Field>
            </div>
            {addrChanged && (
              <div style={{ marginTop: 10, padding: "8px 12px", background: "var(--bg-2)", borderRadius: 8, fontSize: 12, color: "var(--amber)", border: "1px solid var(--border)" }}>
                监听地址将从 {status ? `${status.host}:${status.port}` : "当前地址"} 变更为{" "}
                <span className="mono">
                  {draft.server.host}:{draft.server.port}
                </span>
                ，保存后代理会自动重新监听，无需重启应用。
              </div>
            )}
            <div style={{ height: 12 }} />
            <Field label="本地访问令牌" help="留空则本机免鉴权；设置后客户端需带 Authorization: Bearer <令牌>">
              <input
                className="input mono"
                type="password"
                value={draft.server.local_api_key}
                placeholder="留空"
                onChange={(e) => set({ server: { ...draft.server, local_api_key: e.target.value } })}
              />
            </Field>
            {status?.server_error && (
              <div style={{ marginTop: 12, padding: "10px 12px", background: "var(--bg-2)", borderRadius: 10, fontSize: 12, color: "var(--rose)", border: "1px solid var(--border)" }}>
                代理未在运行：{status.server_error}
                <br />
                请修改监听地址或端口后重新保存。
              </div>
            )}
            {status && (
              <div style={{ marginTop: 14, padding: "10px 12px", background: "var(--bg-2)", borderRadius: 10, fontSize: 12, color: "var(--text-3)", fontFamily: "var(--font-mono)" }}>
                配置文件：{status.config_path}
                <br />
                当前监听：{status.host}:{status.port}
                <br />
                除监听地址外，其余配置热重载，无需重启应用
              </div>
            )}
          </div>
        </div>

        {/* 故障转移（冷却与重试） */}
        <div className="card">
          <div className="card-header">
            <span className="card-title" style={{ display: "flex", alignItems: "center", gap: 7 }}>
              <Flame size={13} /> 故障转移与重试
            </span>
          </div>
          <p style={{ color: "var(--text-3)", fontSize: 12.5, marginBottom: 10, lineHeight: 1.6 }}>
            上游返回限流 / 无响应 / 拒绝连接 / 5xx 时，立即冷却该上游并切换到其它可用渠道；
            全部上游不可用时按「请求最少 + 响应最快」挑选节点低频重试，直到成功或超出总时限。
            请求参数类错误（400/422 等）直接返回，不做无效重试。
          </p>
          <div className="form-row">
            <Field label="上游冷却时长（秒）" help="失败后暂停使用该上游的时长，建议 10-60">
              <input
                className="input mono"
                type="number"
                min={1}
                max={3600}
                value={draft.retry.cooldown_secs}
                onChange={(e) =>
                  set({
                    retry: {
                      ...draft.retry,
                      cooldown_secs: Math.min(3600, Math.max(1, Number(e.target.value) || 30)),
                    },
                  })
                }
              />
            </Field>
            <Field label="单次请求总时限（秒）" help="故障转移的最大耗时上限，超时返回最后一次错误">
              <input
                className="input mono"
                type="number"
                min={1}
                max={3600}
                value={draft.retry.total_timeout_secs}
                onChange={(e) =>
                  set({
                    retry: {
                      ...draft.retry,
                      total_timeout_secs: Math.min(3600, Math.max(1, Number(e.target.value) || 120)),
                    },
                  })
                }
              />
            </Field>
            <Field label="全部不可用时重试间隔（秒）" help="所有上游都不可用时的低频重试节奏，避免进一步触发限流">
              <input
                className="input mono"
                type="number"
                min={1}
                max={600}
                value={draft.retry.all_failed_retry_interval_secs}
                onChange={(e) =>
                  set({
                    retry: {
                      ...draft.retry,
                      all_failed_retry_interval_secs: Math.min(
                        600,
                        Math.max(1, Number(e.target.value) || 5),
                      ),
                    },
                  })
                }
              />
            </Field>
          </div>
        </div>
      </div>

      {/* 负载均衡 */}
      <div className="card">
        <div className="card-header">
          <span className="card-title" style={{ display: "flex", alignItems: "center", gap: 7 }}>
            <Network size={13} /> 负载均衡
          </span>
          <Switch
            checked={draft.load_balance?.enabled ?? false}
            onChange={(v) => set({ load_balance: { ...draft.load_balance, enabled: v } })}
          />
        </div>
        <p style={{ color: "var(--text-3)", fontSize: 12.5, marginBottom: 10, lineHeight: 1.6 }}>
          同一模型名配置多条路由时，按加权轮询在「未冷却」的候选上游间分配请求；
          失败的渠道会先冷却，再由其它渠道承接，无需额外配置策略。
        </p>
        <div className="switch-row">
          <div className="text">
            <b>会话粘性 (Sticky Session)</b>
            <span>同一会话优先复用上次成功的上游，多轮对话缓存更友好；目标冷却中时自动重选</span>
          </div>
          <Switch
            checked={draft.load_balance?.sticky?.enabled ?? false}
            onChange={(v) => set({ load_balance: { ...draft.load_balance, sticky: { ...draft.load_balance.sticky, enabled: v } } })}
          />
        </div>
        {(draft.load_balance?.sticky?.enabled ?? false) && (
          <div className="section" style={{ marginTop: 10 }}>
            <div className="form-row">
              <Field label="会话标识来源">
                <select
                  className="select"
                  value={sessionKeyType(draft.load_balance?.sticky?.session_key_source)}
                  onChange={(e) => {
                    const src = makeSessionKeySource(e.target.value, draft.load_balance?.sticky?.session_key_source);
                    set({ load_balance: { ...draft.load_balance, sticky: { ...draft.load_balance.sticky, session_key_source: src } } });
                  }}
                >
                  <option value="first_user_message">首条 user 消息哈希</option>
                  <option value="messages_hash">全部 messages 哈希</option>
                  <option value="header">HTTP Header</option>
                  <option value="body_field">Body 字段</option>
                </select>
              </Field>
              <Field label="粘性 TTL（秒）" help="超时后重新选择上游">
                <input
                  className="input mono"
                  type="number"
                  min={60}
                  value={draft.load_balance?.sticky?.ttl_secs ?? 1800}
                  onChange={(e) => set({ load_balance: { ...draft.load_balance, sticky: { ...draft.load_balance.sticky, ttl_secs: Number(e.target.value) || 1800 } } })}
                />
              </Field>
            </div>
            {sessionKeyType(draft.load_balance?.sticky?.session_key_source) === "header" && (
              <Field label="Header 名称" help="如 x-session-id">
                <input
                  className="input mono"
                  value={(draft.load_balance?.sticky?.session_key_source as { type: string; value: string })?.value ?? ""}
                  onChange={(e) => set({ load_balance: { ...draft.load_balance, sticky: { ...draft.load_balance.sticky, session_key_source: { type: "header", value: e.target.value } } } })}
                />
              </Field>
            )}
            {sessionKeyType(draft.load_balance?.sticky?.session_key_source) === "body_field" && (
              <Field label="Body 字段名" help="如 session_id / user">
                <input
                  className="input mono"
                  value={(draft.load_balance?.sticky?.session_key_source as { type: string; value: string })?.value ?? ""}
                  onChange={(e) => set({ load_balance: { ...draft.load_balance, sticky: { ...draft.load_balance.sticky, session_key_source: { type: "body_field", value: e.target.value } } } })}
                />
              </Field>
            )}
          </div>
        )}
      </div>

      {/* 客户端兼容层：Claude Code / Codex */}
      <div className="card">
        <div className="card-header">
          <span className="card-title" style={{ display: "flex", alignItems: "center", gap: 7 }}>
            <Sparkles size={13} /> 客户端兼容（Claude Code / Codex）
          </span>
        </div>
        <p style={{ color: "var(--text-3)", fontSize: 12.5, marginBottom: 12, lineHeight: 1.7 }}>
          代理在 <span className="mono">/v1/messages</span>（Anthropic 协议）与{" "}
          <span className="mono">/v1/responses</span>（OpenAI Responses 协议）上提供协议翻译，
          Claude Code / Codex 可把官方 API 地址指向本代理。请求模型未配置路由时改写为下面的兜底模型，
          留空则不改写（未命中路由返回 404）。
        </p>
        <Field
          label="Claude Code 兜底模型"
          help="claude-* 模型名未命中路由时改写为该模型，走其配置的渠道"
        >
          <input
            className="input mono"
            value={draft.compat?.claude_code_default_model ?? ""}
            placeholder="留空 = 不改写"
            onChange={(e) =>
              set({ compat: { ...draft.compat, claude_code_default_model: e.target.value } })
            }
          />
        </Field>
        <Field label="Codex 兜底模型" help="gpt-* / codex 模型名未命中路由时改写为该模型">
          <input
            className="input mono"
            value={draft.compat?.codex_default_model ?? ""}
            placeholder="留空 = 不改写"
            onChange={(e) => set({ compat: { ...draft.compat, codex_default_model: e.target.value } })}
          />
        </Field>
        <Field
          label="Claude Code 上下文窗口（tokens）"
          help="模型不在 Claude Code 内置目录时（如 glm-*），它按 200k 假设并在该处自动压缩；模型实际窗口更大时在此填写，接入时写为 CLAUDE_CODE_MAX_CONTEXT_TOKENS。0 = 不写"
        >
          <input
            className="input mono"
            type="number"
            min={0}
            value={draft.compat?.claude_code_max_context_tokens ?? 0}
            placeholder="0 = 不设置"
            onChange={(e) =>
              set({
                compat: {
                  ...draft.compat,
                  claude_code_max_context_tokens: Math.max(0, Math.floor(Number(e.target.value) || 0)),
                },
              })
            }
          />
        </Field>

        {/* 一键接入（cc-switch 同款思路：直接替用户改写 CLI 本地配置文件） */}
        <div style={{ height: 10 }} />
        <div style={{ fontSize: 12.5, fontWeight: 600, marginBottom: 8 }}>一键接入</div>
        {(["claude", "codex"] as const).map((target) => {
          const label = target === "claude" ? "Claude Code" : "Codex";
          const st = compat?.[target];
          const busy =
            compatBusy === `integrate:${target}` ||
            compatBusy === `disconnect:${target}`;
          return (
            <div
              key={target}
              style={{
                display: "flex",
                alignItems: "center",
                gap: 10,
                padding: "10px 12px",
                background: "var(--bg-2)",
                borderRadius: 10,
                marginBottom: 8,
              }}
            >
              <div style={{ flex: 1, minWidth: 0 }}>
                <div style={{ fontSize: 13, display: "flex", alignItems: "center", gap: 8 }}>
                  <span style={{ fontWeight: 600 }}>{label}</span>
                  {st && (
                    <span
                      style={{
                        fontSize: 11,
                        padding: "1px 8px",
                        borderRadius: 99,
                        background: st.integrated ? "var(--green-soft, var(--bg-1))" : "var(--bg-1)",
                        color: st.integrated ? "var(--green)" : "var(--text-3)",
                      }}
                    >
                      {st.integrated ? "已接入" : st.base_url ? "指向其它地址" : "未接入"}
                    </span>
                  )}
                </div>
                <div
                  className="mono"
                  style={{
                    fontSize: 11,
                    color: "var(--text-3)",
                    marginTop: 3,
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                    whiteSpace: "nowrap",
                  }}
                  title={st?.path}
                >
                  {st ? st.path : "正在检测…"}
                </div>
              </div>
              {st?.integrated ? (
                <>
                  <Button onClick={() => doCompat("integrate", target)} disabled={busy}>
                    <RotateCcw size={13} /> 刷新
                  </Button>
                  <Button onClick={() => doCompat("disconnect", target)} disabled={busy}>
                    <Unplug size={13} /> 断开
                  </Button>
                </>
              ) : (
                <Button onClick={() => doCompat("integrate", target)} disabled={busy}>
                  <Zap size={13} /> 一键接入
                </Button>
              )}
            </div>
          );
        })}
        <p style={{ color: "var(--text-3)", fontSize: 12, marginTop: 6, lineHeight: 1.7 }}>
          一键接入会直接改写 CLI 本地配置：Claude Code 写入{" "}
          <span className="mono">~/.claude/settings.json</span>，Codex 写入{" "}
          <span className="mono">~/.codex/config.toml</span> 与{" "}
          <span className="mono">auth.json</span>（其余配置原样保留，接入前自动备份为{" "}
          <span className="mono">*.tokenproxy.bak</span>，断开时自动恢复）。改写后需重启
          Claude Code / Codex 生效。
          <br />
          模型选择：接入后代理的<b>全部模型</b>会注册进 Claude Code 的{" "}
          <span className="mono">/model</span> 选择器（Default = 上面的兜底模型），每个模型
          映射到 Claude Code 已知的通用模型行为，<b>不会出现「isn't described by this
          version's model catalog」启动警告</b>。代理模型变更后点「刷新」同步。
          <br />
          若模型实际上下文窗口与映射档位不同，用上面的「上下文窗口」覆盖（如 1M 填
          1000000）；也可在模型名后加 <span className="mono">[1m]</span>，代理能识别该后缀并正确路由。
        </p>
        <p style={{ color: "var(--text-3)", fontSize: 12, marginTop: 10 }}>
          手动接入（备用）：Claude Code 设置环境变量{" "}
          <span className="mono">ANTHROPIC_BASE_URL=http://127.0.0.1:端口</span>；Codex 在{" "}
          <span className="mono">~/.codex/config.toml</span> 中把 provider 的{" "}
          <span className="mono">base_url</span> 指向 <span className="mono">http://127.0.0.1:端口/v1</span>。
          详见 README。
        </p>
      </div>

      {/* 配置导入导出 */}
      <div className="card">
        <div className="card-header">
          <span className="card-title" style={{ display: "flex", alignItems: "center", gap: 7 }}>
            <FileCog size={13} /> 配置导入导出
          </span>
        </div>
        <p style={{ color: "var(--text-3)", fontSize: 12.5, marginBottom: 12, lineHeight: 1.7 }}>
          导出会生成一份包含<b>全部配置</b>的 JSON 文件，含上游 API Key、本地访问令牌与客户端 API Key
          等敏感信息，请妥善保管。导入会<b>整体替换</b>当前配置。
        </p>
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
          <Button onClick={doExport}>
            <Download size={14} /> 导出配置
          </Button>
          <Button onClick={() => fileRef.current?.click()}>
            <Upload size={14} /> 导入配置
          </Button>
          <input
            ref={fileRef}
            type="file"
            accept="application/json,.json"
            style={{ display: "none" }}
            onChange={onFilePicked}
          />
        </div>
        <p style={{ color: "var(--text-3)", fontSize: 12, marginTop: 10 }}>
          点击「导出配置」会弹出保存对话框，由你指定保存位置。
        </p>
        {exportPath && (
          <div
            style={{
              marginTop: 10,
              display: "flex",
              alignItems: "center",
              gap: 8,
              padding: "10px 12px",
              background: "var(--bg-2)",
              borderRadius: 8,
              fontSize: 12,
              color: "var(--text-3)",
            }}
          >
            <Check size={14} style={{ color: "var(--green)", flexShrink: 0 }} />
            <span style={{ fontFamily: "var(--font-mono)", wordBreak: "break-all", flex: 1 }}>
              已保存到：{exportPath}
            </span>
            <Button size="sm" onClick={() => setExportPath(null)} title="隐藏">
              关闭
            </Button>
          </div>
        )}
        {importSummary && (
          <div
            style={{
              marginTop: 12,
              padding: "10px 12px",
              background: "var(--bg-2)",
              borderRadius: 8,
              fontSize: 12,
              color: "var(--text-3)",
              fontFamily: "var(--font-mono)",
              lineHeight: 1.8,
            }}
          >
            {importSummary}
          </div>
        )}
      </div>

      {/* 操作栏 */}
      <div className="card" style={{ display: "flex", alignItems: "center", gap: 12, padding: "14px 20px" }}>
        <FileCog size={16} style={{ color: "var(--text-3)" }} />
        <span style={{ color: "var(--text-3)", fontSize: 12.5, flex: 1 }}>
          所有修改即时写入配置文件，代理与界面无需重启。
        </span>
        <Button variant="primary" disabled={!dirty} onClick={persist}>
          保存设置
        </Button>
      </div>
    </>
  );
}

/** 浅合并（draft 结构固定，直接递归覆盖对象） */
function merge<T extends object>(base: T, patch: unknown): T {
  if (typeof patch !== "object" || patch === null || Array.isArray(patch)) {
    return patch as T;
  }
  const out: Record<string, unknown> = {
    ...(base as unknown as Record<string, unknown>),
  };
  for (const [k, v] of Object.entries(patch as Record<string, unknown>)) {
    const cur = (out[k] as Record<string, unknown> | undefined) ?? {};
    out[k] = merge(cur, v);
  }
  return out as T;
}

/** 获取 SessionKeySource 的 type 字符串 */
function sessionKeyType(src: SessionKeySource | undefined): string {
  return src?.type ?? "first_user_message";
}

/** 根据下拉选择构造 SessionKeySource，保留已有的 value */
function makeSessionKeySource(type: string, prev: SessionKeySource | undefined): SessionKeySource {
  const prevValue = (prev && "value" in prev) ? prev.value : "";
  switch (type) {
    case "header": return { type: "header", value: prevValue || "x-session-id" };
    case "body_field": return { type: "body_field", value: prevValue || "session_id" };
    case "messages_hash": return { type: "messages_hash" };
    case "first_user_message":
    default: return { type: "first_user_message" };
  }
}

/**
 * 旧配置兼容：补全新增字段的默认值（后端 serde 也会补，前端兜底一次）。
 */
function migrateCb(cfg: AppConfig): AppConfig {
  // 旧配置快照可能没有新的 retry 字段（max_retries/circuit_breaker 已被移除）
  // 或 compat 段，前端兜底补齐
  const retry = cfg.retry as Partial<AppConfig["retry"]>;
  if (retry.cooldown_secs == null) (retry as AppConfig["retry"]).cooldown_secs = 30;
  if (retry.total_timeout_secs == null) (retry as AppConfig["retry"]).total_timeout_secs = 120;
  if (retry.all_failed_retry_interval_secs == null) {
    (retry as AppConfig["retry"]).all_failed_retry_interval_secs = 5;
  }
  if (!cfg.compat) {
    cfg.compat = {
      claude_code_default_model: "",
      codex_default_model: "",
      claude_code_max_context_tokens: 0,
    };
  }
  return cfg;
}
