import { useMemo, useState } from "react";
import type { AppData } from "../hooks/useAppData";
import type { RouteConfig } from "../lib/types";
import { CATEGORY_META } from "../lib/types";
import { Button, Field, Modal, Switch, useToast } from "../components/ui";
import { Plus, Check, SlidersHorizontal, Trash2, Waypoints, Zap } from "lucide-react";

/** 一个模型分组：携带原始索引，便于回写到 config.routes 的正确位置 */
interface RouteGroup {
  model: string;
  routes: { route: RouteConfig; idx: number }[];
}

function emptyRoute(defaultProvider: string): RouteConfig {
  return {
    model: "",
    provider: defaultProvider,
    upstream_model: "",
    overrides: {},
    weight: 1,
    disabled: false,
  };
}

/**
 * 路由去重键：与后端 route_key（model|provider|upstream_model）同口径，
 * 但 `upstream_model` 为空或与 model 相同都表示"不改写模型名"（转发目标相同），
 * 统一按空串比较，避免同一转发目标被重复添加出两条"看起来一样"的路由。
 */
const routeKey = (r: { model: string; provider: string; upstream_model?: string }) => {
  const upstream = (r.upstream_model ?? "").trim();
  return `${r.model}|${r.provider}|${upstream === r.model ? "" : upstream}`;
};

/** 快速添加弹窗状态：选中渠道（可多选）+ 勾选的模型集合 */
interface QuickAdd {
  providers: string[];
  selected: Set<string>;
}

