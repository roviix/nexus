/**
 * 账号 · MiniMax Code（国内站 / 国际站）。
 *
 * 支持网页验证码登录（国内站 minimaxi.com / 国际站 minimax.io）与粘贴凭证，
 * 自动单飞轮换登录状态，实时查看 5 小时 / 7 天套餐窗口与积分余量。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, minimax } from "../../ipc/api";
import type {
  GatewayStatus,
  MinimaxAccount,
  MinimaxDeviceSession,
  MinimaxRegion,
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
type AddTab = "browser" | "paste";

const CARD_HEIGHT = 210;

let cachedMinimax: MinimaxAccount[] | null = null;

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, "");
}

function bucketOf(a: MinimaxAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" && (a.hasAccess || a.hasRefresh) ? "ok" : "attention";
}

function quotaRowsOf(a: MinimaxAccount): GatewayQuotaRow[] {
  const wins = a.usage?.windows ?? [];
  return wins
    .filter((w) => !w.unlimited)
    .map((w, idx) => {
      const pct = Math.max(0, Math.min(100, Math.round(w.usedPercent || 0)));
      return {
        key: `${idx}-${w.id}`,
        label: w.label,
        hint: `已用 ${pct}%`,
        percent: pct,
      };
    });
}

export function MinimaxAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<MinimaxAccount[] | null>(() => cachedMinimax);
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
      const [list] = await Promise.all([minimax.list(), reloadStatus()]);
      cachedMinimax = list;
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
  const lane = useMemo(() => laneOf(status, "minimax-code"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.email, a.userId, a.planType, a.note].some((s) =>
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

  const refreshOne = async (a: MinimaxAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await minimax.refreshQuota(a.id);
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
          await minimax.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 MiniMax 账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const handleToggle = async (a: MinimaxAccount) => {
    try {
      await minimax.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: MinimaxAccount) => {
    try {
      await minimax.remove(a.id);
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
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void minimax
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 MiniMax Code 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索邮箱、名称、用户 ID、备注" }}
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
            title="还没有 MiniMax Code 账号"
            action={
              <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                <Icon name="plus" size={14} />
                添加 MiniMax Code 账号
              </button>
            }
          >
            支持国内站与国际站网页一键登录，自动续期登录状态，实时查看 5 小时 / 7 天套餐窗口与积分余量，放入通道即可供任意客户端调用 MiniMax-M3 系列模型。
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
            const needsLogin = a.status !== "active" || (!a.hasAccess && !a.hasRefresh);
            const tone = !a.enabled
              ? "none"
              : needsLogin
                ? "warn"
                : pct != null
                  ? usageTone(pct)
                  : "ok";
            const credits = a.usage?.creditBalance;
            const checkin = a.usage?.checkinBalance;
            const kvSummary =
              !needsLogin && (credits != null || checkin != null) ? (
                <div className="row-between small" style={{ width: "100%" }}>
                  <span className="muted">可用积分</span>
                  <strong className="mono">
                    {credits != null ? fmtNum(credits) : "0"}
                    {checkin != null && checkin > 0 ? `（含签到 ${fmtNum(checkin)}）` : ""}
                  </strong>
                </div>
              ) : null;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="minimax" size={14} />}
                title={a.label}
                plan={a.usage?.planTitle || a.planType || "MiniMax Code"}
                badges={
                  <span className="pill tiny">{a.region === "global" ? "国际站" : "国内站"}</span>
                }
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
                    : "已就绪，点右下角刷新查看套餐窗口与积分余量"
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
                  channelsOfAccount(status, "minimax-code", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="minimax-code"
                      platformLabel="MiniMax Code"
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
          platform="minimax-code"
          platformLabel="MiniMax Code"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="minimax" size={16} />}
          plan={opened.usage?.planTitle || opened.planType || "MiniMax Code"}
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新查看套餐窗口与积分余量。"
          fields={[
            { label: "区域", value: opened.region === "global" ? "国际站" : "国内站" },
            ...(opened.usage?.creditBalance != null
              ? [{ label: "可用积分", value: fmtNum(opened.usage.creditBalance), mono: true }]
              : []),
            ...(opened.usage?.checkinBalance != null && opened.usage.checkinBalance > 0
              ? [{ label: "签到积分", value: fmtNum(opened.usage.checkinBalance), mono: true }]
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
        <MinimaxAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "minimax-code",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 MiniMax 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function MinimaxAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("browser");
  const [region, setRegion] = useState<MinimaxRegion>("cn");
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "minimax-code", loadAutoPlace()),
  );
  const [note, setNote] = useState("");

  const [session, setSession] = useState<MinimaxDeviceSession | null>(null);
  const [starting, setStarting] = useState(false);
  const [loginErr, setLoginErr] = useState<string | null>(null);
  const [copiedCode, setCopiedCode] = useState(false);

  const [text, setText] = useState("");
  const [pasting, setPasting] = useState(false);
  const [pasteErr, setPasteErr] = useState<string | null>(null);

  const beginBrowserLogin = async () => {
    setStarting(true);
    setLoginErr(null);
    try {
      const next = await minimax.deviceStart(region);
      setSession(next);
      if (next.userCode) {
        void navigator.clipboard.writeText(next.userCode).catch(() => {});
        setCopiedCode(true);
        setTimeout(() => setCopiedCode(false), 1800);
      }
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
    const waitMs = Math.max(2000, session.intervalMs || 2500);
    const timer = window.setInterval(() => {
      void minimax
        .devicePoll(session.sessionId, {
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

  const submitPaste = async () => {
    if (!text.trim() || pasting) return;
    setPasting(true);
    setPasteErr(null);
    try {
      saveAutoPlace(pick.on);
      const acct = await minimax.importText(text, {
        region,
        note: note.trim() || undefined,
        autoChannel: false,
      });
      await onAdded([acct.id], pick, `已添加 ${acct.label}`);
    } catch (err) {
      setPasteErr(errorText(err));
    } finally {
      setPasting(false);
    }
  };

  return (
    <Modal
      title="添加 MiniMax Code 账号"
      subtitle="选择国内站或国际站，在网页确认登录即可自动收下账号并续期。"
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
        <div className="row-between" style={{ gap: 10 }}>
          <Segmented<AddTab>
            value={tab}
            label="添加方式"
            items={[
              { value: "browser", label: "网页登录" },
              { value: "paste", label: "粘贴凭证" },
            ]}
            onChange={setTab}
          />
          <Segmented<MinimaxRegion>
            value={region}
            label="站点"
            items={[
              { value: "cn", label: "国内站" },
              { value: "global", label: "国际站" },
            ]}
            onChange={(r) => {
              setRegion(r);
              setSession(null);
              setLoginErr(null);
            }}
          />
        </div>

        {tab === "browser" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              点右下角「打开网页登录」，验证码会自动带入并复制到剪贴板；在网页点确认后，这里会自动收下账号。
            </p>
            {session ? (
              <div className="dr-panel stack" style={{ gap: 8 }}>
                <div className="row-between" style={{ gap: 8 }}>
                  <div className="row" style={{ gap: 8 }}>
                    <Spinner />
                    <span className="small">正在等待网页确认登录…</span>
                  </div>
                  <button
                    type="button"
                    className="btn btn-xs btn-quiet"
                    onClick={() => {
                      void navigator.clipboard.writeText(session.userCode);
                      setCopiedCode(true);
                      setTimeout(() => setCopiedCode(false), 1500);
                    }}
                  >
                    <Icon name={copiedCode ? "check" : "copy"} size={12} />
                    <span className="mono">{session.userCode}</span>
                  </button>
                </div>
                <code className="mono tiny truncate">{session.authorizeUrl}</code>
              </div>
            ) : null}
            <input
              className="input"
              placeholder="备注（可选，例如：个人编码套餐）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {loginErr ? <Banner tone="bad" title={loginErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="input mono"
              rows={5}
              placeholder="粘贴包含 access_token / refresh_token 的 JSON，或直接粘贴访问令牌"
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
          platform="minimax-code"
          platformLabel="MiniMax Code"
          value={pick}
          onChange={setPick}
          disabled={starting || pasting}
        />
      </div>
    </Modal>
  );
}
