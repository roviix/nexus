/**
 * 账号 · Amazon Quick（AWS Quick）。
 *
 * 支持浏览器一键登录（无需安装外部命令行辅助程序）、扫描本机已有会话或粘贴会话 JSON，
 * 自动轮换刷新登录凭证，实时查看 5 小时窗口与月度代理时长余量。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, quick } from "../../ipc/api";
import type {
  GatewayStatus,
  QuickAccount,
  QuickLoginSession,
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

let cachedQuick: QuickAccount[] | null = null;

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, "");
}

function bucketOf(a: QuickAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" ? "ok" : "attention";
}

function quotaRowsOf(a: QuickAccount): GatewayQuotaRow[] {
  const wins = a.usage?.windows ?? [];
  return wins.map((w, idx) => {
    const pct = Math.max(0, Math.min(100, Math.round(w.usedPercent || 0)));
    const hint =
      w.limit > 0
        ? `已用 ${fmtNum(w.used)} / 共 ${fmtNum(w.limit)}${w.unit ? ` ${w.unit}` : ""}`
        : `已用 ${pct}%`;
    return {
      key: `${idx}-${w.label}`,
      label: w.label,
      hint,
      percent: pct,
    };
  });
}

export function QuickAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<QuickAccount[] | null>(() => cachedQuick);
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
      const [list] = await Promise.all([quick.list(), reloadStatus()]);
      cachedQuick = list;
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
  const lane = useMemo(() => laneOf(status, "quick"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.email, a.displayName, a.awsAccountId, a.plan, a.note].some((s) =>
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

  const refreshOne = async (a: QuickAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await quick.refreshQuota(a.id);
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
          await quick.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 Amazon Quick 账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await quick.importLocal(true);
      if (report.imported.length === 0) {
        toast.info("这台电脑上还没有找到已保存的 Amazon Quick 会话文件");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.imported.length} 个 Amazon Quick 账号并放入默认通道`);
    } catch (err) {
      toast.error("扫描本机账号失败", { detail: err });
    }
  };

  const handleToggle = async (a: QuickAccount) => {
    try {
      await quick.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: QuickAccount) => {
    try {
      await quick.remove(a.id);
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
      label: "扫描本机会话",
      hint: "读取这台电脑上已保存的 Amazon Quick 登录会话",
      icon: "folder",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void quick
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 Amazon Quick 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索邮箱、名称、AWS 账号、备注" }}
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
            title="还没有 Amazon Quick 账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  添加 Amazon Quick 账号
                </button>
                <button type="button" className="btn" onClick={() => void quickScanLocal()}>
                  扫描本机会话
                </button>
              </div>
            }
          >
            支持浏览器直接登录 Amazon Quick（无需安装外部命令行工具），放进通道后可通过 fast / balanced / smart / advanced 四档模式供任意客户端调用，多号用满自动接力。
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
            const needsLogin = a.status !== "active";
            const tone = !a.enabled
              ? "none"
              : needsLogin
                ? "warn"
                : pct != null
                  ? usageTone(pct)
                  : "ok";

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="aws" size={14} />}
                title={a.label}
                plan={a.usage?.plan || a.plan || "Amazon Quick"}
                badges={<span className="pill tiny">4 档模式</span>}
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
                    : "已就绪，点右下角刷新查看 5 小时窗口与月度额度"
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
                  channelsOfAccount(status, "quick", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="quick"
                      platformLabel="Amazon Quick"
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
          platform="quick"
          platformLabel="Amazon Quick"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="aws" size={16} />}
          plan={opened.usage?.plan || opened.plan || "Amazon Quick"}
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新查看 5 小时窗口与月度额度。"
          fields={[{ label: "可用模式", value: "4 档模式" }]}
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
        <QuickAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "quick",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 Amazon Quick 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function QuickAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("browser");
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "quick", loadAutoPlace()),
  );
  const [note, setNote] = useState("");

  // ── 浏览器授权态 ──
  const [login, setLogin] = useState<QuickLoginSession | null>(null);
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
      const next = await quick.loginStart();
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
      void quick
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
      const report = await quick.importLocal(false);
      if (report.imported.length === 0) {
        setScanErr("这台电脑上还没有找到已保存的 Amazon Quick 会话文件（oauth-sessions.json）。");
        return;
      }
      await onAdded(
        report.imported.map((a) => a.id),
        pick,
        `已从本机导入 ${report.imported.length} 个 Amazon Quick 账号`,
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
      const acct = await quick.importText(
        text,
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
      title="添加 Amazon Quick 账号"
      subtitle="在浏览器完成 Amazon Quick 登录即可自动接管续期，无需安装任何外部依赖。"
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
            { value: "local", label: "扫描本机会话" },
            { value: "paste", label: "粘贴会话 JSON" },
          ]}
          onChange={setTab}
        />

        {tab === "browser" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              点右下角「打开浏览器登录」，在网页完成登录（两步跳转均自动衔接），授权通过后这里会自动收下账号。
            </p>
            {login ? (
              <div className="dr-panel stack" style={{ gap: 8 }}>
                <div className="row" style={{ gap: 8 }}>
                  <Spinner />
                  <span className="small">正在等待浏览器完成登录…</span>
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
              placeholder="备注（可选，例如：个人试用号）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {loginErr ? <Banner tone="bad" title={loginErr} /> : null}
          </div>
        ) : tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动查找这台电脑上已保存的 Amazon Quick 登录会话（oauth-sessions.json），一次可导入多个账号。
            </p>
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="input mono"
              rows={5}
              placeholder="粘贴 oauth-sessions.json 内容，或单条包含 jwt / refreshToken / tenantUrl 的会话 JSON"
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
          platform="quick"
          platformLabel="Amazon Quick"
          value={pick}
          onChange={setPick}
          disabled={starting || scanning || pasting}
        />
      </div>
    </Modal>
  );
}
