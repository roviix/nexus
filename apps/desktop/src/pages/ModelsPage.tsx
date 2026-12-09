/**
 * 模型：网关此刻能接的所有模型，同一系列的档位并成一张卡。
 *
 * 单栏顶栏：左侧收拢为带平台图标的「通道来源」下拉、带品牌图标的「厂商」下拉与按需出现的模态页签；
 * 右侧是即时搜索与刷新。所有计数均为合并档位后的卡片数。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { channelOfModel, localChannels, peerPrefix, type LocalChannel } from "../gateway/channels";
import { applyPricingSnapshot, getPricingMeta } from "../gateway/pricing";
import { meshGetStatus } from "../ipc/api";
import { models as modelsApi, type LocalModel, type Modality } from "../ipc/models";
import type { MeshPeer, MeshStatus } from "../ipc/types";
import { ChannelLogo, routeBlockReason } from "../relay/ChannelPicker";
import { setGatewayRunning } from "../relay/gatewayBus";
import { ModelCard } from "../relay/ModelCard";
import { useRelay } from "../relay/useRelay";
import { VendorLogo } from "../relay/VendorLogo";
import { go, type Route } from "../shell/nav";
import { ShellIcon } from "../shell/ShellIcon";
import {
  ALL_SOURCES,
  filterCards,
  groupLocal,
  modalityRail,
  sourceModels,
  sourceRail,
  vendorLabel,
  vendorRail,
  type CardFilter,
  type SourceInput,
} from "../ui/models";
import { Icon } from "../ui/primitives";
import { readRemembered, writeRemembered } from "../ui/rememberTab";
import { Tabs, type ChoiceItem } from "../ui/Segmented";
import { Select, type SelectOption } from "../ui/Select";
import { TryDrawer, type TryLane } from "./models/TryDrawer";
import "./models/models.css";

const MODALITY_LABEL: Record<Modality, string> = { chat: "对话", image: "图片", video: "视频" };
const MODALITIES: Modality[] = ["chat", "image", "video"];
const NO_FILTER: CardFilter = { query: "", vendor: "all", modality: "all" };
const MODELS_SOURCE_KEY = "models.source";
const MODELS_MODALITY_KEY = "models.modality";

function isNonEmpty(v: string): v is string {
  return v.trim().length > 0;
}

function isModalityFilter(v: string): v is Modality | "all" {
  return v === "all" || v === "chat" || v === "image" || v === "video";
}

function listed(c: LocalChannel): boolean {
  if (c.kind === "mesh" || c.ready) return true;
  return c.lane.candidates.length > 0 && (c.chatModels.length > 0 || Boolean(c.unavailableReason));
}

let cachedModelsMesh: MeshStatus | null = null;

export function ModelsPage({ route, onGo }: { route: Route; onGo: (r: Route) => void }) {
  const relay = useRelay({ catalogs: true });
  const { reload } = relay;
  const [meshStatus, setMeshStatus] = useState<MeshStatus | null>(() => cachedModelsMesh);
  /** 选中的来源：通道 id、Mesh 设备名或节点 id；"all" = 全部。 */
  const [sourceFilter, setSourceFilter] = useState<string>(
    () => route.channel ?? readRemembered(MODELS_SOURCE_KEY, isNonEmpty) ?? ALL_SOURCES,
  );
  const [filter, setFilter] = useState<CardFilter>(() => ({
    ...NO_FILTER,
    modality: readRemembered(MODELS_MODALITY_KEY, isModalityFilter) ?? "all",
  }));
  /** 打开「试一下」时预选的模型；null = 抽屉关着 */
  const [trying, setTrying] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  /** 云端或缓存价目热更到达后触发界面重算展示价格。 */
  const [, setPricingVersion] = useState(0);

  useEffect(() => {
    let alive = true;
    modelsApi
      .pricingSnapshot()
      .then((snap) => {
        if (!alive || !snap) return;
        applyPricingSnapshot(snap);
        setPricingVersion((v) => v + 1);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  useEffect(() => {
    if (route.channel) {
      setSourceFilter(route.channel);
      writeRemembered(MODELS_SOURCE_KEY, route.channel);
    }
  }, [route.channel]);

  const loadMesh = useCallback(
    () =>
      meshGetStatus().then((m) => {
        cachedModelsMesh = m;
        setMeshStatus(m);
      }),
    [],
  );

  useEffect(() => {
    void loadMesh().catch(() => {});
    const timer = setInterval(() => {
      void loadMesh().catch(() => {});
    }, 5000);
    return () => clearInterval(timer);
  }, [loadMesh]);

  const peers: MeshPeer[] = useMemo(() => meshStatus?.peers ?? [], [meshStatus?.peers]);

  const channels = useMemo(
    () => localChannels(relay.gateway, relay.local, peers),
    [relay.gateway, relay.local, peers],
  );

  const sources = useMemo<SourceInput[]>(
    () =>
      channels.filter(listed).map((c) => ({
        id: c.id.toLowerCase(),
        label: c.label,
        platform: c.platform,
        mesh: c.kind === "mesh",
        unavailable: routeBlockReason(c),
      })),
    [channels],
  );

  const bySource = useMemo(() => {
    const map = new Map<string, LocalModel[]>();
    for (const m of relay.local ?? []) {
      const key = channelOfModel(channels, m.id).toLowerCase();
      const list = map.get(key);
      if (list) list.push(m);
      else map.set(key, [m]);
    }
    for (const p of peers) {
      const key = p.device_name.toLowerCase();
      if (map.get(key)?.length) continue;
      map.set(
        key,
        p.remote_models.map((m) => ({
          id: `${key}/${m}`,
          vendor: "nexus-mesh",
          vendorLabel: p.device_name,
          modality: "chat" as const,
          series: `${key}/${m}`,
          variant: "standard",
          aliases: [`mesh/${key}/${m}`],
          note: null,
        })),
      );
    }
    return map;
  }, [relay.local, channels, peers]);

  const rail = useMemo(() => sourceRail(sources, bySource), [sources, bySource]);

  const selected = useMemo(() => {
    const raw = sourceFilter.trim();
    if (!raw || raw.toLowerCase() === ALL_SOURCES) return ALL_SOURCES;
    const peer = peers.find((p) => p.node_id === raw);
    return (peer ? peer.device_name : raw).toLowerCase();
  }, [sourceFilter, peers]);

  const models = useMemo(() => sourceModels(sources, bySource, selected), [sources, bySource, selected]);
  const groups = useMemo(() => groupLocal(models), [models]);
  const shown = useMemo(() => filterCards(groups, filter), [groups, filter]);
  const vendors = useMemo(() => vendorRail(groups, filter), [groups, filter]);
  const modalities = useMemo(() => modalityRail(groups, filter), [groups, filter]);

  const loading = relay.local == null;
  const filtering = filter.query !== "" || filter.vendor !== "all" || filter.modality !== "all";
  const missingSource = selected !== ALL_SOURCES && !rail.tabs.some((t) => t.id === selected);
  const missingChannel = channels.find((c) => c.id.toLowerCase() === selected);
  const missingLabel = missingChannel?.label ?? sourceFilter;

  // 若记住的上次通道已被删除且并非地址显式指定，加载完成后自动回落到「全部通道」。
  useEffect(() => {
    if (!loading && !route.channel && missingSource) {
      setSourceFilter(ALL_SOURCES);
      writeRemembered(MODELS_SOURCE_KEY, ALL_SOURCES);
    }
  }, [loading, route.channel, missingSource]);

  const sourceOptions = useMemo<SelectOption[]>(() => {
    const hasGroups = rail.tabs.some((t) => t.mesh || t.unavailable);
    const opts: SelectOption[] = [
      {
        value: ALL_SOURCES,
        text: "全部通道",
        label: (
          <span className="mdl-opt-row">
            <ShellIcon name="layers" size={13} />
            <span className="truncate">全部通道</span>
          </span>
        ),
        meta: loading ? "—" : rail.all,
      },
    ];
    for (const t of rail.tabs) {
      const group = !hasGroups ? undefined : t.unavailable ? "当前不可用" : t.mesh ? "远端设备" : "本地通道";
      opts.push({
        value: t.id,
        text: t.label,
        group,
        hint: t.unavailable ? `不计入全部：${t.unavailable}` : t.label,
        label: (
          <span className="mdl-opt-row">
            {t.mesh ? <Icon name="mesh" size={14} /> : <ChannelLogo id={t.platform ?? t.id} size={14} />}
            <span className="truncate">{t.label}</span>
          </span>
        ),
        meta: t.n,
      });
    }
    if (missingSource) {
      opts.push({
        value: selected,
        text: missingLabel,
        group: "当前选择",
        label: (
          <span className="mdl-opt-row">
            <ChannelLogo id={missingChannel?.platform ?? selected} size={14} />
            <span className="truncate">{missingLabel}</span>
          </span>
        ),
        meta: 0,
      });
    }
    return opts;
  }, [rail, loading, missingSource, selected, missingLabel, missingChannel]);

  const typeItems = useMemo<ChoiceItem<Modality | "all">[]>(() => {
    const list = [...modalities];
    if (filter.modality !== "all" && !list.some((k) => k.id === filter.modality)) list.push({ id: filter.modality, n: 0 });
    list.sort((a, b) => MODALITIES.indexOf(a.id) - MODALITIES.indexOf(b.id));
    return [
      { value: "all", label: "全部", count: modalities.reduce((n, k) => n + k.n, 0) },
      ...list.map((k) => ({ value: k.id, label: MODALITY_LABEL[k.id], count: k.n })),
    ];
  }, [modalities, filter.modality]);

  const vendorOptions = useMemo<SelectOption[]>(() => {
    const list: SelectOption[] = vendors.map((v) => ({
      value: v.vendor,
      text: v.label,
      label: (
        <span className="mdl-opt-row">
          <VendorLogo vendor={v.vendor} size={14} />
          <span className="truncate">{v.label}</span>
        </span>
      ),
      meta: v.n,
    }));
    if (filter.vendor !== "all" && !vendors.some((v) => v.vendor === filter.vendor)) {
      const lbl = vendorLabel(filter.vendor);
      list.push({
        value: filter.vendor,
        text: lbl,
        label: (
          <span className="mdl-opt-row">
            <VendorLogo vendor={filter.vendor} size={14} />
            <span className="truncate">{lbl}</span>
          </span>
        ),
        meta: 0,
      });
    }
    return [
      {
        value: "all",
        text: "全部厂商",
        label: "全部厂商",
        meta: vendors.reduce((n, v) => n + v.n, 0),
      },
      ...list,
    ];
  }, [vendors, filter.vendor]);

  const chatIds = useMemo(() => models.filter((m) => (m.modality ?? "chat") === "chat").map((m) => m.id), [models]);

  const startGateway = useCallback(async () => {
    await setGatewayRunning(true);
    await reload();
  }, [reload]);

  const sourceLabels = useMemo(() => {
    const m = new Map<string, string>();
    for (const c of channels) m.set(c.id.toLowerCase(), c.label);
    for (const p of peers) {
      m.set(p.device_name.toLowerCase(), p.device_name);
      m.set(peerPrefix(p.device_name).toLowerCase(), p.device_name);
    }
    return m;
  }, [channels, peers]);
  const groupLabel = useCallback((prefix: string) => sourceLabels.get(prefix.toLowerCase()), [sourceLabels]);
  const lane: TryLane = { ready: Boolean(relay.gateway?.running), start: startGateway, modelIds: chatIds, groupLabel };

  const showTypes = typeItems.length > 2 || filter.modality !== "all";
  const showSources = rail.tabs.length > 0 || selected !== ALL_SOURCES;

  async function refresh() {
    setRefreshing(true);
    try {
      const [, , pricingRes] = await Promise.all([
        reload(),
        loadMesh().catch(() => {}),
        modelsApi.refreshPricing().catch(() => null),
      ]);
      if (pricingRes?.snapshot) {
        applyPricingSnapshot(pricingRes.snapshot);
        setPricingVersion((v) => v + 1);
      }
    } finally {
      setRefreshing(false);
    }
  }
  const pricingMeta = getPricingMeta();
  const refreshTip = pricingMeta.generatedAt ? `刷新目录与价格（价目 ${pricingMeta.generatedAt}）` : "刷新";

  return (
    <div className="mdl">
      {trying ? (
        <TryDrawer
          lane={lane}
          initialModel={trying}
          onClose={() => setTrying(null)}
          onGo={(r) => {
            setTrying(null);
            onGo(r);
          }}
        />
      ) : null}

      {/* 单栏顶栏：通道来源（带平台图标）· 厂商（带品牌图标）· 按需模态切换 | 搜索 · 刷新 */}
      <div className="top-rail mdl-top" data-tauri-drag-region>
        <div className="top-rail-nav mdl-filters">
          {showSources ? (
            <Select
              value={selected}
              options={sourceOptions}
              onChange={(v) => {
                setSourceFilter(v);
                writeRemembered(MODELS_SOURCE_KEY, v);
              }}
              label="通道来源"
              searchable={rail.tabs.length > 6}
              searchPlaceholder="搜索通道…"
              popWidth={224}
              renderValue={(opt) => {
                if (!opt || selected === ALL_SOURCES) {
                  return (
                    <span className="mdl-opt-row">
                      <ShellIcon name="layers" size={13} />
                      <span>全部通道</span>
                      {!loading ? <span className="ti-tab-n">{rail.all}</span> : null}
                    </span>
                  );
                }
                const tab = rail.tabs.find((t) => t.id === selected);
                return (
                  <span className="mdl-opt-row">
                    {tab?.mesh ? (
                      <Icon name="mesh" size={13} />
                    ) : (
                      <ChannelLogo id={tab?.platform ?? missingChannel?.platform ?? selected} size={14} />
                    )}
                    <span className="truncate">{tab?.label ?? missingLabel}</span>
                    {tab ? <span className="ti-tab-n">{tab.n}</span> : null}
                  </span>
                );
              }}
            />
          ) : null}

          {vendors.length > 1 || filter.vendor !== "all" ? (
            <Select
              value={filter.vendor}
              options={vendorOptions}
              onChange={(vendor) => setFilter({ ...filter, vendor })}
              label="厂商"
              popWidth={196}
            />
          ) : null}

          {showTypes ? (
            <>
              <span className="ti-tabs-sep" aria-hidden />
              <Tabs
                value={filter.modality}
                items={typeItems}
                onChange={(modality) => {
                  setFilter({ ...filter, modality });
                  writeRemembered(MODELS_MODALITY_KEY, modality);
                }}
                label="模型类型"
              />
            </>
          ) : null}
        </div>

        <div className="top-rail-tools">
          <label className="ti-search top-rail-search">
            <Icon name="search" size={13} />
            <input
              value={filter.query}
              placeholder="搜索模型"
              spellCheck={false}
              aria-label="搜索模型"
              onChange={(e) => setFilter({ ...filter, query: e.target.value })}
              onKeyDown={(e) => {
                if (e.key === "Escape" && filter.query) {
                  e.preventDefault();
                  setFilter({ ...filter, query: "" });
                }
              }}
            />
            {filter.query ? (
              <button type="button" className="ti-search-x" aria-label="清空" onClick={() => setFilter({ ...filter, query: "" })}>
                <Icon name="close" size={10} />
              </button>
            ) : null}
          </label>
          <button
            type="button"
            className="ti-key is-icon tip-end"
            disabled={relay.loading || refreshing}
            onClick={() => void refresh()}
            aria-label="刷新"
            data-tip={refreshTip}
          >
            <Icon name="refresh" size={14} className={relay.loading || refreshing ? "is-spinning" : undefined} />
          </button>
        </div>
      </div>

      {loading ? (
        <div className="mdl-grid">
          {[0, 1, 2, 3, 4, 5].map((i) => (
            <div key={i} className="skeleton mdl-skel" />
          ))}
        </div>
      ) : shown.length === 0 ? (
        !filtering && selected === ALL_SOURCES ? (
          <div className="mdl-empty">
            <p>暂无可用模型</p>
            <p className="mdl-empty-hint">配置好通道并挑入账号后，支持的模型会自动列在这里。</p>
            <button type="button" className="ti-key is-sm" onClick={() => onGo(go("channels"))}>
              前往通道
            </button>
          </div>
        ) : (
          <div className="mdl-empty">
            <p>没有匹配的模型</p>
            {missingSource ? <p className="mdl-empty-hint">{missingLabel} 当前没有可用模型</p> : null}
            <button
              type="button"
              className="ti-key is-sm"
              onClick={() => {
                setFilter(NO_FILTER);
                if (missingSource) setSourceFilter(ALL_SOURCES);
              }}
            >
              清除筛选
            </button>
          </div>
        )
      ) : (
        <div className="mdl-grid">
          {shown.map((g) => (
            <ModelCard
              key={g.key}
              g={g}
              onTry={(id) =>
                g.modality === "image" || g.modality === "video"
                  ? onGo(go("playground", { view: g.modality, model: id }))
                  : setTrying(id)
              }
            />
          ))}
        </div>
      )}
    </div>
  );
}
