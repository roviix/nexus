/**
 * 账号 · 豆包工作。
 *
 * 支持手机豆包扫码登录与粘贴网页 Cookie，内置额度查询与每日签到，加入通道后即可供所有客户端调用
 * DeepSeek V4、GLM 5.3、Kimi K3.1 与豆包 2.1 工作模式模型。
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { doubao, errorText, gateway } from "../../ipc/api";
import type { DoubaoAccount, DoubaoQrSession, GatewayStatus } from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { VendorLogo } from "../../relay/VendorLogo";
import type { Route } from "../../shell/nav";
import { timeAgo } from "../../ui/format";
import { Banner, Empty, ErrorNote, Icon, Modal, Spinner } from "../../ui/primitives";
import { QrCodeSvg } from "../../ui/QrCode";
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
type AddTab = "qr" | "local" | "cookie";

const CARD_HEIGHT = 210;

let cachedDoubao: DoubaoAccount[] | null = null;

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  return Number.isInteger(n) ? String(n) : n.toFixed(1).replace(/\.0$/, "");
}

function bucketOf(a: DoubaoAccount): Exclude<ViewFilter, "all"> {
  if (!a.enabled) return "paused";
  return a.status === "active" ? "ok" : "attention";
}

function quotaRowsOf(a: DoubaoAccount): GatewayQuotaRow[] {
  const u = a.usage;
  if (!u || u.total <= 0) return [];
  const pct = Math.max(0, Math.min(100, u.percent > 0 ? u.percent : (u.used / u.total) * 100));
  return [
    {
      key: "main",
      label: "工作额度",
      hint: `剩余 ${fmtNum(u.remaining)} / 共 ${fmtNum(u.total)}`,
      percent: Math.round(pct),
    },
  ];
}

export function DoubaoAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [accounts, setAccounts] = useState<DoubaoAccount[] | null>(() => cachedDoubao);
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
      const [list] = await Promise.all([doubao.list(), reloadStatus()]);
      cachedDoubao = list;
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
  const lane = useMemo(() => laneOf(status, "doubao"), [status]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return all;
    return all.filter((a) =>
      [a.label, a.displayName, a.accountRef, a.note].some((s) => s?.toLowerCase().includes(q)),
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

  const refreshOne = async (a: DoubaoAccount) => {
    setRefreshing((s) => new Set(s).add(a.id));
    try {
      await doubao.refreshQuota(a.id);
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
          await doubao.refreshQuota(a.id);
        } catch {
          /* 单个失败写在账号自己的 lastError 里 */
        }
      });
      await reload();
      toast.ok(`已刷新 ${targets.length} 个豆包工作账号的额度`);
    } finally {
      setBulk(false);
    }
  };

  const handleCheckin = async (a: DoubaoAccount) => {
    setCheckingIn((s) => new Set(s).add(a.id));
    try {
      const res = await doubao.checkin(a.id);
      toast.ok(res.message || "签到已完成");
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

  const handleToggle = async (a: DoubaoAccount) => {
    try {
      await doubao.setEnabled(a.id, !a.enabled);
      gatewayChanged();
      await reload();
      toast.ok(a.enabled ? `已暂停 ${a.label}` : `已启用 ${a.label}`);
    } catch (err) {
      toast.error("没能切换开关", { detail: err });
    }
  };

  const handleRemove = async (a: DoubaoAccount) => {
    try {
      await doubao.remove(a.id);
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已删除 ${a.label}`);
    } catch (err) {
      toast.error("删除失败", { detail: err });
      throw err;
    }
  };

  const quickScanLocal = async () => {
    try {
      const report = await doubao.importLocal(true);
      if (report.imported.length === 0) {
        toast.info("这台电脑上还没有找到已登录的豆包或豆包工作客户端");
        return;
      }
      accountsChanged();
      gatewayChanged();
      await reload();
      toast.ok(`已从本机导入 ${report.imported.length} 个豆包账号并放入默认通道`);
    } catch (err) {
      toast.error("读取本机豆包客户端失败", { detail: err });
    }
  };

  const loaded = accounts !== null;
  const narrowed = view !== "all" || query.trim() !== "";
  const more: MenuItem[] = [
    {
      label: "读取本机已登录客户端",
      hint: "读取这台电脑上豆包 / 豆包工作客户端里的登录状态",
      icon: "download",
      onSelect: () => void quickScanLocal(),
    },
    {
      label: "重置接力状态",
      hint: "清掉冷却与耗尽记录，让账号重新参与接力",
      icon: "undo",
      onSelect: () =>
        void doubao
          .resetLane()
          .then(async () => {
            await reloadStatus();
            gatewayChanged();
            toast.ok("已重置豆包工作通道的接力状态");
          })
          .catch((err) => toast.error("重置失败", { detail: err })),
    },
  ];

  return (
    <div className="acct-dev">
      {!loaded || all.length > 0 ? (
        <AccountsToolbar<ViewFilter>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索名称、标识、备注" }}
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
            title="还没有豆包账号"
            action={
              <div className="row" style={{ gap: 8 }}>
                <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                  <Icon name="plus" size={14} />
                  添加豆包账号
                </button>
                <button type="button" className="btn" onClick={() => void quickScanLocal()}>
                  <Icon name="download" size={14} />
                  读取本机客户端
                </button>
              </div>
            }
          >
            支持手机豆包扫码、读取本机已登录的豆包 / 豆包工作客户端或粘贴网页 Cookie，同时支持豆包工作模型与不扣工作额度的日常对话模型。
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
            const checkinBadge = a.usage?.checkinDays ? (
              <span className="pill tiny">连签 {a.usage.checkinDays} 天</span>
            ) : a.usage?.checkinStatus === "checked_in" || a.usage?.checkinStatus === "already_checked_in" ? (
              <span className="pill tiny">今日已签</span>
            ) : null;

            return (
              <GatewayCard
                key={a.id}
                logo={<VendorLogo vendor="bytedance" size={14} />}
                title={a.label}
                plan="工作模式"
                badges={checkinBadge}
                tone={tone}
                current={isCurrent}
                currentLabel="网关在用"
                highlighted={a.id === openId}
                dimmed={!a.enabled || needsLogin}
                onOpen={() => setOpenId(a.id)}
                rows={rows}
                blank={
                  needsLogin
                    ? undefined
                    : "已就绪，点右下角刷新获取剩余工作额度"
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
                  channelsOfAccount(status, "doubao", a.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="doubao"
                      platformLabel="豆包工作"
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
          platform="doubao"
          platformLabel="豆包工作"
          accountId={opened.id}
          title={opened.label}
          logo={<VendorLogo vendor="bytedance" size={16} />}
          plan="工作模式"
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          quotaRows={quotaRowsOf(opened)}
          quotaEmptyHint="点右上角刷新获取剩余工作额度。"
          fields={[
            ...(opened.usage?.checkinDays ? [{ label: "连续签到", value: `${opened.usage.checkinDays} 天` }] : []),
            ...(opened.usage?.checkinStatus
              ? [{ label: "今日签到", value: opened.usage.checkinStatus === "checked_in" || opened.usage.checkinStatus === "already_checked_in" ? "已签到" : "未签到" }]
              : []),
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
            title: "执行每日签到领取额度",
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
        <DoubaoAddModal
          status={status}
          onClose={() => setAdding(false)}
          onAdded={async (addedList, pick) => {
            setAdding(false);
            accountsChanged();
            if (pick.on) {
              const fresh = await gateway.status().catch(() => status);
              await placeAndToast({
                status: fresh,
                platform: "doubao",
                accountIds: addedList.map((a) => a.id),
                target: pick.target,
                onChanged: reloadStatus,
              });
            } else {
              toast.ok(
                addedList.length === 1
                  ? `已添加 ${addedList[0]!.label}`
                  : `已添加 ${addedList.length} 个豆包账号`,
              );
            }
            gatewayChanged();
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}

function DoubaoAddModal({
  status,
  onClose,
  onAdded,
}: {
  status: GatewayStatus | null;
  onClose: () => void;
  onAdded: (accounts: DoubaoAccount[], pick: ChannelPick) => Promise<void>;
}) {
  const [tab, setTab] = useState<AddTab>("qr");
  const [pick, setPick] = useState<ChannelPick>(() => initialChannelPick(status, "doubao", loadAutoPlace()));
  const [note, setNote] = useState("");

  // ── 扫码登录态 ──
  const [qr, setQr] = useState<DoubaoQrSession | null>(null);
  const [qrLoading, setQrLoading] = useState(false);
  const [qrErr, setQrErr] = useState<string | null>(null);

  // ── 本机客户端读取态 ──
  const [scanning, setScanning] = useState(false);
  const [scanErr, setScanErr] = useState<string | null>(null);

  // ── Cookie 粘贴态 ──
  const [displayName, setDisplayName] = useState("");
  const [cookie, setCookie] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [cookieErr, setCookieErr] = useState<string | null>(null);

  const startQr = useCallback(async () => {
    setQrLoading(true);
    setQrErr(null);
    try {
      const session = await doubao.qrStart();
      setQr(session);
    } catch (err) {
      setQrErr(errorText(err));
    } finally {
      setQrLoading(false);
    }
  }, []);

  useEffect(() => {
    if (tab === "qr" && !qr && !qrLoading && !qrErr) {
      void startQr();
    }
  }, [tab, qr, qrLoading, qrErr, startQr]);

  useEffect(() => {
    if (tab !== "qr" || !qr) return;
    if (qr.status !== "waiting" && qr.status !== "scanned") return;
    let cancelled = false;
    const timer = window.setInterval(() => {
      void doubao
        .qrPoll(qr.id, note.trim() || undefined, false)
        .then((next) => {
          if (cancelled) return;
          setQr(next);
          if (next.status === "confirmed" && next.account) {
            saveAutoPlace(pick.on);
            void onAdded([next.account], pick);
          }
        })
        .catch((err) => {
          if (!cancelled) setQrErr(errorText(err));
        });
    }, 2000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [tab, qr, note, pick, onAdded]);

  const submitCookie = async () => {
    if (!cookie.trim() || submitting) return;
    setSubmitting(true);
    setCookieErr(null);
    try {
      saveAutoPlace(pick.on);
      const added = await doubao.importCookie(
        cookie,
        displayName.trim() || undefined,
        note.trim() || undefined,
        false,
      );
      await onAdded([added], pick);
    } catch (err) {
      setCookieErr(errorText(err));
    } finally {
      setSubmitting(false);
    }
  };

  const runLocalScan = async () => {
    if (scanning) return;
    setScanning(true);
    setScanErr(null);
    try {
      saveAutoPlace(pick.on);
      const report = await doubao.importLocal(false);
      if (report.imported.length === 0) {
        setScanErr("未在这台电脑上找到已登录的豆包或豆包工作客户端，请确认已在客户端登录，或改用手机扫码。");
        return;
      }
      await onAdded(report.imported, pick);
    } catch (err) {
      setScanErr(errorText(err));
    } finally {
      setScanning(false);
    }
  };

  const qrImgSrc = qr?.image
    ? qr.image.startsWith("data:")
      ? qr.image
      : `data:image/png;base64,${qr.image}`
    : null;

  return (
    <Modal
      title="添加豆包账号"
      subtitle="支持手机豆包扫码、读取本机客户端或粘贴网页 Cookie，添加后即可使用豆包工作与日常对话模型。"
      onClose={onClose}
      footer={
        tab === "cookie" ? (
          <>
            <button type="button" className="ti-key" onClick={onClose} disabled={submitting}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={submitting || !cookie.trim()}
              onClick={() => void submitCookie()}
            >
              {submitting ? <Spinner /> : null}
              {submitting ? "正在添加…" : "添加账号"}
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
            {qr && (qr.status === "expired" || qr.status === "canceled" || qrErr) ? (
              <button type="button" className="ti-key" onClick={() => void startQr()} disabled={qrLoading}>
                刷新二维码
              </button>
            ) : null}
            <button type="button" className="ti-key is-ink" onClick={onClose}>
              关闭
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
            { value: "qr", label: "手机豆包扫码" },
            { value: "local", label: "读取本机客户端" },
            { value: "cookie", label: "粘贴 Cookie" },
          ]}
          onChange={setTab}
        />

        {tab === "qr" ? (
          <div className="stack" style={{ gap: 12, alignItems: "center", padding: "8px 0" }}>
            {qrLoading ? (
              <div className="row" style={{ gap: 8, padding: "48px 0" }}>
                <Spinner />
                <span className="muted small">正在获取登录二维码…</span>
              </div>
            ) : qrErr ? (
              <Banner
                tone="bad"
                title={qrErr}
                action={
                  <button type="button" className="btn btn-sm" onClick={() => void startQr()}>
                    重试
                  </button>
                }
              />
            ) : qr ? (
              <>
                <div
                  style={{
                    padding: 12,
                    borderRadius: 12,
                    background: "#fff",
                    border: "1px solid var(--line)",
                    display: "inline-flex",
                  }}
                >
                  {qrImgSrc ? (
                    <img src={qrImgSrc} alt="豆包扫码登录二维码" width={180} height={180} style={{ display: "block" }} />
                  ) : qr.qrcodeUrl ? (
                    <QrCodeSvg text={qr.qrcodeUrl} size={180} />
                  ) : null}
                </div>
                <div className="small" style={{ textAlign: "center" }}>
                  {qr.status === "scanned"
                    ? "已扫码，请在手机豆包上点「确认登录」"
                    : qr.status === "expired"
                      ? "二维码已过期，请点下方「刷新二维码」"
                      : qr.message || "请打开手机豆包 App 扫一扫登录"}
                </div>
              </>
            ) : null}

            <input
              className="input"
              style={{ width: "100%" }}
              placeholder="备注（可选，例如：主力号）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
          </div>
        ) : tab === "local" ? (
          <div className="stack" style={{ gap: 10 }}>
            <p className="muted small" style={{ margin: 0 }}>
              自动查找这台电脑上已打开并登录的「豆包」或「豆包工作」桌面客户端，只读复制临时副本提取登录状态，不影响正在运行的客户端。
            </p>
            {scanErr ? <Banner tone="warn" title={scanErr} /> : null}
          </div>
        ) : (
          <div className="stack" style={{ gap: 10 }}>
            <input
              className="input"
              placeholder="账号名称（可选，方便区分多个账号）"
              value={displayName}
              onChange={(e) => setDisplayName(e.target.value)}
            />
            <textarea
              className="input mono"
              rows={5}
              placeholder="从已登录的 www.doubao.com 复制整段 Cookie（需含 sessionid 或 sid_tt），或直接粘贴导出的 JSON"
              value={cookie}
              onChange={(e) => {
                setCookie(e.target.value);
                setCookieErr(null);
              }}
            />
            <input
              className="input"
              placeholder="备注（可选）"
              value={note}
              onChange={(e) => setNote(e.target.value)}
            />
            {cookieErr ? <Banner tone="bad" title={cookieErr} /> : null}
          </div>
        )}

        <ChannelPickRow
          status={status}
          platform="doubao"
          platformLabel="豆包工作"
          value={pick}
          onChange={setPick}
          disabled={submitting}
        />
      </div>
    </Modal>
  );
}
