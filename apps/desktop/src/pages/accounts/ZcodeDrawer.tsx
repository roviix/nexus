/**
 * ZCode 账号详情抽屉。骨架（标题区、通道、页脚）在 `DeviceDrawer`，这里展示 5 小时 / 7 天窗口进度、
 * 赠送额度余量与一键领取按钮，以及上游与凭证信息。
 */
import { useState } from "react";
import { zcode } from "../../ipc/api";
import { VendorLogo } from "../../relay/VendorLogo";
import { Icon, Spinner } from "../../ui/primitives";
import { toast } from "../../ui/toast";
import { resetInShort, shortDateTime } from "../../ui/usage";
import { DrawerSection } from "./ChatGptProviderParts";
import {
  DeviceDrawer,
  deviceHealth,
  DrawerMeters,
  DrawerRow,
  usageStamp,
  type DeviceDrawerBase,
} from "./DeviceDrawer";
import { pct100, stampText } from "./DeviceListParts";

export function ZcodeDrawer(base: DeviceDrawerBase) {
  const a = base.account;
  const [claiming, setClaiming] = useState(false);
  const title = a.label || a.email || `${base.prefix}…${a.accountRef.slice(-6)}`;
  const isStartPlan = a.plan === "start-plan" || (!a.hasApiKey && a.hasJwt);
  const team = a.family?.includes("team") ?? false;
  const usage = a.zcodeUsage ?? null;
  const plan =
    usage?.level?.trim() ||
    (isStartPlan ? "体验套餐" : team ? "团队版" : a.family?.includes("individual") ? "个人版" : "编码套餐");
  const planClass = isStartPlan ? "plan plan-free" : team ? "plan plan-team" : "plan plan-pro";
  const upstream = a.provider === "bigmodel" ? "智谱开放平台" : "Z.ai";
  const form = a.hasApiKey ? "编码套餐密钥" : "客户端登录态";
  const keyText = a.keyHint ? (a.keyHint.endsWith("…") ? a.keyHint : `${a.keyHint}…`) : null;
  const email = a.email?.trim() || null;

  const meterRows =
    usage?.windows.map((w) => {
      const p = pct100(w.usedPercent);
      return {
        key: w.id,
        label: w.label,
        detail: w.resetAtMs ? resetInShort(w.resetAtMs) : null,
        percent: p,
        hint: `${w.label}已用 ${p}%`,
      };
    }) ?? [];
  const worst =
    meterRows.length > 0 ? meterRows.reduce((acc, r) => Math.max(acc, r.percent), 0) : null;
  const gifts = usage?.gifts ?? [];

  async function handleClaimGifts() {
    setClaiming(true);
    try {
      const report = await zcode.claimGifts(a.id);
      toast.ok(report.message);
      base.onRefresh?.();
    } catch (err) {
      toast.error("领取赠送额度未成功", { detail: err });
    } finally {
      setClaiming(false);
    }
  }

  return (
    <DeviceDrawer
      {...base}
      platform="zcode"
      platformLabel="ZCode"
      title={title}
      logo={<VendorLogo vendor="zhipu" size={18} />}
      plan={plan}
      planClass={planClass}
      health={deviceHealth(a, worst, "需要重新登录")}
      checked={usage?.checkedAt ? usageStamp(usage.checkedAt) : stampText(a.lastCheckedAt, "检查")}
      problem={a.status === "dead" ? undefined : "登录状态已失效，需要重新登录"}
      canRefresh={true}
      reauth={{ label: "重新登录", icon: "external" }}
      overview={(ctx) => (
        <>
          <DrawerSection
            title="套餐与额度"
            aside={
              ctx.usable ? (
                <button
                  type="button"
                  className="btn btn-sm btn-quiet"
                  disabled={claiming}
                  onClick={() => void handleClaimGifts()}
                >
                  {claiming ? <Spinner /> : <Icon name="plus" size={12} />}
                  {claiming ? "正在领取…" : "领取赠送额度"}
                </button>
              ) : undefined
            }
          >
            <div className="kv">
              <DrawerRow label="上游" value={upstream} />
            </div>
            {meterRows.length > 0 ? (
              <DrawerMeters rows={meterRows} />
            ) : (
              <p className="cgp-none">点右上角的「刷新」拉取 5 小时与 7 天套餐额度；若只有固定密钥且无账号登录态，额度以官网控制台显示为准。</p>
            )}
          </DrawerSection>

          {gifts.length > 0 ? (
            <DrawerSection title="赠送额度">
              <div className="kv">
                {gifts.map((g, idx) => (
                  <DrawerRow
                    key={`${g.name}-${idx}`}
                    label={g.name}
                    value={`${Math.round(g.remaining * 100) / 100} / ${Math.round(g.total * 100) / 100}`}
                    hint={g.expiresAt ? `${shortDateTime(g.expiresAt)} 到期` : undefined}
                  />
                ))}
              </div>
            </DrawerSection>
          ) : null}

          <DrawerSection title="凭证">
            <div className="kv">
              {email && email !== title ? <DrawerRow label="账号" value={ctx.mask(email)} copy={email} mono /> : null}
              <DrawerRow label="形式" value={form} />
              {a.hasApiKey || keyText ? (
                <DrawerRow
                  label="凭证摘要"
                  value={keyText ?? "—"}
                  mono={Boolean(keyText)}
                  faint={!keyText}
                  hint={keyText ? "只留前几位用于区分不同账号" : undefined}
                />
              ) : null}
              {a.accountRef !== title && a.accountRef !== a.email ? (
                <DrawerRow label="账号 ID" value={ctx.mask(a.accountRef)} copy={a.accountRef} mono />
              ) : null}
              {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
            </div>
          </DrawerSection>
        </>
      )}
      source={a.hasApiKey ? "编码套餐密钥" : "客户端登录态"}
      deleteWarning="会连同它的凭证一起从 Nexus 删除，不可恢复；官方客户端里的登录不受影响。"
    />
  );
}
