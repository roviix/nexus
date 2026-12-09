/**
 * 账号 · GitHub Copilot。
 *
 * 支持 GitHub.com 与企业独立域名登录码授权、一键读取本机 VS Code / CLI 已登录配置、
 * 或直接粘贴令牌，自动续期短时访问凭证并查询高级请求余量。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { copilot, errorText, gateway } from "../../ipc/api";
import type {
  CopilotAccount,
  CopilotDeviceSession,
  GatewayStatus,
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
type AddTab = "device" | "local" | "paste";

const CARD_HEIGHT = 210;

let cachedCopilot: CopilotAccount[] | null = null;

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, "");
}

function bucketOf(a: CopilotAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" ? "ok" : "attention";
}

function quotaRowsOf(a: CopilotAccount): GatewayQuotaRow[] {
  const wins = a.usage?.windows ?? [];
  const rows: GatewayQuotaRow[] = [];
  for (const w of wins) {
    if (w.unlimited) continue;
    const limit = w.limit ?? 0;
    const used = w.used ?? (limit > 0 && w.remaining != null ? Math.max(0, limit - w.remaining) : 0);
    const pct =
      w.usedPercent != null
        ? Math.max(0, Math.min(100, w.usedPercent))
        : limit > 0
          ? Math.max(0, Math.min(100, (used / limit) * 100))
          : 0;
    if (limit <= 0 && w.usedPercent == null) continue;
    const rem = w.remaining != null ? w.remaining : Math.max(0, limit - used);
    rows.push({
      key: w.id,
      label: w.label,
      hint: limit > 0 ? `剩余 ${fmtNum(rem)} / 共 ${fmtNum(limit)}` : `已用 ${Math.round(pct)}%`,
      percent: Math.round(pct),
    });
  }
  return rows;
}

export function CopilotAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<CopilotAccount[] | null>(() => cachedCopilot);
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
      const [list] = await Promise.all([copilot.list(), reloadStatus()]);
      cachedCopilot = list;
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
  const lane = useMemo(() => laneOf(status, "copilot"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.login, a.email, a.githubHost, a.plan, a.note].some((s) =>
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

  const refreshOne = async (a: CopilotAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await copilot.refreshQuota(a.id);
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
          await copilot.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 GitHub Copilot 账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await copilot.importLocal(true);
      if (report.imported.length === 0) {
        toast.info("这台电脑上还没有找到已登录的 GitHub Copilot 配置文件");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.imported.length} 个 GitHub Copilot 账号并放入默认通道`);
    } catch (err) {
      toast.error("扫描本机账号失败", { detail: err });
    }
  };

  const handleToggle = async (a: CopilotAccount) => {
    try {
      await copilot.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: CopilotAccount) => {
    try {
      await copilot.remove(a.id);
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
      hint: "读取 VS Code / GitHub Copilot CLI 保存在本机的登录态",
      icon: "folder",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void copilot
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 GitHub Copilot 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索用户名、企业域名、套餐、备注" }}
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
            title="还没有 GitHub Copilot 账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  添加 GitHub Copilot 账号
                </button>
                <button type="button" className="btn" onClick={() => void quickScanLocal()}>
                  扫描本机已登录账号
                </button>
              </div>
            }
          >
            支持 GitHub 个人版与企业独立域名，登录或读取本机 VS Code 配置后放入通道，即可供 Claude Code、Codex、OpenCode 等任意客户端直接调用。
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
            const modelCount = a.models.length || 15;
            const hasUnlimited = Boolean(a.usage?.windows?.some((w) => w.unlimited));
            const kvSummary =
              rows.length === 0 && !needsLogin && hasUnlimited ? (
                <div className="row-between small" style={{ width: "100%" }}>
                  <span className="muted">对话与补全额度</span>
                  <strong className="mono">不限次数</strong>
                </div>
              ) : null;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="github" size={14} />}
                title={a.label}
                plan={a.plan || (a.githubHost !== "github.com" ? a.githubHost : "Copilot")}
                badges={
                  <span className="row" style={{ gap: 4 }}>
                    <span className="pill tiny">{modelCount} 模型</span>
                    {a.githubHost !== "github.com" ? (
                      <span className="pill tiny">{a.githubHost}</span>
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
                kv={kvSummary}
                blank={
                  needsLogin || rows.length > 0 || kvSummary
                    ? undefined
                    : "已就绪，点右下角刷新查看高级请求余量"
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
                  channelsOfAccount(status, "copilot", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="copilot"
                      platformLabel="GitHub Copilot"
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
          platform="copilot"
          platformLabel="GitHub Copilot"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="github" size={16} />}
          plan={opened.plan || (opened.githubHost !== "github.com" ? opened.githubHost : "Copilot")}
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint={
            opened.usage?.windows?.some((w) => w.unlimited)
              ? "当前套餐的对话与补全额度不限次数。"
              : "点右上角刷新查看高级请求余量。"
          }
          fields={[
            { label: "站点", value: opened.githubHost || "github.com", mono: true },
            { label: "可用模型", value: `${opened.models.length || 15} 个` },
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
        <CopilotAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "copilot",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 GitHub Copilot 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function CopilotAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("device");
  const [enterpriseHost, setEnterpriseHost] = useState("");
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "copilot", loadAutoPlace()),
  );
  const [note, setNote] = useState("");

  // ── 登录码授权态 ──
  const [session, setSession] = useState<CopilotDeviceSession | null>(null);
  const [starting, setStarting] = useState(false);
  const [deviceErr, setDeviceErr] = useState<string | null>(null);
  const [copiedCode, setCopiedCode] = useState(false);

  // ── 本机扫描态 ──
  const [scanning, setScanning] = useState(false);
  const [scanErr, setScanErr] = useState<string | null>(null);

  // ── 粘贴导入态 ──
  const [text, setText] = useState("");
  const [pasting, setPasting] = useState(false);
  const [pasteErr, setPasteErr] = useState<string | null>(null);

  const beginDeviceLogin = async () => {
    setStarting(true);
    setDeviceErr(null);
    try {
      const next = await copilot.deviceStart(enterpriseHost.trim() || undefined);
      setSession(next);
      void navigator.clipboard.writeText(next.userCode).catch(() => {});
      setCopiedCode(true);
      setTimeout(() => setCopiedCode(false), 1800);
      await openUrl(next.verificationUri).catch(() => {});
    } catch (err) {
      setDeviceErr(errorText(err));
    } finally {
      setStarting(false);
    }
  };

  useEffect(() => {
    if (tab !== "device" || !session) return;
    let cancelled = false;
    const waitMs = Math.max(4, session.intervalSecs || 5) * 1000;
    const timer = window.setInterval(() => {
      void copilot
        .devicePoll(session.sessionId, note.trim() || undefined, false)
        .then((res) => {
          if (cancelled) return;
          if (res.state === "complete") {
            saveAutoPlace(pick.on);
            void onAdded([res.account.id], pick, `已添加 ${res.account.label}`);
          }
        })
        .catch((err) => {
          if (!cancelled) {
            setDeviceErr(errorText(err));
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
      const report = await copilot.importLocal(false);
      if (report.imported.length === 0) {
        setScanErr("这台电脑上还没有找到已登录的 GitHub Copilot 配置文件（~/.config/github-copilot）。");
        return;
      }
      await onAdded(
        report.imported.map((a) => a.id),
        pick,
        `已从本机导入 ${report.imported.length} 个 GitHub Copilot 账号`,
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
      const acct = await copilot.importText(text, {
        enterpriseHost: enterpriseHost.trim() || undefined,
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
      title="添加 GitHub Copilot 账号"
      subtitle="通过 GitHub 登录码授权或读取本机 VS Code 配置，后续调用时会自动续期访问凭证。"
      onClose={onClose}
      footer={
        tab === "device" ? (
          <>
            <button type="button" className="ti-key" onClick={onClose}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={starting}
              onClick={() => void beginDeviceLogin()}
            >
              {starting ? <Spinner /> : null}
              {session ? "重新获取登录码" : "获取登录码并打开网页"}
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
            { value: "device", label: "GitHub 登录码" },
            { value: "local", label: "扫描本机账号" },
            { value: "paste", label: "粘贴令牌" },
          ]}
          onChange={setTab}
        />

        {tab === "device" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              点右下角「获取登录码并打开网页」，登录码会自动复制到剪贴板，在浏览器粘贴确认后即可自动完成绑定。
            </p>
            {session ? (
              <div className="dr-panel stack" style={{ gap: 10 }}>
                <div className="row-between" style={{ alignItems: "center" }}>
                  <span className="small muted">一次性登录码</span>
                  <div className="row" style={{ gap: 8 }}>
                    <strong className="mono" style={{ fontSize: 18, letterSpacing: 1.5 }}>
                      {session.userCode}
                    </strong>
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
                      {copiedCode ? "已复制" : "复制"}
                    </button>
                  </div>
                </div>
                <div className="row-between" style={{ gap: 8 }}>
                  <span className="row muted tiny" style={{ gap: 6 }}>
                    <Spinner />
                    正在等待你在网页中确认授权…
                  </span>
                  <button
                    type="button"
                    className="btn btn-xs"
                    onClick={() => void openUrl(session.verificationUri)}
                  >
                    打开授权网页
                  </button>
                </div>
              </div>
            ) : null}
            <input
              className="input"
              placeholder="GitHub 企业独立域名（可选，留空默认 github.com，如 company.ghe.com）"
              value={enterpriseHost}
              onChange={(e) => {
                setEnterpriseHost(e.target.value);
                setSession(null);
              }}
            />
            <input
              className="input"
              placeholder="备注（可选，例如：公司商业版）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {deviceErr ? <Banner tone="bad" title={deviceErr} /> : null}
          </div>
        ) : tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动查找这台电脑上 VS Code、JetBrains 或 Copilot CLI 已保存的登录配置（hosts.json / apps.json），只读不改动原客户端。
            </p>
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="input mono"
              rows={4}
              placeholder="粘贴 GitHub Copilot 授权令牌（ghu_... / gho_...）或 hosts.json 内容"
              value={text}
              onChange={(e) => {
                setText(e.target.value);
                setPasteErr(null);
              }}
            />
            <input
              className="input"
              placeholder="GitHub 企业独立域名（可选，个人版留空）"
              value={enterpriseHost}
              onChange={(e) => setEnterpriseHost(e.target.value)}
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
          platform="copilot"
          platformLabel="GitHub Copilot"
          value={pick}
          onChange={setPick}
          disabled={starting || scanning || pasting}
        />
      </div>
    </Modal>
  );
}
