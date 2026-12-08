/**
 * 账号抽屉的「Grok Bot」页：给独立安装的 Grok Bot 客户端改登这个号；
 * 若仍在使用旧版 Sand 补丁直连模式，可展开底部折叠项管理旧 Bot 通道凭证。
 */
import { useCallback, useEffect, useState } from "react";
import { errorText, grokbot } from "../../ipc/api";
import type { Account, GrokBotIdentity, GrokBotStatus } from "../../ipc/types";
import { canUseDashboard, hasLiveAccess } from "../../ui/accounts";
import { confirm } from "../../ui/confirm";
import { timeUntil } from "../../ui/format";
import { Banner, Icon, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { toast } from "../../ui/toast";
import { DrawerSection } from "./ChatGptProviderParts";
import { StatusRow } from "./CursorDrawerParts";

type Busy = null | "use" | "identify" | "launch" | "mint" | "renew" | "client";

/** 能不能写进 Grok Bot 客户端：有 refresh，或还活着的桌面 session。网站 web 会话一续期就会被踢掉。 */
function canLoginGrokBotClient(account: Account): boolean {
  if (account.status === "dead") return false;
  if (account.hasRefresh) return true;
  return hasLiveAccess(account) && account.accessTokenType === "session";
}

export function GrokBotTab({ account }: { account: Account }) {
  const [masked] = useEmailMask();
  const shown = shownEmail(account.email, masked);
  const [st, setSt] = useState<GrokBotStatus | null>(null);
  const [loadError, setLoadError] = useState<unknown>(null);
  const [identity, setIdentity] = useState<GrokBotIdentity | null>(null);
  const [busy, setBusy] = useState<Busy>(null);
  const [showLegacy, setShowLegacy] = useState(false);

  const load = useCallback(async () => {
    const status = await grokbot.status();
    if (!status) throw new Error("Grok Bot 的状态读回来是空的");
    setSt(status);
    setLoadError(null);
  }, []);

  const firstLoad = useCallback(() => {
    setLoadError(null);
    load().catch((err: unknown) => setLoadError(err));
  }, [load]);

  useEffect(() => {
    firstLoad();
  }, [firstLoad]);

  useEffect(() => {
    if (!st?.direct) return;
    const t = window.setInterval(() => void load().catch(() => undefined), 30_000);
    return () => window.clearInterval(t);
  }, [st?.direct, load]);

  useEffect(() => {
    setIdentity(null);
  }, [st?.activeSlot]);

  const mine = account.email.toLowerCase();
  const direct = st?.direct ?? null;
  const directOk = !!direct && (!direct.expired || direct.canRenew);
  const directOwner = direct?.accountEmail?.toLowerCase() ?? null;
  const directIsMine = directOk && directOwner === mine;
  const canUse = canUseDashboard(account) && account.status !== "dead";

  async function refresh() {
    try {
      await load();
    } catch (err) {
      toast.error("没读到最新的 Grok Bot 状态", { detail: err });
    }
  }

  async function act<T>(kind: NonNullable<Busy>, work: () => Promise<T>, msg: { ok: string | ((v: T) => string); error: string }) {
    setBusy(kind);
    let value: T;
    try {
      value = await work();
    } catch (err) {
      toast.error(msg.error, { detail: err });
      setBusy(null);
      return;
    }
    await refresh();
    setBusy(null);
    toast.ok(typeof msg.ok === "function" ? msg.ok(value) : msg.ok);
  }

  /** 让 Grok Bot 客户端改登这个号：它在跑就会被退出重启，正在跑的任务会断 —— 先问一句。 */
  async function loginClient() {
    const running = Boolean(st?.app.running);
    const ok = await confirm(
      running
        ? `会退出并重启 Grok Bot 客户端，改登 ${shown}。客户端里正在跑的任务会被打断。`
        : `会改写 Grok Bot 客户端的登录，下次打开就是 ${shown}。`,
      { title: "让 Grok Bot 改登这个号？", okLabel: running ? "重启并改登" : "改登", danger: running },
    );
    if (!ok) return;
    await act(
      "client",
      async () => {
        await grokbot.switchClient(account.id);
        setIdentity(await grokbot.identify());
      },
      { ok: `Grok Bot 客户端已改登 ${shown}`, error: "没能让 Grok Bot 改登这个号" },
    );
  }

  if (loadError != null) {
    return (
      <Banner
        tone="bad"
        title="读不到 Grok Bot 的状态"
        hint={errorText(loadError)}
        action={
          <button type="button" className="btn btn-sm" onClick={firstLoad}>
            重试
          </button>
        }
      />
    );
  }

  if (!st) {
    return (
      <p className="cdr-wait">
        <Spinner />
        正在读 Grok Bot 的状态…
      </p>
    );
  }

  const app = st.app;
  const activeEmail = (identity?.email ?? st.activeEmail)?.toLowerCase() ?? null;
  const clientIsThis = activeEmail === mine;
  const other = (e: string) => <span className="mono">{shownEmail(e, masked)}</span>;

  return (
    <div className="cdr-pane">
      <DrawerSection title="Grok Bot 客户端" aside="给独立安装的 Grok Bot 桌面端切换登录账号">
        <div className="cdr-rows">
          <StatusRow
            label="客户端登录"
            value={
              !app.installed
                ? "未安装"
                : clientIsThis
                  ? "这个号"
                  : activeEmail
                    ? other(activeEmail)
                    : app.signedIn === false
                      ? "未登录"
                      : "未识别"
            }
            state={clientIsThis ? "live" : activeEmail ? "in" : "none"}
            action={
              clientIsThis ? null : (
                <button
                  type="button"
                  className="btn btn-sm"
                  disabled={busy !== null || !app.installed || !canLoginGrokBotClient(account)}
                  title={
                    !app.installed
                      ? "先安装 Grok Bot"
                      : account.status === "dead"
                        ? "这个号已失效"
                        : account.hasRefresh
                          ? "退出并重启 Grok Bot，让客户端改登这个号"
                          : account.accessTokenType === "web"
                            ? "网站会话不能直接登进 Grok Bot。先到「凭证与配置」换成桌面 session，或授权一次拿到 refresh_token"
                            : hasLiveAccess(account)
                              ? "退出并重启 Grok Bot。仅会话的桌面 token 会同时写进 refresh 那一格"
                              : "需要 refresh_token，或一把还没过期的桌面 session"
                  }
                  onClick={() => void loginClient()}
                >
                  {busy === "client" ? <Spinner /> : null}
                  登录这个号
                </button>
              )
            }
          />
        </div>
        <div className="cdr-acts" style={{ marginTop: 10 }}>
          {app.installed && app.signedIn !== false ? (
            <button
              type="button"
              className="btn btn-sm btn-quiet"
              disabled={busy !== null}
              title="读钥匙串确认客户端当前登着谁；首次会弹系统授权"
              onClick={() =>
                void act(
                  "identify",
                  async () => {
                    const id = await grokbot.identify();
                    setIdentity(id);
                    return id;
                  },
                  { ok: (id) => (id.email ? `客户端登着 ${shownEmail(id.email, masked)}` : "客户端没登着号"), error: "没能识别客户端登着谁" },
                )
              }
            >
              {busy === "identify" ? <Spinner /> : null}
              识别当前登录
            </button>
          ) : null}
          <button
            type="button"
            className="btn btn-sm btn-quiet"
            disabled={busy !== null}
            title={app.installed ? "打开 Grok Bot" : "到 x.ai/bot 下载"}
            onClick={() =>
              void act("launch", () => grokbot.launch(), {
                ok: app.installed ? "已打开 Grok Bot" : "已打开 Grok Bot 的下载页",
                error: "没能打开 Grok Bot",
              })
            }
          >
            {busy === "launch" ? <Spinner /> : <Icon name="external" size={13} />}
            {app.installed ? "打开 Grok Bot" : "下载 Grok Bot"}
          </button>
        </div>
      </DrawerSection>

      {/* 旧版 Sand 补丁直连凭证：新版网关已不再依赖，仅兼容仍使用旧补丁的用户，默认折叠。 */}
      {showLegacy || directOk ? (
        <DrawerSection title="旧版 Sand 补丁凭证" aside="仅旧计费补丁直连模式使用，本地网关不依赖它">
          <div className="cdr-rows">
            <StatusRow
              label="直连凭证"
              value={
                directIsMine
                  ? direct!.expired
                    ? "这个号 · 下次自动续"
                    : `这个号 · ${timeUntil(direct!.expiresAtMs)}续`
                  : directOk
                    ? direct!.accountEmail
                      ? other(direct!.accountEmail)
                      : "另一个号"
                    : "未设置"
              }
              state={directIsMine ? "live" : directOk ? "in" : "none"}
              action={
                directIsMine ? (
                  direct!.canRenew ? (
                    <button
                      type="button"
                      className="btn btn-sm btn-quiet"
                      disabled={busy !== null}
                      onClick={() => void act("renew", () => grokbot.renewDirect(), { ok: "补丁凭证已续上", error: "没续上补丁凭证" })}
                    >
                      {busy === "renew" ? <Spinner /> : "续一次"}
                    </button>
                  ) : null
                ) : (
                  <button
                    type="button"
                    className="btn btn-sm btn-quiet"
                    disabled={busy !== null || !canUse}
                    onClick={() =>
                      void act("use", () => grokbot.mintForAccount(account.id), {
                        ok: "旧版 Sand 补丁凭证已换成这个号",
                        error: "没能生成补丁凭证",
                      })
                    }
                  >
                    {busy === "use" ? <Spinner /> : "用这个号"}
                  </button>
                )
              }
            />
          </div>
          {clientIsThis ? (
            <div className="cdr-acts" style={{ marginTop: 8 }}>
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                disabled={busy !== null}
                onClick={() => void act("mint", () => grokbot.mintDirect(), { ok: "已从客户端生成旧版补丁凭证", error: "没能从客户端生成凭证" })}
              >
                {busy === "mint" ? <Spinner /> : null}
                从客户端生成
              </button>
            </div>
          ) : null}
        </DrawerSection>
      ) : (
        <div className="cdr-acts">
          <button type="button" className="btn btn-sm btn-quiet" onClick={() => setShowLegacy(true)}>
            旧版 Sand 补丁凭证…
          </button>
        </div>
      )}
    </div>
  );
}
