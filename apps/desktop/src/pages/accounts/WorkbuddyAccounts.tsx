/**
 * 账号 · 腾讯 WorkBuddy / CodeBuddy。
 *
 * 同时支持国内版（copilot.tencent.com）与国际版（workbuddy.ai）：浏览器一键授权、扫描本机已登录客户端、
 * 或粘贴会话 JSON / 令牌，自动续期并查询套餐余量。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, workbuddy } from "../../ipc/api";
import type {
  GatewayStatus,
  WorkbuddyAccount,
  WorkbuddyBackend,
  WorkbuddyLoginSession,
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

let cachedWorkbuddy: WorkbuddyAccount[] | null = null;

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, "");
}

function bucketOf(a: WorkbuddyAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" ? "ok" : "attention";
}

function quotaRowsOf(a: WorkbuddyAccount): GatewayQuotaRow[] {
  const u = a.usage;
  if (!u || !u.total || u.total <= 0) return [];
  const used = Math.max(0, u.total - u.remaining);
  const pct = Math.max(0, Math.min(100, (used / u.total) * 100));
  return [
    {
      key: "pkg",
      label: "套餐额度",
      hint: `剩余 ${fmtNum(u.remaining)} / 共 ${fmtNum(u.total)}`,
      percent: Math.round(pct),
    },
  ];
}

export function WorkbuddyAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<WorkbuddyAccount[] | null>(() => cachedWorkbuddy);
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
      const [list] = await Promise.all([workbuddy.list(), reloadStatus()]);
      cachedWorkbuddy = list;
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
  const lane = useMemo(() => laneOf(status, "workbuddy"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.nickname, a.email, a.uid, a.accountRef, a.note].some((s) =>
        s?.toLowerCase().includes(q),
      ),
    );
  }, [all, query]);

  const statusItems = useMemo<StatusPillItem<ViewFilter>[]>(() => {
    const counts = { ok: 0, attention: 0, paused: 0 };
    for (const a of searched) counts[bucketOf(a)] += 1;
    const items: StatusPillItem<ViewFilter>[] = [{ value: "all", label: "全部", count: searched.length }];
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

  const refreshOne = async (a: WorkbuddyAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await workbuddy.refreshQuota(a.id);
      await reload();
    } catch (err) {
      toast.error(`没能刷新 ${a.label} 的套餐余量`, { detail: err });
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
          await workbuddy.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 WorkBuddy 账号的套餐余量`);
    } finally {
      setBulk(false);
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await workbuddy.importLocal(true);
      if (report.imported === 0) {
        const encReason = report.skipped.find((s) => s.includes("加密"));
        if (encReason) {
          toast.info("本机新版 WorkBuddy 客户端已加密登录文件，请点「添加账号 → 浏览器登录」或粘贴个人密钥");
        } else {
          toast.info("这台电脑上还没有找到已登录的 WorkBuddy 或 CodeBuddy 会话");
        }
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.imported} 个 WorkBuddy 账号并放入默认通道`);
    } catch (err) {
      toast.error("扫描本机账号失败", { detail: err });
    }
  };

  const handleToggle = async (a: WorkbuddyAccount) => {
    try {
      await workbuddy.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: WorkbuddyAccount) => {
    try {
      await workbuddy.remove(a.id);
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
      hint: "读取这台电脑上 WorkBuddy / CodeBuddy 已登录的会话",
      icon: "folder",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void workbuddy
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 WorkBuddy 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索昵称、邮箱、UID、备注" }}
          refresh={
            loaded
              ? {
                  busy: bulk,
                  onClick: () => void refreshShown(),
                  label: narrowed ? `刷新当前 ${shown.length} 个账号的套餐余量` : "刷新套餐余量",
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
            title="还没有 WorkBuddy 账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  添加 WorkBuddy 账号
                </button>
                <button type="button" className="btn" onClick={() => void quickScanLocal()}>
                  扫描本机已登录账号
                </button>
              </div>
            }
          >
            支持国内版（CodeBuddy / 腾讯云）与国际版（WorkBuddy AI），浏览器一键登录或直接读取本机已登录会话，放进通道后即可供所有客户端调用。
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
            const modelCount = a.models.length || 14;
            const kvSummary =
              rows.length === 0 && !needsLogin && a.usage ? (
                <div className="row-between small" style={{ width: "100%" }}>
                  <span className="muted">套餐余量</span>
                  <strong className="mono">{fmtNum(a.usage.remaining)}</strong>
                </div>
              ) : null;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="tencent" size={14} />}
                title={a.label}
                plan={a.backend === "global" ? "国际版" : "国内版"}
                badges={<span className="pill tiny">{modelCount} 模型</span>}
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
                    : "已就绪，点右下角刷新查看套餐余量"
                }
                needsLogin={needsLogin}
                problem={a.lastError}
                reloginLabel="重新登录"
                onRelogin={() => setAdding(true)}
                refreshing={refreshing.has(a.id)}
                refreshLabel="刷新套餐余量"
                onRefresh={() => void refreshOne(a)}
                stamp={a.lastCheckedAt ? timeAgo(a.lastCheckedAt) : null}
                chips={
                  channelsOfAccount(status, "workbuddy", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="workbuddy"
                      platformLabel="WorkBuddy"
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
          platform="workbuddy"
          platformLabel="WorkBuddy"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="tencent" size={16} />}
          plan={opened.backend === "global" ? "国际版" : "国内版"}
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新查看套餐余量。"
          fields={[
            { label: "区域", value: opened.backend === "global" ? "国际版" : "国内版" },
            { label: "可用模型", value: `${opened.models.length || 14} 个` },
            ...(opened.usage?.remaining != null ? [{ label: "套餐余量", value: fmtNum(opened.usage.remaining), mono: true }] : []),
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
        <WorkbuddyAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "workbuddy",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 WorkBuddy 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function WorkbuddyAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("browser");
  const [backend, setBackend] = useState<WorkbuddyBackend>("domestic");
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "workbuddy", loadAutoPlace()),
  );
  const [note, setNote] = useState("");

  // ── 浏览器授权态 ──
  const [login, setLogin] = useState<WorkbuddyLoginSession | null>(null);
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
      const session = await workbuddy.loginStart(backend);
      setLogin(session);
      await openUrl(session.authUrl).catch(() => {});
    } catch (err) {
      setLoginErr(errorText(err));
    } finally {
      setStarting(false);
    }
  };

  useEffect(() => {
    if (tab !== "browser" || !login || login.status !== "waiting") return;
    let cancelled = false;
    const timer = window.setInterval(() => {
      void workbuddy
        .loginPoll(login.id, note.trim() || undefined, false)
        .then((next) => {
          if (cancelled) return;
          setLogin(next);
          if (next.status === "confirmed" && next.account) {
            saveAutoPlace(pick.on);
            void onAdded([next.account.id], pick, `已添加 ${next.account.label}`);
          } else if (next.status === "error" && next.message) {
            setLoginErr(next.message);
          }
        })
        .catch((err) => {
          if (!cancelled) setLoginErr(errorText(err));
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
      const report = await workbuddy.importLocal(false);
      if (report.accounts.length === 0) {
        const encReason = report.skipped.find((s) => s.includes("加密"));
        setScanErr(
          encReason
            ? "检测到新版 WorkBuddy 桌面客户端已加密本机登录文件，无法直接读取。请切到「浏览器登录」或粘贴个人密钥（ck_ / pt_ 开头）。"
            : "这台电脑上还没有找到已登录的 WorkBuddy 或 CodeBuddy 会话文件。",
        );
        return;
      }
      await onAdded(
        report.accounts.map((a) => a.id),
        pick,
        `已从本机导入 ${report.accounts.length} 个 WorkBuddy 账号`,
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
      const acct = await workbuddy.importJson(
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
      title="添加 WorkBuddy 账号"
      subtitle="支持国内版（CodeBuddy）与国际版（WorkBuddy AI），登录态在到期前自动续期。"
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
              {login?.status === "waiting" ? "重新打开浏览器" : "打开浏览器登录"}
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
            { value: "local", label: "扫描本机账号" },
            { value: "paste", label: "个人密钥 / JSON" },
          ]}
          onChange={setTab}
        />

        {tab !== "local" ? (
          <div className="row-between" style={{ alignItems: "center" }}>
            <span className="small muted">服务区域</span>
            <Segmented<WorkbuddyBackend>
              size="sm"
              value={backend}
              label="服务区域"
              items={[
                { value: "domestic", label: "国内版（腾讯云）" },
                { value: "global", label: "国际版（WorkBuddy AI）" },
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
            {login?.status === "waiting" ? (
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
            ) : login?.status === "expired" ? (
              <Banner tone="warn" title="本次登录等待已超时，请重新点「打开浏览器登录」。" />
            ) : null}
            <input
              className="input"
              placeholder="备注（可选，例如：个人专业版）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {loginErr ? <Banner tone="bad" title={loginErr} /> : null}
          </div>
        ) : tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动查找这台电脑上已登录的 WorkBuddy 与 CodeBuddy 会话文件（国内版与国际版都会识别），不会改动原客户端配置。
            </p>
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="input mono"
              rows={5}
              placeholder="粘贴 WorkBuddy 个人密钥（ck_ 或 pt_ 开头）、单条访问令牌，或会话 JSON 文件内容"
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
          platform="workbuddy"
          platformLabel="WorkBuddy"
          value={pick}
          onChange={setPick}
          disabled={starting || scanning || pasting}
        />
      </div>
    </Modal>
  );
}
