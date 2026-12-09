/**
 * 账号 · Kimi Work（Kimi 桌面版会员）。
 *
 * 支持一键读取本机已登录的 Kimi 桌面客户端或粘贴凭证，自动续期登录状态，
 * 查看月度共享额度，放入通道后即可在任意客户端调用 Kimi Work 系列模型。
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, kimiWork } from "../../ipc/api";
import type {
  GatewayStatus,
  KimiWorkAccount,
  KimiWorkProbe,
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
type AddTab = "local" | "paste";

const CARD_HEIGHT = 210;

let cachedKimiWork: KimiWorkAccount[] | null = null;

function bucketOf(a: KimiWorkAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" && a.hasWorkToken ? "ok" : "attention";
}

function quotaRowsOf(a: KimiWorkAccount): GatewayQuotaRow[] {
  if (!a.usage) return [];
  const pct = Math.max(0, Math.min(100, Math.round(a.usage.percentUsed || 0)));
  const codePart =
    a.usage.codePercentUsed != null && a.usage.codePercentUsed > 0
      ? `（编码占 ${Math.round(a.usage.codePercentUsed)}%）`
      : "";
  return [
    {
      key: "monthly",
      label: "月度额度",
      hint: `已用 ${pct}%${codePart}`,
      percent: pct,
    },
  ];
}

export function KimiWorkAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<KimiWorkAccount[] | null>(() => cachedKimiWork);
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
      const [list] = await Promise.all([kimiWork.list(), reloadStatus()]);
      cachedKimiWork = list;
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
  const lane = useMemo(() => laneOf(status, "kimi-work"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.userId, a.accountRef, a.note].some((s) => s?.toLowerCase().includes(q)),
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

  const refreshOne = async (a: KimiWorkAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await kimiWork.refreshQuota(a.id);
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
          await kimiWork.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个 Kimi Work 账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await kimiWork.importLocal({ autoChannel: true });
      if (report.accounts.length === 0) {
        toast.info("这台电脑上还没有找到已登录的 Kimi 桌面客户端");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.accounts.length} 个 Kimi Work 账号并放入默认通道`);
    } catch (err) {
      toast.error("读取本机 Kimi 桌面端失败", { detail: err });
    }
  };

  const handleToggle = async (a: KimiWorkAccount) => {
    try {
      await kimiWork.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: KimiWorkAccount) => {
    try {
      await kimiWork.remove(a.id);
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
      label: "读取本机 Kimi 桌面端",
      hint: "读取这台电脑上 Kimi 桌面客户端已登录的 Work 账号",
      icon: "download",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void kimiWork
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置 Kimi Work 通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索名称、用户 ID、备注" }}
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
            title="还没有 Kimi Work 账号"
            action={
              <div className="row" style={{ gap: 8, justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => void quickScanLocal()}>
                  <Icon name="download" size={14} />
                  读取本机 Kimi 桌面端
                </button>
                <button type="button" className="btn" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  粘贴凭证添加
                </button>
              </div>
            }
          >
            先在 Kimi 官方桌面客户端登录开启 Work 模式的账号，再点「读取本机 Kimi 桌面端」即可一键导入并自动续期，供 Claude Code、Kimi CLI 等客户端直接调用。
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
            const needsLogin = a.status !== "active" || !a.hasWorkToken;
            const tone = !a.enabled
              ? "none"
              : needsLogin
                ? "warn"
                : pct != null
                  ? usageTone(pct)
                  : "ok";
            const modelCount = a.models.length || 5;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="moonshot" size={14} />}
                title={a.label}
                plan="Kimi Work"
                badges={
                  <>
                    {a.hasWebRefresh ? <span className="pill tiny">自动续期</span> : null}
                    <span className="pill tiny">{modelCount} 模型</span>
                  </>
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
                    : a.hasWebToken || a.hasWebRefresh
                      ? "已就绪，点右下角刷新查看月度额度"
                      : "仅导入工作密钥，可直接用于对话转发"
                }
                needsLogin={needsLogin}
                problem={a.lastError}
                reloginLabel="重新导入"
                onRelogin={() => setAdding(true)}
                refreshing={refreshing.has(a.id)}
                refreshLabel="刷新额度"
                onRefresh={() => void refreshOne(a)}
                stamp={a.lastCheckedAt ? timeAgo(a.lastCheckedAt) : null}
                chips={
                  channelsOfAccount(status, "kimi-work", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="kimi-work"
                      platformLabel="Kimi Work"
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
          platform="kimi-work"
          platformLabel="Kimi Work"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="moonshot" size={16} />}
          plan="Kimi Work"
          enabled={opened.enabled}
          usable={opened.status === "active" && opened.hasWorkToken}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint={
            opened.hasWebToken || opened.hasWebRefresh
              ? "点右上角刷新查看月度额度。"
              : "仅导入了工作密钥，可直接用于对话转发。"
          }
          reloginLabel="重新导入"
          fields={[
            { label: "自动续期", value: opened.hasWebRefresh ? "已支持" : "无" },
            { label: "可用模型", value: `${opened.models.length || 5} 个` },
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
        <KimiWorkAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (ids, pick, labelHint) => {
            setAdding(false);
            accountsChanged();
            if (pick.on && ids.length > 0) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "kimi-work",
                accountIds: ids,
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(labelHint || `已添加 ${ids.length} 个 Kimi Work 账号`);
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function KimiWorkAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (ids: string[], pick: ChannelPick, labelHint?: string) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("local");
  const [probe, setProbe] = useState<KimiWorkProbe | null>(null);
  const [pick, setPick] = useState<ChannelPick>(() =>
    initialChannelPick(status, "kimi-work", loadAutoPlace()),
  );
  const [note, setNote] = useState("");
  const [scanning, setScanning] = useState(false);
  const [scanErr, setScanErr] = useState<string | null>(null);

  const [text, setText] = useState("");
  const [pasting, setPasting] = useState(false);
  const [pasteErr, setPasteErr] = useState<string | null>(null);

  useEffect(() => {
    void kimiWork
      .probeLocal()
      .then(setProbe)
      .catch(() => {});
  }, []);

  const runLocalScan = async () => {
    setScanning(true);
    setScanErr(null);
    try {
      saveAutoPlace(pick.on);
      const report = await kimiWork.importLocal({
        note: note.trim() || undefined,
        autoChannel: false,
      });
      if (report.accounts.length === 0) {
        setScanErr("这台电脑上还没有找到已登录的 Kimi 桌面客户端配置。请先打开 Kimi 桌面版登录并进入一次 Work 模式。");
        return;
      }
      await onAdded(
        report.accounts.map((a) => a.id),
        pick,
        `已从本机导入 ${report.accounts.length} 个 Kimi Work 账号`,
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
      const report = await kimiWork.importText(text, {
        note: note.trim() || undefined,
        autoChannel: false,
      });
      await onAdded(
        report.accounts.map((a) => a.id),
        pick,
        report.accounts.length === 1
          ? `已添加 ${report.accounts[0]!.label}`
          : `已添加 ${report.accounts.length} 个 Kimi Work 账号`,
      );
    } catch (err) {
      setPasteErr(errorText(err));
    } finally {
      setPasting(false);
    }
  };

  return (
    <Modal
      title="添加 Kimi Work 账号"
      subtitle="直接读取本机 Kimi 桌面客户端，或粘贴导出的凭证与工作密钥。"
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
            { value: "local", label: "读取本机客户端" },
            { value: "paste", label: "粘贴凭证" },
          ]}
          onChange={setTab}
        />

        {tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动读取这台电脑上 Kimi 桌面客户端保存的工作凭证与会员登录状态，导入后无需保持 Kimi 桌面端常驻。
            </p>
            {probe?.present ? (
              <div className="dr-panel small">
                已检测到本机 Kimi 桌面端目录：<code className="mono tiny">{probe.path}</code>
              </div>
            ) : null}
            <input
              className="input"
              placeholder="备注（可选，例如：主力会员号）"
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
              placeholder="粘贴 Kimi 桌面端 config.toml、导出的 JSON 凭证包，或 sk-kimi- 工作密钥"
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
          platform="kimi-work"
          platformLabel="Kimi Work"
          value={pick}
          onChange={setPick}
          disabled={scanning || pasting}
        />
      </div>
    </Modal>
  );
}
