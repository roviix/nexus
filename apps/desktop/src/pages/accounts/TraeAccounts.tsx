/**
 * 账号 · Trae（国内版 trae.cn / 国际版 trae.ai）。
 *
 * 同时支持国内版与国际版（含个人与企业席位）：浏览器一键授权、扫描本机已登录 Trae 客户端、
 * 或粘贴回调链接与 JSON，内置套餐余量查询及国内版每日签到领积分。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, trae } from "../../ipc/api";
import type {
  GatewayStatus,
  TraeAccount,
  TraeBackend,
  TraeLoginSession,
} from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { VendorLogo } from "../../relay/VendorLogo";
import type { Route } from "../../shell/nav";
import { timeAgo } from "../../ui/format";
import { Banner, Empty, ErrorNote, Icon, Modal, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { usageTone } from "../../ui/usage";
import { AccountsToolbar, type MenuItem, type StatusPillItem } from "./AccountsToolbar";
import { ChannelChips, ChannelPickRow, initialChannelPick, type ChannelPick } from "./ChannelChips";
import { channelsOfAccount, loadAutoPlace, placeAndToast, saveAutoPlace } from "./channelPlacement";
import { eachLimit, SkeletonCards } from "./ChatGptProviderParts";
import { GatewayCard, type GatewayQuotaRow } from "./GatewayCard";
import { accountsChanged } from "./platformCounts";
import { SimpleAccountDrawer } from "./SimpleAccountDrawer";
import "./acct-device.css";

type ViewFilter = "all" | "ok" | "attention" | "paused";
type AddTab = "browser" | "local" | "paste";

const CARD_HEIGHT = 210;

let cachedTrae: TraeAccount[] | null = null;

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, "");
}

function bucketOf(a: TraeAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" ? "ok" : "attention";
}

function quotaRowsOf(a: TraeAccount): GatewayQuotaRow[] {
  const u = a.usage;
  if (!u || u.unlimited || u.limit <= 0) return [];
  const pct =
    u.usedPercent != null
      ? Math.max(0, Math.min(100, u.usedPercent))
      : Math.max(0, Math.min(100, (u.used / u.limit) * 100));
  const unitSuffix = u.unit === "usd" ? "$" : "";
  const hint =
    u.unit === "usd"
      ? `剩余 $${fmtNum(u.remaining)} / 共 $${fmtNum(u.limit)}`
      : `剩余 ${fmtNum(u.remaining)}${unitSuffix} / 共 ${fmtNum(u.limit)}${unitSuffix}`;
  return [
    {
      key: "quota",
      label: a.backend === "global" ? "套餐额度" : "积分额度",
      hint,
      percent: Math.round(pct),
    },
  ];
}

export function TraeAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<TraeAccount[] | null>(() => cachedTrae);
  const [status, setStatus] = useState<GatewayStatus | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [view, setView] = useState<ViewFilter>("all");
  const [query, setQuery] = useState("");
  const [refreshing, setRefreshing] = useState<Set<string>>(new Set());
  const [checkingIn, setCheckingIn] = useState<Set<string>>(new Set());
  const [bulk, setBulk] = useState(false);
  const [adding, setAdding] = useState(false);
  const [openId, setOpenId] = useState<string | null>(null);
  const opened = useMemo(() => (accounts ?? []).find((a) => a.id === openId) ?? null, [accounts, openId]);

  const reloadStatus = useCallback(async () => {
    try {
      setStatus(await gateway.status());
    } catch {
      /* 网关状态读失败不阻塞账号列表 */
    }
  }, []);

  const reload = useCallback(async () => {
    try {
      const [list] = await Promise.all([trae.list(), reloadStatus()]);
      cachedTrae = list;
      setAccounts(list);
      setError(null);
    } catch (err) {
      setError(err);
    }
  }, [reloadStatus]);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => onGatewayChanged(() => void reloadStatus()), [reloadStatus]);

  const all = accounts ?? [];
  const lane = useMemo(() => laneOf(status, "trae"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.screenName, a.uid, a.enterpriseHost, a.note].some((s) =>
        s?.toLowerCase().includes(q),
      ),
    );
  }, [all, query]);

  const statusItems = useMemo<StatusPillItem<ViewFilter>[]>(() => {
    const counts = { ok: 0, attention: 0, paused: 0 };
    for (const a of searched) counts[bucketOf(a)] += 1;
    const items: StatusPillItem<ViewFilter>[] = [
      { value: "all", label: "全部", count: searched.length },
    ];
    if (counts.ok > 0 || view === "ok") {
      items.push({ value: "ok", label: "可用", count: counts.ok, dot: "long_lived" });
    }
    if (counts.attention > 0 || view === "attention") {
      items.push({ value: "attention", label: "需重新登录", count: counts.attention, dot: "logged_out" });
    }
    if (counts.paused > 0 || view === "paused") {
      items.push({ value: "paused", label: "已暂停", count: counts.paused, dot: "dead" });
    }
    return items;
  }, [searched, view]);

  const shown = useMemo(
    () => (view === "all" ? searched : searched.filter((a) => bucketOf(a) === view)),
    [searched, view],
  );

  const refreshOne = async (a: TraeAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await trae.refreshQuota(a.id);
      await reload();
    } catch (err) {
      toast.error(`没能刷新 ${a.label} 的额度`, { detail: err });
    } finally {
      setRefreshing((s) => {
        const next = new Set(s);
        next.delete(a.id);
        return next;
      });
    }
  };

  const refreshShown = async () => {
    const targets = shown.filter((a) => a.status === "active");
    if (!targets.length || bulk) return;
    setBulk(true);
    try {
      await eachLimit(targets, 3, async (a) => {
        try {
          await trae.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 Trae 账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const handleCheckin = async (a: TraeAccount) => {
    setCheckingIn((s) => new Set(s).add(a.id));
    try {
      const updated = await trae.checkin(a.id);
      toast.ok(updated.checkin?.message || "签到已完成");
      await reload();
    } catch (err) {
      toast.error("签到没成功", { detail: err });
    } finally {
      setCheckingIn((s) => {
        const next = new Set(s);
        next.delete(a.id);
        return next;
      });
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await trae.importLocal(true);
      if (report.imported.length === 0) {
        toast.info("这台电脑上还没有找到已登录的 Trae 客户端会话");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.imported.length} 个 Trae 账号并放入默认通道`);
    } catch (err) {
      toast.error("扫描本机账号失败", { detail: err });
    }
  };

  const handleToggle = async (a: TraeAccount) => {
    try {
      await trae.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: TraeAccount) => {
    try {
      await trae.remove(a.id);
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已删除 ${a.label}`);
    } catch (err) {
      toast.error("删除失败", { detail: err });
      throw err;
    }
  };

  const loaded = accounts !== null;
  const narrowed = view !== "all" || query.trim() !== "";
  const more: MenuItem[] = [
    {
      label: "扫描本机已登录账号",
      hint: "读取这台电脑上 Trae 国内版或国际版客户端的登录态",
      icon: "folder",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void trae
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 Trae 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索昵称、UID、企业域名、备注" }}
          refresh={
            loaded
              ? {
                  busy: bulk,
                  onClick: () => void refreshShown(),
                  label: narrowed ? `刷新当前 ${shown.length} 个账号的额度` : "刷新额度",
                  disabled: shown.length === 0,
                }
              : undefined
          }
          more={loaded ? more : []}
          add={{ label: "添加账号", onClick: () => setAdding(true) }}
        />
      ) : null}

      <ErrorNote error={error} onRetry={() => void reload()} />

      {!loaded ? (
        <SkeletonCards height={CARD_HEIGHT} count={2} />
      ) : all.length === 0 ? (
        error ? null : (
          <Empty
            title="还没有 Trae 账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  添加 Trae 账号
                </button>
                <button type="button" className="btn" onClick={() => void quickScanLocal()}>
                  扫描本机 Trae 客户端
                </button>
              </div>
            }
          >
            同时支持国内版（trae.cn，内置每日签到领积分）与国际版（trae.ai），浏览器一键登录或直接读取本机 Trae 客户端会话，同一通道内可按模型自动选号。
          </Empty>
        )
      ) : shown.length === 0 ? (
        <Empty
          icon={null}
          title="没有对得上的账号"
          action={
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => {
                setQuery("");
                setView("all");
              }}
            >
              清除筛选
            </button>
          }
        >
          换个关键词，或者放宽筛选。
        </Empty>
      ) : (
        <div className="accts">
          {shown.map((a) => {
            const rows = quotaRowsOf(a);
            const pct = rows[0]?.percent ?? null;
            const isCurrent = lane.current?.toLowerCase() === a.label.toLowerCase();
            const needsLogin = a.status !== "active";
            const tone = !a.enabled
              ? "none"
              : needsLogin
                ? "warn"
                : pct != null
                  ? usageTone(pct)
                  : "ok";
            const modelCount = a.models.length || 9;
            const planLabel = a.enterpriseHost
              ? `${a.backend === "global" ? "国际" : "国内"}企业版`
              : a.usage?.plan || (a.backend === "global" ? "国际版" : "国内版");

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="trae" size={14} />}
                title={a.label}
                plan={planLabel}
                badges={
                  <span className="row" style={{ gap: 4 }}>
                    <span className="pill tiny">{modelCount} 模型</span>
                    {a.checkin?.checkedInToday ? (
                      <span className="pill tiny">今日已签</span>
                    ) : null}
                  </span>
                }
                tone={tone}
                current={isCurrent}
                currentLabel="网关在用"
                highlighted={a.id === openId}
                dimmed={!a.enabled || needsLogin}
                onOpen={() => setOpenId(a.id)}
                rows={rows}
                blank={
                  needsLogin || rows.length > 0
                    ? undefined
                    : "已就绪，点右下角刷新查看剩余积分或额度"
                }
                needsLogin={needsLogin}
                problem={a.lastError}
                reloginLabel="重新登录"
                onRelogin={() => setAdding(true)}
                refreshing={refreshing.has(a.id)}
                refreshLabel="刷新额度"
                onRefresh={() => void refreshOne(a)}
                stamp={a.lastCheckedAt ? timeAgo(a.lastCheckedAt) : null}
                chips={
                  channelsOfAccount(status, "trae", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="trae"
                      platformLabel="Trae"
                      accountId={a.id}
                      addable={a.enabled && !needsLogin}
                      onChanged={async () => {
                        await reloadStatus();
                        gatewayChanged();
                      }}
                    />
                  ) : undefined
                }
              />
            );
          })}
        </div>
      )}

      {opened ? (
        <SimpleAccountDrawer
          status={status}
          platform="trae"
          platformLabel="Trae"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="trae" size={16} />}
          plan={
            opened.enterpriseHost
              ? `${opened.backend === "global" ? "国际" : "国内"}企业版`
              : opened.usage?.plan || (opened.backend === "global" ? "国际版" : "国内版")
          }
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新查看剩余积分或额度。"
          fields={[
            { label: "区域", value: opened.backend === "global" ? "国际版" : "国内版" },
            { label: "可用模型", value: `${opened.models.length || 9} 个` },
            ...(opened.enterpriseHost ? [{ label: "企业域名", value: opened.enterpriseHost, mono: true }] : []),
          ]}
          refreshing={refreshing.has(opened.id)}
          onClose={() => setOpenId(null)}
          onRefresh={() => refreshOne(opened)}
          onRelogin={() => {
            setOpenId(null);
            setAdding(true);
          }}
          extraAction={
            opened.backend === "domestic"
              ? {
                  label: "每日签到",
                  busy: checkingIn.has(opened.id),
                  title: "执行国内版每日签到领取积分",
                  onClick: () => handleCheckin(opened),
                }
              : null
          }
          onToggle={async () => handleToggle(opened)}
          onRemove={() => handleRemove(opened)}
          onStatusChanged={async () => {
            await reloadStatus();
            gatewayChanged();
          }}
        />
      ) : null}

      {adding ? (
        <TraeAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "trae",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 Trae 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function TraeAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("browser");
  const [backend, setBackend] = useState<TraeBackend>("domestic");
  const [enterprise, setEnterprise] = useState(false);
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "trae", loadAutoPlace()),
  );
  const [note, setNote] = useState("");

  // ── 浏览器授权态 ──
  const [login, setLogin] = useState<TraeLoginSession | null>(null);
  const [starting, setStarting] = useState(false);
  const [loginErr, setLoginErr] = useState<string | null>(null);
  const [copiedUrl, setCopiedUrl] = useState(false);

  // ── 本机扫描态 ──
  const [scanning, setScanning] = useState(false);
  const [scanErr, setScanErr] = useState<string | null>(null);

  // ── 粘贴导入态 ──
  const [text, setText] = useState("");
  const [pasting, setPasting] = useState(false);
  const [pasteErr, setPasteErr] = useState<string | null>(null);

  const beginBrowserLogin = async () => {
    setStarting(true);
    setLoginErr(null);
    try {
      const next = await trae.loginStart(backend, enterprise);
      setLogin(next);
      await openUrl(next.authUrl).catch(() => {});
    } catch (err) {
      setLoginErr(errorText(err));
    } finally {
      setStarting(false);
    }
  };

  useEffect(() => {
    if (tab !== "browser" || !login) return;
    let cancelled = false;
    const timer = window.setInterval(() => {
      void trae
        .loginPoll(login.sessionId, note.trim() || undefined, false)
        .then((res) => {
          if (cancelled) return;
          if (res.state === "complete") {
            saveAutoPlace(pick.on);
            void onAdded([res.account.id], pick, `已添加 ${res.account.label}`);
          } else if (res.state === "failed") {
            setLoginErr(res.message);
            setLogin(null);
          }
        })
        .catch((err) => {
          if (!cancelled) {
            setLoginErr(errorText(err));
            setLogin(null);
          }
        });
    }, 2000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [tab, login, note, pick, onAdded]);

  const runLocalScan = async () => {
    setScanning(true);
    setScanErr(null);
    try {
      saveAutoPlace(pick.on);
      const report = await trae.importLocal(false);
      if (report.imported.length === 0) {
        setScanErr("这台电脑上还没有找到已登录的 Trae 客户端会话（Trae / Trae CN）。");
        return;
      }
      await onAdded(
        report.imported.map((a) => a.id),
        pick,
        `已从本机导入 ${report.imported.length} 个 Trae 账号`,
      );
    } catch (err) {
      setScanErr(errorText(err));
    } finally {
      setScanning(false);
    }
  };

  const submitPaste = async () => {
    if (!text.trim() || pasting) return;
    setPasting(true);
    setPasteErr(null);
    try {
      saveAutoPlace(pick.on);
      const acct = await trae.importText(
        text,
        backend,
        note.trim() || undefined,
        false,
      );
      await onAdded([acct.id], pick, `已添加 ${acct.label}`);
    } catch (err) {
      setPasteErr(errorText(err));
    } finally {
      setPasting(false);
    }
  };

  return (
    <Modal
      title="添加 Trae 账号"
      subtitle="支持国内版（trae.cn）与国际版（trae.ai），登录态在到期前自动续期。"
      onClose={onClose}
      footer={
        tab === "browser" ? (
          <>
            <button type="button" className="ti-key" onClick={onClose}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={starting}
              onClick={() => void beginBrowserLogin()}
            >
              {starting ? <Spinner /> : null}
              {login ? "重新打开浏览器" : "打开浏览器登录"}
            </button>
          </>
        ) : tab === "local" ? (
          <>
            <button type="button" className="ti-key" onClick={onClose} disabled={scanning}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={scanning}
              onClick={() => void runLocalScan()}
            >
              {scanning ? <Spinner /> : null}
              {scanning ? "正在扫描…" : "扫描并导入"}
            </button>
          </>
        ) : (
          <>
            <button type="button" className="ti-key" onClick={onClose} disabled={pasting}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={pasting || !text.trim()}
              onClick={() => void submitPaste()}
            >
              {pasting ? <Spinner /> : null}
              {pasting ? "正在添加…" : "添加账号"}
            </button>
          </>
        )
      }
    >
      <div className="stack" style={{ gap: 14 }}>
        <Segmented<AddTab>
          value={tab}
          label="添加方式"
          items={[
            { value: "browser", label: "浏览器登录" },
            { value: "local", label: "扫描本机 Trae" },
            { value: "paste", label: "粘贴回调链接 / JSON" },
          ]}
          onChange={setTab}
        />

        {tab !== "local" ? (
          <div className="row-between" style={{ alignItems: "center" }}>
            <span className="small muted">服务区域</span>
            <Segmented<TraeBackend>
              size="sm"
              value={backend}
              label="服务区域"
              items={[
                { value: "domestic", label: "国内版（trae.cn）" },
                { value: "global", label: "国际版（trae.ai）" },
              ]}
              onChange={(next) => {
                setBackend(next);
                setLogin(null);
                setLoginErr(null);
              }}
            />
          </div>
        ) : null}

        {tab === "browser" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              点右下角「打开浏览器登录」在网页完成授权，授权通过后这里会自动收下账号。
            </p>
            <label className="row small" style={{ gap: 8, cursor: "pointer", userSelect: "none" }}>
              <input
                type="checkbox"
                checked={enterprise}
                onChange={(e) => {
                  setEnterprise(e.target.checked);
                  setLogin(null);
                }}
              />
              <span>使用企业席位入口登录</span>
            </label>
            {login ? (
              <div className="dr-panel stack" style={{ gap: 8 }}>
                <div className="row" style={{ gap: 8 }}>
                  <Spinner />
                  <span className="small">正在等待浏览器完成授权…</span>
                </div>
                <div className="row-between" style={{ gap: 8 }}>
                  <code className="mono tiny truncate" style={{ flex: 1 }}>
                    {login.authUrl}
                  </code>
                  <button
                    type="button"
                    className="btn btn-xs btn-quiet"
                    onClick={() => {
                      void navigator.clipboard.writeText(login.authUrl);
                      setCopiedUrl(true);
                      setTimeout(() => setCopiedUrl(false), 1500);
                    }}
                  >
                    <Icon name={copiedUrl ? "check" : "copy"} size={12} />
                    {copiedUrl ? "已复制" : "复制链接"}
                  </button>
                </div>
              </div>
            ) : null}
            <input
              className="input"
              placeholder="备注（可选，例如：国内主力号）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {loginErr ? <Banner tone="bad" title={loginErr} /> : null}
          </div>
        ) : tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动查找这台电脑上已登录的 Trae 国内版与国际版客户端配置文件（storage.json），不会改动原客户端状态。
            </p>
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="input mono"
              rows={5}
              placeholder="粘贴浏览器授权后的回调地址（http://127.0.0.1:.../authorize?...）、导出的 JSON 或单条访问令牌"
              value={text}
              onChange={(e) => {
                setText(e.target.value);
                setPasteErr(null);
              }}
            />
            <input
              className="input"
              placeholder="备注（可选）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {pasteErr ? <Banner tone="bad" title={pasteErr} /> : null}
          </div>
        )}

        <ChannelPickRow
          status={status}
          platform="trae"
          platformLabel="Trae"
          value={pick}
          onChange={setPick}
          disabled={starting || scanning || pasting}
        />
      </div>
    </Modal>
  );
}
