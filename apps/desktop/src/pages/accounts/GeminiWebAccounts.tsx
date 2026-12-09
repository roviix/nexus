/**
 * Gemini 网页通道。Cookie 登录 gemini.google.com，与其他平台共享同一套顶栏工具栏与弹窗。
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { gateway, geminiWeb } from "../../ipc/api";
import type { DeviceAccount, GatewayStatus } from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { VendorLogo } from "../../relay/VendorLogo";
import type { Route } from "../../shell/nav";
import { Empty, ErrorNote, Icon, Modal } from "../../ui/primitives";
import { toast } from "../../ui/toast";
import { AccountsToolbar, type StatusPillItem } from "./AccountsToolbar";
import { ChannelChips, ChannelPickRow, initialChannelPick, type ChannelPick } from "./ChannelChips";
import { channelsOfAccount, loadAutoPlace, placeAndToast, saveAutoPlace } from "./channelPlacement";
import { GatewayCard } from "./GatewayCard";
import { accountsChanged } from "./platformCounts";
import { SimpleAccountDrawer } from "./SimpleAccountDrawer";

type ViewFilter = "all" | "active" | "disabled";

export function GeminiWebAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const [list, setList] = useState<DeviceAccount[]>([]);
  const [status, setStatus] = useState<GatewayStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<unknown>(null);
  const [adding, setAdding] = useState(false);
  const [cookie, setCookie] = useState("");
  const [email, setEmail] = useState("");
  const [busy, setBusy] = useState(false);
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<ViewFilter>("all");
  const [openId, setOpenId] = useState<string | null>(null);
  const [pick, setPick] = useState<ChannelPick>(() => initialChannelPick(null, "gemini-web", loadAutoPlace()));
  const opened = useMemo(() => list.find((a) => a.id === openId) ?? null, [list, openId]);

  const reloadStatus = useCallback(async () => {
    try {
      const next = await gateway.status();
      setStatus(next);
    } catch {
      setStatus(null);
    }
  }, []);

  const reload = useCallback(async () => {
    setError(null);
    try {
      const [accounts] = await Promise.all([geminiWeb.list(), reloadStatus()]);
      setList(accounts);
    } catch (err) {
      setError(err);
    } finally {
      setLoading(false);
    }
  }, [reloadStatus]);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => onGatewayChanged(() => void reloadStatus()), [reloadStatus]);

  const searched = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return list;
    return list.filter((a) => [a.label, a.email, a.accountRef, a.note].some((s) => s?.toLowerCase().includes(q)));
  }, [list, query]);

  const activeCount = searched.filter((a) => a.enabled && a.status === "active").length;
  const disabledCount = searched.length - activeCount;

  const statusItems = useMemo<StatusPillItem<ViewFilter>[]>(() => {
    const items: StatusPillItem<ViewFilter>[] = [{ value: "all", label: "全部", count: searched.length }];
    if (activeCount > 0 || filter === "active") items.push({ value: "active", label: "可用", count: activeCount, dot: "long_lived" });
    if (disabledCount > 0 || filter === "disabled") items.push({ value: "disabled", label: "已停用", count: disabledCount, dot: "dead" });
    return items;
  }, [searched.length, activeCount, disabledCount, filter]);

  const filteredList = useMemo(() => {
    if (filter === "active") return searched.filter((a) => a.enabled && a.status === "active");
    if (filter === "disabled") return searched.filter((a) => !(a.enabled && a.status === "active"));
    return searched;
  }, [searched, filter]);

  const add = async () => {
    if (!cookie.trim() || busy) return;
    setBusy(true);
    setError(null);
    try {
      saveAutoPlace(pick.on);
      const added = await geminiWeb.importCookie(cookie, email.trim() || undefined, undefined, false);
      setCookie("");
      setEmail("");
      setAdding(false);
      accountsChanged();
      if (pick.on) {
        const fresh = await gateway.status().catch(() => status);
        await placeAndToast({
          status: fresh,
          platform: "gemini-web",
          accountIds: [added.id],
          target: pick.target,
          onChanged: reloadStatus,
        });
      } else {
        toast.ok("已添加 Gemini 网页账号");
      }
      gatewayChanged();
      await reload();
    } catch (err) {
      toast.error("添加失败", { detail: err });
    } finally {
      setBusy(false);
    }
  };

  const showBar = loading || list.length > 0;

  return (
    <div className="acct-dev">
      {showBar ? (
        <AccountsToolbar<ViewFilter>
          status={!loading ? { value: filter, items: statusItems, onChange: setFilter } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索账号" }}
          add={{ label: "添加账号", onClick: () => setAdding(true) }}
        />
      ) : null}

      <ErrorNote error={error} onRetry={() => void reload()} />

      {loading ? null : list.length === 0 ? (
        error ? null : (
          <Empty
            title="还没有 Gemini 网页账号"
            action={
              <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                <Icon name="plus" size={14} />
                添加账号
              </button>
            }
          >
            粘贴已登录 gemini.google.com 的浏览器 Cookie（含 __Secure-1PSID）。
          </Empty>
        )
      ) : filteredList.length === 0 ? (
        <Empty
          icon={null}
          title="没有对得上的账号"
          action={
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => {
                setQuery("");
                setFilter("all");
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
          {filteredList.map((account) => {
            const title = account.label || account.email || account.accountRef;
            const usable = account.status === "active";
            return (
              <GatewayCard
                key={account.id}
                logo={<VendorLogo vendor="google" size={14} />}
                title={title}
                plan="网页"
                planClass="plan"
                highlighted={account.id === openId}
                dimmed={!account.enabled || !usable}
                tone={usable && account.enabled ? "ok" : "warn"}
                blank={usable ? "Cookie 已保存" : "需更新 Cookie"}
                problem={account.lastError}
                onOpen={() => setOpenId(account.id)}
                chips={
                  channelsOfAccount(status, "gemini-web", account.id).length > 0 ? (
                    <ChannelChips
                      status={status}
                      platform="gemini-web"
                      platformLabel="Gemini Web"
                      accountId={account.id}
                      addable={account.enabled && usable}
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
          platform="gemini-web"
          platformLabel="Gemini Web"
          accountId={opened.id}
          title={opened.label || opened.email || opened.accountRef}
          logo={<VendorLogo vendor="google" size={16} />}
          plan="网页"
          enabled={opened.enabled}
          usable={opened.status === "active"}
          problem={opened.lastError}
          createdAt={opened.createdAt}
          lastCheckedAt={opened.lastCheckedAt}
          source="浏览器 Cookie"
          reloginLabel="更新 Cookie"
          fields={[
            { label: "账号标识", value: opened.email || opened.accountRef, copy: opened.email || opened.accountRef, mono: true },
            { label: "状态", value: opened.status === "active" ? "Cookie 已保存" : "需要重新粘贴 Cookie", tone: opened.status === "active" ? undefined : "bad" },
          ]}
          onClose={() => setOpenId(null)}
          onRelogin={() => {
            setOpenId(null);
            setAdding(true);
          }}
          onToggle={async (next) => {
            await geminiWeb.setEnabled(opened.id, next);
            gatewayChanged();
            await reload();
            toast.ok(next ? "已启用" : "已暂停");
          }}
          onRemove={async () => {
            await geminiWeb.remove(opened.id);
            accountsChanged();
            gatewayChanged();
            await reload();
            toast.ok("已删除 Gemini 网页账号");
          }}
          onStatusChanged={async () => {
            await reloadStatus();
            gatewayChanged();
          }}
        />
      ) : null}

      {adding ? (
        <Modal
          compact
          title="添加 Gemini 网页账号"
          onClose={() => setAdding(false)}
          footer={
            <>
              <button type="button" className="ti-key" onClick={() => setAdding(false)}>
                取消
              </button>
              <button type="button" className="ti-key is-ink" disabled={busy || !cookie.trim()} onClick={() => void add()}>
                {busy ? "添加中…" : "添加"}
              </button>
            </>
          }
        >
          <div className="stack" style={{ gap: 12 }}>
            <input
              className="input"
              placeholder="备注或邮箱（可选）"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
            />
            <textarea
              className="input"
              rows={4}
              placeholder="从 gemini.google.com 请求头复制整段 Cookie（需包含 __Secure-1PSID）"
              value={cookie}
              onChange={(e) => setCookie(e.target.value)}
            />
            <ChannelPickRow
              status={status}
              platform="gemini-web"
              platformLabel="Gemini Web"
              value={pick}
              onChange={setPick}
              disabled={busy}
            />
          </div>
        </Modal>
      ) : null}
    </div>
  );
}