export function Routes({ data }: { data: AppData }) {
  const { config, save } = data;
  const toast = useToast();
  const [newRoute, setNewRoute] = useState<RouteConfig>(() =>
    emptyRoute(config.providers[0]?.id ?? ""),
  );
  const [adding, setAdding] = useState(false);
  /** 从某个模型分组点「添加」进入时，模型名锁定为该分组名（不允许在弹窗里改） */
  const [fixedModel, setFixedModel] = useState<string | null>(null);
  /** 模型名内联重命名：正在编辑的分组名 + 草稿 */
  const [editingModel, setEditingModel] = useState<string | null>(null);
  const [draftModel, setDraftModel] = useState("");
  /** 添加路由弹窗里选中的 Provider（可多选，多选即建多条同名路由） */
  const [selectedProviders, setSelectedProviders] = useState<string[]>([]);
  /** 添加路由弹窗里选中的上游模型（可多选，每个模型 × Provider 各建一条路由） */
  const [selectedUpstreams, setSelectedUpstreams] = useState<string[]>([]);
  /** 手动输入的自定义上游模型名暂存（回车加入多选列表） */
  const [upstreamDraft, setUpstreamDraft] = useState("");
  const [overridesJson, setOverridesJson] = useState("{}");
  const [editingOverrides, setEditingOverrides] = useState<RouteConfig | null>(null);
  const [editingOverridesIdx, setEditingOverridesIdx] = useState<number>(-1);
  // 行内编辑上游模型名的本地草稿（key=原始索引），失焦时提交，避免每次按键写文件
  const [draftUpstream, setDraftUpstream] = useState<Record<string, string>>({});
  /** 快速添加弹窗（把某渠道的可用模型批量建为路由） */
  const [quick, setQuick] = useState<QuickAdd | null>(null);

  const enabledProviders = config.providers.filter((p) => p.enabled);
  const lbEnabled = config.load_balance?.enabled ?? true;

  /** 已选中的 Provider 列表 */
  const selectedProviderObjs = enabledProviders.filter((p) =>
    selectedProviders.includes(p.id),
  );

  /**
   * 上游模型名候选：合并所有已选 Provider 的模型，按名称去重
   * （同名只展示一个），count = 提供该模型的已选渠道数（>1 可做多渠道负载均衡）。
   */
  const upstreamCandidates = (() => {
    const counts = new Map<string, number>();
    for (const p of selectedProviderObjs) {
      for (const m of p.models) {
        counts.set(m, (counts.get(m) ?? 0) + 1);
      }
    }
    return [...counts.entries()].map(([id, count]) => ({ id, count }));
  })();

  /**
   * 芯片列表：已选 Provider 的模型 + 手输但渠道列表里没有的自定义模型。
   * 同一模型只展示一个，count = 提供该模型的已选渠道数。
   */
  const upstreamChips = (() => {
    const list = upstreamCandidates.map(({ id, count }) => ({ id, count }));
    const listed = new Set(list.map((x) => x.id));
    for (const s of selectedUpstreams) {
      if (!listed.has(s)) {
        listed.add(s);
        list.push({ id: s, count: 0 });
      }
    }
    return list;
  })();

  /** 点选上游模型名：多选开关 */
  const toggleUpstream = (id: string) => {
    setSelectedUpstreams((cur) =>
      cur.includes(id) ? cur.filter((x) => x !== id) : [...cur, id],
    );
  };

  /** 把输入框里的自定义模型名加入多选列表 */
  const addUpstreamDraft = () => {
    const v = upstreamDraft.trim();
    if (!v) return;
    setSelectedUpstreams((cur) => (cur.includes(v) ? cur : [...cur, v]));
    setUpstreamDraft("");
  };

  // 按模型名分组：保持首次出现顺序，组内保持配置中的原始顺序
  const groups = useMemo<RouteGroup[]>(() => {
    const map = new Map<string, { route: RouteConfig; idx: number }[]>();
    config.routes.forEach((route, idx) => {
      const list = map.get(route.model) ?? [];
      list.push({ route, idx });
      map.set(route.model, list);
    });
    return [...map.entries()].map(([model, routes]) => ({ model, routes }));
  }, [config.routes]);

  /** 打开添加弹窗（分组内添加时预填并锁定模型名，上游模型名也预选同名） */
  const openAdd = (model = "") => {
    const m = model.trim();
    setNewRoute(emptyRoute(config.providers[0]?.id ?? ""));
    setSelectedUpstreams(m ? [m] : []);
    setUpstreamDraft("");
    setFixedModel(m || null);
    setSelectedProviders(
      config.providers[0] ? [config.providers[0].id] : [],
    );
    setAdding(true);
  };

  const toggleNewProvider = (id: string) => {
    setSelectedProviders((cur) =>
      cur.includes(id) ? cur.filter((x) => x !== id) : [...cur, id],
    );
  };

  const addRoute = async () => {
    // 输入框里尚未回车的自定义模型名也纳入本次添加
    const models = [...selectedUpstreams];
    const draft = upstreamDraft.trim();
    if (draft && !models.includes(draft)) models.push(draft);
    // 分组内添加且未选模型 → 建"跟随请求模型"路由（upstream 为空）
    const upstreams = models.length > 0 ? models : fixedModel ? [""] : [];
    if (upstreams.length === 0) {
      toast("请选择或输入上游模型名", "err");
      return;
    }
    if (selectedProviders.length === 0) {
      toast("请至少选择一个上游 Provider", "err");
      return;
    }

    const existing = new Set(config.routes.map(routeKey));
    const routes: RouteConfig[] = [];
    let skipped = 0;
    for (const upstream of upstreams) {
      // 路由名默认直接使用上游模型名；分组内添加时沿用分组模型名
      const model = (fixedModel ?? upstream).trim();
      // 上游名与路由名一致时存空串（跟随请求模型），与去重口径保持一致
      const upstreamValue = upstream && upstream !== model ? upstream : "";
      // 已知模型只建到实际提供它的渠道（自定义模型则建到全部已选渠道）
      const knownProviders = enabledProviders.filter(
        (p) =>
          selectedProviders.includes(p.id) &&
          upstream !== "" &&
          p.models.includes(upstream),
      );
      const pids =
        knownProviders.length > 0
          ? knownProviders.map((p) => p.id)
          : selectedProviders;
      for (const pid of pids) {
        const key = routeKey({ model, provider: pid, upstream_model: upstreamValue });
        if (existing.has(key)) {
          skipped += 1;
          continue;
        }
        existing.add(key);
        routes.push({ ...emptyRoute(pid), model, upstream_model: upstreamValue });
      }
    }
    if (routes.length === 0) {
      toast("所选路由均已存在，未新增", "err");
      return;
    }
    await save({ ...config, routes: [...config.routes, ...routes] });
    setAdding(false);
    setFixedModel(null);
    setSelectedUpstreams([]);
    setUpstreamDraft("");
    setNewRoute(emptyRoute(config.providers[0]?.id ?? ""));
    toast(
      `已添加 ${routes.length} 条路由${skipped > 0 ? `，跳过 ${skipped} 条已存在` : ""}`,
    );
  };

  /** 开始重命名某个模型分组（该分组下所有路由一起改名） */
  const startRename = (model: string) => {
    setEditingModel(model);
    setDraftModel(model);
  };

  /** 提交模型名重命名：空名 / 未变化 / 与已有分组重名时放弃 */
  const commitRename = async () => {
    if (editingModel === null) return;
    const prev = editingModel;
    const next = draftModel.trim();
    setEditingModel(null);
    if (!next || next === prev) return;
    if (config.routes.some((r) => r.model === next)) {
      toast(`模型「${next}」已存在，请换一个名称`, "err");
      return;
    }
    await save({
      ...config,
      routes: config.routes.map((r) =>
        r.model === prev ? { ...r, model: next } : r,
      ),
    });
    toast(`已将「${prev}」重命名为「${next}」`);
  };

  /** 快速添加：把所选渠道的可用模型批量建为路由（模型名不改写，已存在的跳过） */
  const quickProviders = config.providers.filter(
    (p) => p.enabled && quick?.providers.includes(p.id),
  );

  /** 所选渠道的模型并集（按名称去重，附提供该模型的渠道数与类别） */
  const quickModelChips = (() => {
    const map = new Map<string, { id: string; count: number; category?: string }>();
    for (const p of quickProviders) {
      for (const m of p.models) {
        const cur = map.get(m);
        if (cur) {
          cur.count += 1;
        } else {
          map.set(m, { id: m, count: 1, category: p.model_categories?.[m] });
        }
      }
    }
    return [...map.values()];
  })();

  const openQuick = () => {
    const p = enabledProviders[0];
    setQuick(p ? { providers: [p.id], selected: new Set(p.models) } : null);
  };

  /** 勾选/取消渠道：保留仍可用的已选模型，新加渠道的模型自动勾选 */
  const toggleQuickProvider = (pid: string) => {
    setQuick((q) => {
      if (!q) return q;
      const on = q.providers.includes(pid);
      const providers = on
        ? q.providers.filter((x) => x !== pid)
        : [...q.providers, pid];
      const available = new Set(
        config.providers
          .filter((p) => providers.includes(p.id))
          .flatMap((p) => p.models),
      );
      const next = new Set([...q.selected].filter((m) => available.has(m)));
      if (!on) {
        const added = config.providers.find((p) => p.id === pid);
        for (const m of added?.models ?? []) next.add(m);
      }
      return { ...q, providers, selected: next };
    });
  };

  const toggleQuickModel = (m: string) => {
    setQuick((q) => {
      if (!q) return q;
      const next = new Set(q.selected);
      if (next.has(m)) {
        next.delete(m);
      } else {
        next.add(m);
      }
      return { ...q, selected: next };
    });
  };

  const addQuickRoutes = async () => {
    if (!quick || quickProviders.length === 0) return;
    const existing = new Set(config.routes.map(routeKey));
    const routes: RouteConfig[] = [];
    let skipped = 0;
    for (const p of quickProviders) {
      for (const m of p.models) {
        if (!quick.selected.has(m)) continue;
        const key = routeKey({ model: m, provider: p.id, upstream_model: "" });
        if (existing.has(key)) {
          skipped += 1;
          continue;
        }
        existing.add(key);
        routes.push({ ...emptyRoute(p.id), model: m });
      }
    }
    if (routes.length === 0) {
      toast("所选模型均已存在路由", "err");
      return;
    }
    await save({ ...config, routes: [...config.routes, ...routes] });
    setQuick(null);
    toast(
      `已为 ${quickProviders.length} 个渠道添加 ${routes.length} 条路由${
        skipped > 0 ? `，跳过 ${skipped} 条已存在` : ""
      }`,
    );
  };

  const changeProvider = async (idx: number, provider: string) => {
    await save({
      ...config,
      routes: config.routes.map((r, i) => (i === idx ? { ...r, provider } : r)),
    });
  };

  const changeUpstreamModel = async (idx: number, upstreamModel: string) => {
    const route = config.routes[idx];
    if (!route) return;
    // 与模型名相同视为"跟随请求模型"，统一存空串（与去重口径一致）
    const trimmed = upstreamModel.trim();
    const next = trimmed === route.model ? "" : trimmed;
    if (next === (route.upstream_model ?? "")) return;
    await save({
      ...config,
      routes: config.routes.map((r, i) =>
        i === idx ? { ...r, upstream_model: next } : r,
      ),
    });
  };

  const changeWeight = async (idx: number, weight: number) => {
    await save({
      ...config,
      routes: config.routes.map((r, i) =>
        i === idx ? { ...r, weight: Math.max(1, weight) } : r,
      ),
    });
  };

  const toggleDisabled = async (idx: number) => {
    await save({
      ...config,
      routes: config.routes.map((r, i) =>
        i === idx ? { ...r, disabled: !r.disabled } : r,
      ),
    });
  };

  const removeRoute = async (idx: number) => {
    await save({ ...config, routes: config.routes.filter((_, i) => i !== idx) });
    // 删除后后续路由的索引会整体前移，行内草稿若按索引缓存会错位写到下一行，
    // 这里直接清空草稿（删除是低频操作，不影响输入体验）
    setDraftUpstream({});
    toast("已删除路由");
  };

  /** 删除某个模型分组下的全部路由 */
  const removeGroup = async (model: string) => {
    const routes = config.routes.filter((r) => r.model === model);
    if (routes.length === 0) return;
    if (!confirm(`删除模型「${model}」的全部 ${routes.length} 条路由？`)) return;
    await save({
      ...config,
      routes: config.routes.filter((r) => r.model !== model),
    });
    setDraftUpstream({});
    toast(`已删除「${model}」的 ${routes.length} 条路由`);
  };

  const saveOverrides = async () => {
    if (!editingOverrides) return;
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(overridesJson || "{}");
    } catch {
      toast("overrides 不是合法 JSON", "err");
      return;
    }
    await save({
      ...config,
      routes: config.routes.map((r, i) =>
        i === editingOverridesIdx ? { ...r, overrides: parsed } : r,
      ),
    });
    setEditingOverrides(null);
    toast("已保存参数改写");
  };

  const overridesSummary = (o: Record<string, unknown>) => {
    const keys = Object.keys(o);
    return keys.length === 0 ? "无" : keys.join(", ");
  };

  return (
    <>
      <div className="card" style={{ padding: "14px 20px", display: "flex", justifyContent: "space-between", alignItems: "center" }}>
        <span style={{ color: "var(--text-2)", fontSize: 13 }}>
          共 {config.routes.length} 条路由 · {groups.length} 个模型 ·{" "}
          <span style={{ color: "var(--text-3)" }}>
            同一模型多条路由可做负载均衡；未配置路由的模型按 Provider 的模型列表自动匹配
          </span>
        </span>
        <div style={{ display: "flex", gap: 8 }}>
          <Button onClick={openQuick} disabled={enabledProviders.length === 0} title="把某个渠道的可用模型一次性批量添加为路由">
            <Zap size={14} /> 快速添加
          </Button>
          <Button variant="primary" onClick={() => openAdd()} disabled={enabledProviders.length === 0}>
            <Plus size={15} /> 添加路由
          </Button>
        </div>
      </div>

      {config.routes.length === 0 ? (
        <div className="card">
          <div className="empty">
            <Waypoints size={30} />
            <div>还没有路由规则。模型请求会按 Provider 列表自动匹配；添加路由可精确控制转发与参数改写。同名模型多条路由可启用负载均衡。</div>
          </div>
        </div>
      ) : (
        <div className="route-list">
          {groups.map((group) => {
            // 只有启用中的路由参与分发，权重占比也只在它们之间计算
            const active = group.routes.filter((x) => !x.route.disabled);
            const totalWeight = active.reduce((s, x) => s + (x.route.weight ?? 1), 0);
            const showPct = active.length > 1 && totalWeight > 0;

            return (
              <div className="route-group" key={group.model}>
                <div className="route-group-head">
                  {editingModel === group.model ? (
                    <input
                      className="input mono"
                      style={{
                        width: 220,
                        padding: "3px 8px",
                        fontWeight: 650,
                        fontSize: 13.5,
                      }}
                      value={draftModel}
                      autoFocus
                      onChange={(e) => setDraftModel(e.target.value)}
                      onBlur={commitRename}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          (e.target as HTMLInputElement).blur();
                        } else if (e.key === "Escape") {
                          setEditingModel(null);
                        }
                      }}
                      title="输入新的路由（模型）名称，回车或失焦保存"
                    />
                  ) : (
                    <span
                      className="model"
                      style={{ cursor: "pointer" }}
                      title={`${group.model}（点击重命名）`}
                      onClick={() => startRename(group.model)}
                    >
                      {group.model}
                    </span>
                  )}
                  <Button
                    size="sm"
                    variant="danger"
                    onClick={() => removeGroup(group.model)}
                    title={`删除「${group.model}」的全部 ${group.routes.length} 条路由`}
                  >
                    <Trash2 size={13} />
                  </Button>
                  <span className="chip">{group.routes.length} 条</span>
                  {active.length > 1 && lbEnabled && (
                    <span
                      className="chip"
                      style={{
                        color: "var(--accent-strong)",
                        borderColor: "var(--accent-line)",
                        background: "var(--accent-soft)",
                      }}
                      title="该模型有多条启用路由，请求会按加权轮询分配；失败渠道冷却后自动切换"
                    >
                      轮询
                    </span>
                  )}
                  {active.length === 0 && (
                    <span
                      className="chip"
                      style={{ color: "var(--rose)", borderColor: "var(--rose-line)" }}
                    >
                      全部停用
                    </span>
                  )}
                  <span className="spacer" />
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => openAdd(group.model)}
                    title={`为 ${group.model} 再添加一条路由`}
                  >
                    <Plus size={13} /> 添加
                  </Button>
                </div>

                <div className="route-row head">
                  <span>上游模型名</span>
                  <span>上游 Provider</span>
                  <span>权重</span>
                  <span>参数改写</span>
                  <span>启用</span>
                  <span />
                </div>

                {group.routes.map(({ route: r, idx }) => {
                  const pct =
                    showPct && !r.disabled && totalWeight > 0
                      ? Math.round(((r.weight ?? 1) / totalWeight) * 100)
                      : null;
                  return (
                    <div className={`route-row ${r.disabled ? "off" : ""}`} key={idx}>
                      <input
                        className="input mono"
                        value={draftUpstream[idx] ?? r.upstream_model ?? ""}
                        placeholder={group.model}
                        onChange={(e) =>
                          setDraftUpstream((d) => ({ ...d, [idx]: e.target.value }))
                        }
                        onBlur={(e) => {
                          changeUpstreamModel(idx, e.target.value);
                          setDraftUpstream((d) => {
                            const { [idx]: _, ...rest } = d;
                            return rest;
                          });
                        }}
                        title="转发到上游时使用的模型名；留空则沿用客户端请求的 model"
                      />

                      <select
                        className="select mono"
                        value={r.provider}
                        onChange={(e) => changeProvider(idx, e.target.value)}
                        title="选择转发到哪个上游"
                      >
                        {config.providers.map((p) => (
                          <option key={p.id} value={p.id} disabled={!p.enabled}>
                            {p.name} ({p.id}){p.enabled ? "" : " · 已停用"}
                          </option>
                        ))}
                      </select>

                      <div className="weight-cell">
                        <input
                          className="input mono"
                          type="number"
                          min={1}
                          value={r.weight ?? 1}
                          onChange={(e) => changeWeight(idx, parseInt(e.target.value) || 1)}
                          title="负载均衡权重（weighted 策略时生效）"
                        />
                        {pct != null && <span className="pct">{pct}%</span>}
                      </div>

                      <button
                        className="btn ghost sm"
                        onClick={() => {
                          setEditingOverrides(r);
                          setEditingOverridesIdx(idx);
                          setOverridesJson(JSON.stringify(r.overrides, null, 2));
                        }}
                        title="编辑参数改写（temperature 等）"
                        style={{ justifyContent: "flex-start", overflow: "hidden" }}
                      >
                        <SlidersHorizontal size={13} />
                        <span
                          style={{
                            overflow: "hidden",
                            textOverflow: "ellipsis",
                            whiteSpace: "nowrap",
                          }}
                        >
                          {overridesSummary(r.overrides)}
                        </span>
                      </button>

                      <div className="switch-cell">
                        <Switch
                          checked={!r.disabled}
                          onChange={() => toggleDisabled(idx)}
                        />
                        <span>{r.disabled ? "停用" : "启用"}</span>
                      </div>

                      <div style={{ display: "flex", justifyContent: "flex-end" }}>
                        <Button size="sm" variant="danger" onClick={() => removeRoute(idx)} title="删除该路由">
                          <Trash2 size={13} />
                        </Button>
                      </div>
                    </div>
                  );
                })}
              </div>
            );
          })}
        </div>
      )}

      {adding && (
        <Modal title="添加路由" onClose={() => setAdding(false)}>
          {fixedModel && (
            <div className="help" style={{ marginBottom: 10 }}>
              添加到模型「<span className="mono">{fixedModel}</span>
              」——同名模型的多条路由会组成负载均衡候选
            </div>
          )}
          <Field
            label="上游模型名"
            help={
              fixedModel
                ? "可多选：每个模型各建一条路由；留空则沿用客户端请求的 model"
                : "可多选：每个模型 × Provider 各建一条路由；路由名默认使用上游模型名（添加后可在列表点击模型名重命名）"
            }
          >
            <input
              className="input mono"
              value={upstreamDraft}
              placeholder={
                fixedModel
                  ? "输入自定义模型名，回车加入（可选）"
                  : "点选下方模型，或输入自定义模型名后回车加入"
              }
              autoFocus={!fixedModel}
              onChange={(e) => setUpstreamDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addUpstreamDraft();
                }
              }}
            />
            {selectedProviders.length > 0 ? (
              <>
                <div className="model-fetch-bar">
                  <span className="model-fetch-meta">
                    已选 {selectedUpstreams.length} 个模型
                  </span>
                  <span className="spacer" />
                  <button
                    className="link-btn"
                    onClick={() => {
                      setSelectedUpstreams([]);
                      setUpstreamDraft("");
                    }}
                  >
                    清空
                  </button>
                </div>
                <div className="model-chip-cloud upstream-chips">
                  {fixedModel && (
                    <button
                      type="button"
                      className={`model-chip${
                        selectedUpstreams.length === 0 && !upstreamDraft.trim() ? " on" : ""
                      }`}
                      onClick={() => {
                        setSelectedUpstreams([]);
                        setUpstreamDraft("");
                      }}
                      title="不改写：沿用客户端请求的 model"
                    >
                      跟随请求模型
                    </button>
                  )}
                  {upstreamChips.map(({ id, count }) => {
                    const on = selectedUpstreams.includes(id);
                    return (
                      <button
                        key={id}
                        type="button"
                        className={`model-chip${on ? " on" : ""}`}
                        onClick={() => toggleUpstream(id)}
                      >
                        {on && <Check size={11} className="chip-check" />}
                        {id}
                        {count > 1 && (
                          <span className="model-chip-ctx" title={`${count} 个已选渠道都提供该模型`}>
                            ×{count} 渠道
                          </span>
                        )}
                      </button>
                    );
                  })}
                </div>
              </>
            ) : (
              <span className="help">先在下方选择 Provider，即可从其模型列表中点选</span>
            )}
          </Field>
          <Field
            label="转发到 Provider"
            help="可多选：每个模型 × 每个 Provider 各创建一条路由，组成负载均衡候选；已存在的相同路由会自动跳过"
          >
            <div className="model-fetch-bar">
              <span className="model-fetch-meta">
                已选 {selectedProviders.length} / {enabledProviders.length}
              </span>
              <span className="spacer" />
              <button
                className="link-btn"
                onClick={() => setSelectedProviders(enabledProviders.map((p) => p.id))}
              >
                全选
              </button>
              <button className="link-btn" onClick={() => setSelectedProviders([])}>
                清空
              </button>
            </div>
            {enabledProviders.length === 0 ? (
              <span className="help">（无可用 Provider）</span>
            ) : (
              <div className="model-chip-cloud provider-chips">
                {enabledProviders.map((p) => {
                  const on = selectedProviders.includes(p.id);
                  return (
                    <button
                      key={p.id}
                      type="button"
                      className={`model-chip${on ? " on" : ""}`}
                      onClick={() => toggleNewProvider(p.id)}
                    >
                      {on && <Check size={11} className="chip-check" />}
                      {p.name} ({p.id})
                    </button>
                  );
                })}
              </div>
            )}
          </Field>
          <Field label="权重" help="负载均衡加权策略（weighted）时生效，默认 1">
            <input
              className="input mono"
              type="number"
              min={1}
              style={{ width: 100 }}
              value={newRoute.weight ?? 1}
              onChange={(e) => setNewRoute({ ...newRoute, weight: parseInt(e.target.value) || 1 })}
            />
          </Field>
          <div className="form-actions">
            <Button variant="ghost" onClick={() => setAdding(false)}>取消</Button>
            <Button variant="primary" onClick={addRoute}>添加</Button>
          </div>
        </Modal>
      )}

      {quick && (
        <Modal title="快速添加路由" onClose={() => setQuick(null)}>
          <Field
            label="选择 Provider"
            help="可多选：把所选渠道的「可用模型」批量添加为路由（每个模型 × 每个提供它的渠道各一条）：路由模型名 = 渠道模型名，不改写转发名；已存在的相同路由自动跳过"
          >
            <div className="model-fetch-bar">
              <span className="model-fetch-meta">
                已选 {quick.providers.length} / {enabledProviders.length}
              </span>
              <span className="spacer" />
              <button
                className="link-btn"
                onClick={() =>
                  setQuick({
                    providers: enabledProviders.map((p) => p.id),
                    selected: new Set(enabledProviders.flatMap((p) => p.models)),
                  })
                }
              >
                全选
              </button>
              <button
                className="link-btn"
                onClick={() =>
                  setQuick({ ...quick, providers: [], selected: new Set() })
                }
              >
                清空
              </button>
            </div>
            {enabledProviders.length === 0 ? (
              <span className="help">（无可用 Provider）</span>
            ) : (
              <div className="model-chip-cloud provider-chips">
                {enabledProviders.map((p) => {
                  const on = quick.providers.includes(p.id);
                  return (
                    <button
                      key={p.id}
                      type="button"
                      className={`model-chip${on ? " on" : ""}`}
                      onClick={() => toggleQuickProvider(p.id)}
                    >
                      {on && <Check size={11} className="chip-check" />}
                      {p.name} ({p.id}) · {p.models.length} 个模型
                    </button>
                  );
                })}
              </div>
            )}
          </Field>

          {quickModelChips.length === 0 ? (
            <div className="help" style={{ padding: "4px 0" }}>
              {quick.providers.length === 0
                ? "请先选择 Provider。"
                : "所选渠道还没有模型。先到「上游 Provider」页编辑该渠道，点击「获取模型列表」后再来快速添加。"}
            </div>
          ) : (
            <>
              <div className="model-fetch-bar">
                <span className="model-fetch-meta">
                  共 {quickModelChips.length} 个模型 · 已勾选 {quick.selected.size} 个
                </span>
                <span className="spacer" />
                <button
                  className="link-btn"
                  onClick={() =>
                    setQuick({
                      ...quick,
                      selected: new Set(quickModelChips.map((m) => m.id)),
                    })
                  }
                >
                  全选
                </button>
                <button
                  className="link-btn"
                  onClick={() => setQuick({ ...quick, selected: new Set() })}
                >
                  清空
                </button>
              </div>
              <div className="model-chip-cloud quick-chips">
                {quickModelChips.map(({ id, count, category }) => {
                  const meta = category ? CATEGORY_META[category] : undefined;
                  return (
                    <button
                      key={id}
                      type="button"
                      className={`model-chip${quick.selected.has(id) ? " on" : ""}`}
                      onClick={() => toggleQuickModel(id)}
                    >
                      {id}
                      {meta && (
                        <span className={`modality-chip ${meta.cls}`}>{meta.label}</span>
                      )}
                      {count > 1 && (
                        <span
                          className="model-chip-ctx"
                          title={`${count} 个已选渠道都提供该模型`}
                        >
                          ×{count} 渠道
                        </span>
                      )}
                    </button>
                  );
                })}
              </div>
            </>
          )}

          <div className="form-actions">
            <Button variant="ghost" onClick={() => setQuick(null)}>取消</Button>
            <Button
              variant="primary"
              onClick={addQuickRoutes}
              disabled={quick.providers.length === 0}
            >
              添加
            </Button>
          </div>
        </Modal>
      )}

      {editingOverrides && (
        <Modal title={`参数改写 · ${editingOverrides.model}`} onClose={() => setEditingOverrides(null)}>
          <Field label="Overrides (JSON)" help={'合并进请求体，覆盖客户端参数，如 {"temperature": 0.2}'}>
            <textarea
              className="textarea"
              rows={8}
              value={overridesJson}
              onChange={(e) => setOverridesJson(e.target.value)}
            />
          </Field>
          <div className="form-actions">
            <Button variant="ghost" onClick={() => setEditingOverrides(null)}>取消</Button>
            <Button variant="primary" onClick={saveOverrides}>保存</Button>
          </div>
        </Modal>
      )}
    </>
  );
}
