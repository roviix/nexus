/**
 * 账号 · Tabbit 浏览器（国内站 web.tabbit.com / 国际站 web.tabbit.ai）。
 *
 * 支持一键读取本机已登录的 Tabbit 浏览器会话，或粘贴网页 Cookie / token（自动识别国内站与国际站），
 * 内置周期用量查询与每日签到。
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, tabbit } from "../../ipc/api";
import type { GatewayStatus, TabbitAccount } from "../../ipc/types";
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
type AddTab = "local" | "paste";
type SiteChoice = "auto" | "https://web.tabbit.com" | "https://web.tabbit.ai";

const CARD_HEIGHT = 210;

let cachedTabbit: TabbitAccount[] | null = null;

function bucketOf(a: TabbitAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" ? "ok" : "attention";
}

function quotaRowsOf(a: TabbitAccount): GatewayQuotaRow[] {
  const u = a.usage;
  if (!u) return [];
  const pct = Math.max(0, Math.min(100, Math.round(u.usedPercent || 0)));
  return [
    {
      key: "cycle",
      label: "周期用量",
      hint: u.usageText || `已用 ${pct}%`,
      percent: pct,
    },
  ];
}

export function TabbitAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<TabbitAccount[] | null>(() => cachedTabbit);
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
      const [list] = await Promise.all([tabbit.list(), reloadStatus()]);
      cachedTabbit = list;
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
  const lane = useMemo(() => laneOf(status, "tabbit"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.displayName, a.uid, a.siteLabel, a.note].some((s) =>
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
      items.push({ value: "attention", label: "需重新导入", count: counts.attention, dot: "logged_out" });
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

  const refreshOne = async (a: TabbitAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await tabbit.refreshQuota(a.id);
      await reload();
    } catch (err) {
      toast.error(`没能刷新 ${a.label} 的用量`, { detail: err });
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
          await tabbit.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 Tabbit 账号的周期用量`);
    } finally {
      setBulk(false);
    }
  };

  const handleCheckin = async (a: TabbitAccount) => {
    setCheckingIn((s) => new Set(s).add(a.id));
    try {
      const updated = await tabbit.checkin(a.id);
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
      const report = await tabbit.importLocal(true);
      if (report.imported.length === 0) {
        toast.info("这台电脑上还没有找到已登录的 Tabbit 浏览器会话");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机 Tabbit 浏览器导入 ${report.imported.length} 个账号并放入默认通道`);
    } catch (err) {
      toast.error("读取本机 Tabbit 浏览器失败", { detail: err });
    }
  };

  const handleToggle = async (a: TabbitAccount) => {
    try {
      await tabbit.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: TabbitAccount) => {
    try {
      await tabbit.remove(a.id);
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
      label: "读取本机 Tabbit 浏览器",
      hint: "直接提取这台电脑上 Tabbit 浏览器已登录的账号",
      icon: "folder",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void tabbit
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 Tabbit 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索名称、站点、备注" }}
          refresh={
            loaded
              ? {
                  busy: bulk,
                  onClick: () => void refreshShown(),
                  label: narrowed ? `刷新当前 ${shown.length} 个账号的用量` : "刷新用量",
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
            title="还没有 Tabbit 浏览器账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => void quickScanLocal()}>
                  <Icon name="folder" size={14} />
                  一键读取本机 Tabbit 浏览器
                </button>
                <button type="button" className="btn" onClick={() => setAdding(true)}>
                  粘贴登录凭证
                </button>
              </div>
            }
          >
            支持国内站（web.tabbit.com）与国际站（web.tabbit.ai），自动同步 Tabbit 内置免费与会员模型目录，放进通道后无需保持浏览器开启即可在任意客户端调用。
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
            const modelCount = a.models.length || 6;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="tabbit" size={14} />}
                title={a.label}
                plan={a.usage?.plan || a.siteLabel}
                badges={
                  <span className="row" style={{ gap: 4 }}>
                    <span className="pill tiny">{modelCount} 模型</span>
                    {a.checkin?.streakDays ? (
                      <span className="pill tiny">连签 {a.checkin.streakDays} 天</span>
                    ) : a.checkin?.signedToday ? (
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
                    : "已就绪，点右下角刷新查看当前周期用量"
                }
                needsLogin={needsLogin}
                problem={a.lastError}
                reloginLabel="重新导入"
                onRelogin={() => setAdding(true)}
                refreshing={refreshing.has(a.id)}
                refreshLabel="刷新用量"
                onRefresh={() => void refreshOne(a)}
                stamp={a.lastCheckedAt ? timeAgo(a.lastCheckedAt) : null}
                chips={
                  channelsOfAccount(status, "tabbit", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="tabbit"
                      platformLabel="Tabbit 浏览器"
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
          platform="tabbit"
          platformLabel="Tabbit 浏览器"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="tabbit" size={16} />}
          plan={opened.usage?.plan || opened.siteLabel}
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新查看当前周期用量。"
          reloginLabel="重新导入"
          fields={[
            { label: "站点", value: opened.siteLabel },
            { label: "可用模型", value: `${opened.models.length || 6} 个` },
            ...(opened.checkin?.streakDays ? [{ label: "连续签到", value: `${opened.checkin.streakDays} 天` }] : []),
          ]}
          refreshing={refreshing.has(opened.id)}
          onClose={() => setOpenId(null)}
          onRefresh={() => refreshOne(opened)}
          onRelogin={() => {
            setOpenId(null);
            setAdding(true);
          }}
          extraAction={{
            label: "每日签到",
            busy: checkingIn.has(opened.id),
            title: "执行每日签到",
            onClick: () => handleCheckin(opened),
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
        <TabbitAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "tabbit",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 Tabbit 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function TabbitAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("local");
  const [site, setSite] = useState<SiteChoice>("auto");
  const [displayName, setDisplayName] = useState("");
  const [note, setNote] = useState("");
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "tabbit", loadAutoPlace()),
  );

  // ── 本机扫描态 ──
  const [scanning, setScanning] = useState(false);
  const [scanErr, setScanErr] = useState<string | null>(null);

  // ── 粘贴态 ──
  const [text, setText] = useState("");
  const [pasting, setPasting] = useState(false);
  const [pasteErr, setPasteErr] = useState<string | null>(null);

  const runLocalScan = async () => {
    setScanning(true);
    setScanErr(null);
    try {
      saveAutoPlace(pick.on);
      const report = await tabbit.importLocal(false);
      if (report.imported.length === 0) {
        setScanErr("这台电脑上还没有找到已登录的 Tabbit 浏览器会话，请先在 Tabbit 浏览器中登录或改用「粘贴登录凭证」。");
        return;
      }
      await onAdded(
        report.imported.map((a) => a.id),
        pick,
        `已从本机 Tabbit 浏览器导入 ${report.imported.length} 个账号`,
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
      const acct = await tabbit.importText(text, {
        site: site === "auto" ? undefined : site,
        displayName: displayName.trim() || undefined,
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
      title="添加 Tabbit 浏览器账号"
      subtitle="读取本机 Tabbit 浏览器登录态或粘贴网页凭证，后续直连对话无需打开浏览器窗口。"
      onClose={onClose}
      footer={
        tab === "local" ? (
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
              {pasting ? "正在验证…" : "添加账号"}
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
            { value: "local", label: "读取本机浏览器" },
            { value: "paste", label: "粘贴登录凭证" },
          ]}
          onChange={setTab}
        />

        {tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动读取这台电脑上 Tabbit 浏览器保存的登录 Cookie（国内站与国际站都会检查），浏览器运行中也能安全读取副本。
            </p>
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <div className="row-between" style={{ alignItems: "center" }}>
              <span className="small muted">所属站点</span>
              <Segmented<SiteChoice>
                size="sm"
                value={site}
                label="所属站点"
                items={[
                  { value: "auto", label: "自动识别" },
                  { value: "https://web.tabbit.com", label: "国内站" },
                  { value: "https://web.tabbit.ai", label: "国际站" },
                ]}
                onChange={setSite}
              />
            </div>
            <input
              className="input"
              placeholder="账号名称（可选，方便区分多个账号）"
              value={displayName}
              onChange={(e) => setDisplayName(e.target.value)}
            />
            <textarea
              className="input mono"
              rows={5}
              placeholder="从已登录的 web.tabbit.com 或 web.tabbit.ai 复制 token 值、整段 Cookie 或导出的 JSON"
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
          platform="tabbit"
          platformLabel="Tabbit 浏览器"
          value={pick}
          onChange={setPick}
          disabled={scanning || pasting}
        />
      </div>
    </Modal>
  );
}
