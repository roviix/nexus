/**
 * 账号 · 阶跃星辰 StepCode（国内 / 国际套餐与按量）。
 *
 * 支持网页一键登录、读取本机 StepCode 客户端或粘贴密钥，实时查看 5 小时 / 7 天套餐窗口、
 * 活动赠送余量与按量余额。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, stepcode } from "../../ipc/api";
import type {
  GatewayStatus,
  StepcodeAccount,
  StepcodeBackend,
  StepcodeLoginSession,
  StepcodeProbe,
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

let cachedStepcode: StepcodeAccount[] | null = null;

const BACKEND_LABEL: Record<StepcodeBackend, string> = {
  step_plan: "国内套餐",
  step_plan_oversea: "国际套餐",
  platform_cn: "国内按量",
  platform_oversea: "国际按量",
};

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(2).replace(/\.?0+$/, "");
}

function bucketOf(a: StepcodeAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" && a.hasApiKey ? "ok" : "attention";
}

function quotaRowsOf(a: StepcodeAccount): GatewayQuotaRow[] {
  const rows: GatewayQuotaRow[] = [];
  for (const [idx, w] of (a.usage?.windows ?? []).entries()) {
    const pct = Math.max(0, Math.min(100, Math.round(w.usedPercent || 0)));
    rows.push({
      key: `${idx}-${w.id}`,
      label: w.label,
      hint: `已用 ${pct}%`,
      percent: pct,
    });
  }
  const grantRem = a.usage?.grantRemaining;
  const grantTot = a.usage?.grantTotal;
  if (grantTot != null && grantTot > 0 && grantRem != null) {
    const used = Math.max(0, grantTot - grantRem);
    const pct = Math.max(0, Math.min(100, Math.round((used / grantTot) * 100)));
    rows.push({
      key: "grant",
      label: "活动赠送",
      hint: `剩余 ¥${fmtNum(grantRem)} / 共 ¥${fmtNum(grantTot)}`,
      percent: pct,
    });
  }
  return rows;
}

export function StepcodeAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<StepcodeAccount[] | null>(() => cachedStepcode);
  const [status, setStatus] = useState<GatewayStatus | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [view, setView] = useState<ViewFilter>("all");
  const [query, setQuery] = useState("");
  const [refreshing, setRefreshing] = useState<Set<string>>(new Set());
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
      const [list] = await Promise.all([stepcode.list(), reloadStatus()]);
      cachedStepcode = list;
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
  const lane = useMemo(() => laneOf(status, "stepcode"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.uid, a.plan, BACKEND_LABEL[a.backend], a.note].some((s) =>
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

  const refreshOne = async (a: StepcodeAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await stepcode.refreshQuota(a.id);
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
          await stepcode.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 StepCode 账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await stepcode.importLocal({ autoChannel: true });
      if (report.accounts.length === 0) {
        toast.info("这台电脑上还没有找到已保存的 StepCode 客户端登录配置");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.accounts.length} 个 StepCode 账号并放入默认通道`);
    } catch (err) {
      toast.error("读取本机 StepCode 客户端失败", { detail: err });
    }
  };

  const handleToggle = async (a: StepcodeAccount) => {
    try {
      await stepcode.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: StepcodeAccount) => {
    try {
      await stepcode.remove(a.id);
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
      label: "读取本机客户端",
      hint: "读取这台电脑上 StepCode 已保存的登录密钥与会话",
      icon: "download",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void stepcode
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置阶跃 StepCode 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索名称、用户 ID、套餐、备注" }}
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
            title="还没有阶跃 StepCode 账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  添加 StepCode 账号
                </button>
                <button type="button" className="btn" onClick={() => void quickScanLocal()}>
                  <Icon name="download" size={14} />
                  读取本机客户端
                </button>
              </div>
            }
          >
            支持网页一键登录、读取本机客户端或直接粘贴套餐密钥，查看 5 小时 / 7 天窗口与活动赠送余量，放入通道即可供任意客户端调用 Step-5 与 Step-3.7-Flash 等模型。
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
            const pct = rows.length > 0 ? Math.max(...rows.map((r) => r.percent ?? 0)) : null;
            const isCurrent = lane.current?.toLowerCase() === a.label.toLowerCase();
            const needsLogin = a.status !== "active" || !a.hasApiKey;
            const tone = !a.enabled
              ? "none"
              : needsLogin
                ? "warn"
                : pct != null
                  ? usageTone(pct)
                  : "ok";
            const payg = a.usage?.paygBalance;
            const kvSummary =
              !needsLogin && payg != null ? (
                <div className="row-between small" style={{ width: "100%" }}>
                  <span className="muted">账户余额</span>
                  <strong className="mono">¥{fmtNum(payg)}</strong>
                </div>
              ) : null;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="stepfun" size={14} />}
                title={a.label}
                plan={a.usage?.planName || a.plan || BACKEND_LABEL[a.backend]}
                badges={<span className="pill tiny">{BACKEND_LABEL[a.backend]}</span>}
                tone={tone}
                current={isCurrent}
                currentLabel="网关在用"
                highlighted={a.id === openId}
                dimmed={!a.enabled || needsLogin}
                onOpen={() => setOpenId(a.id)}
                rows={rows}
                kv={kvSummary}
                blank={
                  needsLogin || rows.length > 0 || kvSummary
                    ? undefined
                    : "已就绪，点右下角刷新查看套餐窗口与赠送额度"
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
                  channelsOfAccount(status, "stepcode", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="stepcode"
                      platformLabel="阶跃 StepCode"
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
          platform="stepcode"
          platformLabel="阶跃 StepCode"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="stepfun" size={16} />}
          plan={opened.usage?.planName || opened.plan || BACKEND_LABEL[opened.backend]}
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新查看套餐窗口与赠送额度。"
          fields={[
            { label: "线路", value: BACKEND_LABEL[opened.backend] },
            ...(opened.usage?.paygBalance != null
              ? [{ label: "账户余额", value: `¥${fmtNum(opened.usage.paygBalance)}`, mono: true }]
              : []),
          ]}
          refreshing={refreshing.has(opened.id)}
          onClose={() => setOpenId(null)}
          onRefresh={() => refreshOne(opened)}
          onRelogin={() => {
            setOpenId(null);
            setAdding(true);
          }}
          onToggle={async () => handleToggle(opened)}
          onRemove={() => handleRemove(opened)}
          onStatusChanged={async () => {
            await reloadStatus();
            gatewayChanged();
          }}
        />
      ) : null}

      {adding ? (
        <StepcodeAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "stepcode",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 StepCode 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function StepcodeAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("browser");
  const [backend, setBackend] = useState<StepcodeBackend>("step_plan");
  const [probe, setProbe] = useState<StepcodeProbe | null>(null);
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "stepcode", loadAutoPlace()),
  );
  const [note, setNote] = useState("");

  const [session, setSession] = useState<StepcodeLoginSession | null>(null);
  const [starting, setStarting] = useState(false);
  const [loginErr, setLoginErr] = useState<string | null>(null);
  const [copiedUrl, setCopiedUrl] = useState(false);

  const [scanning, setScanning] = useState(false);
  const [scanErr, setScanErr] = useState<string | null>(null);

  const [text, setText] = useState("");
  const [pasting, setPasting] = useState(false);
  const [pasteErr, setPasteErr] = useState<string | null>(null);

  useEffect(() => {
    void stepcode
      .probeLocal()
      .then(setProbe)
      .catch(() => {});
  }, []);

  const beginBrowserLogin = async () => {
    setStarting(true);
    setLoginErr(null);
    try {
      const next = await stepcode.loginStart(backend);
      setSession(next);
      await openUrl(next.authorizeUrl).catch(() => {});
    } catch (err) {
      setLoginErr(errorText(err));
    } finally {
      setStarting(false);
    }
  };

  useEffect(() => {
    if (tab !== "browser" || !session) return;
    let cancelled = false;
    const waitMs = Math.max(2000, session.intervalMs || 2000);
    const timer = window.setInterval(() => {
      void stepcode
        .loginPoll(session.sessionId, {
          note: note.trim() || undefined,
          autoChannel: false,
        })
        .then((res) => {
          if (cancelled) return;
          if (res.state === "authorized") {
            saveAutoPlace(pick.on);
            void onAdded([res.account.id], pick, `已添加 ${res.account.label}`);
          } else if (res.state === "failed") {
            setLoginErr(res.message);
            setSession(null);
          }
        })
        .catch((err) => {
          if (!cancelled) {
            setLoginErr(errorText(err));
            setSession(null);
          }
        });
    }, waitMs);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [tab, session, note, pick, onAdded]);

  const runLocalScan = async () => {
    setScanning(true);
    setScanErr(null);
    try {
      saveAutoPlace(pick.on);
      const report = await stepcode.importLocal({
        note: note.trim() || undefined,
        autoChannel: false,
      });
      if (report.accounts.length === 0) {
        setScanErr("这台电脑上还没有找到已保存的 StepCode 登录配置。");
        return;
      }
      await onAdded(
        report.accounts.map((a) => a.id),
        pick,
        `已从本机导入 ${report.accounts.length} 个 StepCode 账号`,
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
      const report = await stepcode.importText(text, {
        backend,
        note: note.trim() || undefined,
        autoChannel: false,
      });
      await onAdded(
        report.accounts.map((a) => a.id),
        pick,
        report.accounts.length === 1
          ? `已添加 ${report.accounts[0]!.label}`
          : `已添加 ${report.accounts.length} 个 StepCode 账号`,
      );
    } catch (err) {
      setPasteErr(errorText(err));
    } finally {
      setPasting(false);
    }
  };

  return (
    <Modal
      title="添加阶跃 StepCode 账号"
      subtitle="网页一键登录即可自动获取套餐密钥并查看活动赠送额度。"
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
              {session ? "重新打开网页" : "打开网页登录"}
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
              {scanning ? "正在读取…" : "读取并导入"}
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
            { value: "browser", label: "网页登录" },
            { value: "local", label: "读取本机客户端" },
            { value: "paste", label: "粘贴密钥或配置" },
          ]}
          onChange={setTab}
        />

        {tab !== "local" ? (
          <Segmented<StepcodeBackend>
            value={backend}
            label="站点与计费类型"
            items={
              tab === "browser"
                ? [
                    { value: "step_plan", label: "国内套餐" },
                    { value: "step_plan_oversea", label: "国际套餐" },
                  ]
                : [
                    { value: "step_plan", label: "国内套餐" },
                    { value: "step_plan_oversea", label: "国际套餐" },
                    { value: "platform_cn", label: "国内按量" },
                    { value: "platform_oversea", label: "国际按量" },
                  ]
            }
            onChange={(b) => {
              setBackend(b);
              setSession(null);
              setLoginErr(null);
            }}
          />
        ) : null}

        {tab === "browser" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              点右下角「打开网页登录」，在阶跃星辰网页完成授权后，这里会自动收下账号。
            </p>
            {session ? (
              <div className="dr-panel stack" style={{ gap: 8 }}>
                <div className="row" style={{ gap: 8 }}>
                  <Spinner />
                  <span className="small">正在等待网页完成登录…</span>
                </div>
                <div className="row-between" style={{ gap: 8 }}>
                  <code className="mono tiny truncate" style={{ flex: 1 }}>
                    {session.authorizeUrl}
                  </code>
                  <button
                    type="button"
                    className="btn btn-xs btn-quiet"
                    onClick={() => {
                      void navigator.clipboard.writeText(session.authorizeUrl);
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
              placeholder="备注（可选，例如：阶跃包月套餐）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {loginErr ? <Banner tone="bad" title={loginErr} /> : null}
          </div>
        ) : tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动查找这台电脑上已保存的 StepCode 登录目录，导入已有的套餐密钥与登录会话。
            </p>
            {probe?.present ? (
              <div className="dr-panel small">
                已检测到本机配置目录：<code className="mono tiny">{probe.path}</code>
              </div>
            ) : null}
            <input
              className="input"
              placeholder="备注（可选）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="input mono"
              rows={5}
              placeholder="粘贴 StepCode auth.json 内容，或直接粘贴阶跃星辰 API 密钥"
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
          platform="stepcode"
          platformLabel="阶跃 StepCode"
          value={pick}
          onChange={setPick}
          disabled={starting || scanning || pasting}
        />
      </div>
    </Modal>
  );
}
