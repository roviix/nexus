/**
 * ZCode 账号卡。同步过套餐额度时展示 5 小时 / 7 天窗口进度；还没同步时展示上游与凭证摘要。
 * 卡片骨架（打码、点的颜色、正在用、掉登录提示、末行）在 `DeviceCard`。
 */
import { VendorLogo } from "../../relay/VendorLogo";
import { DeviceCard, pct100, type DeviceCardBase } from "./DeviceListParts";

export function ZcodeAccountCard({ prefix, ...base }: DeviceCardBase & { prefix: string }) {
  const a = base.account;
  const title = a.label || a.email || `${prefix}…${a.accountRef.slice(-6)}`;
  const isStartPlan = a.plan === "start-plan" || (!a.hasApiKey && a.hasJwt);
  const team = a.family?.includes("team") ?? false;
  const levelLabel = a.zcodeUsage?.level?.trim();
  const plan =
    levelLabel ||
    (isStartPlan ? "体验套餐" : team ? "团队版" : a.family?.includes("individual") ? "个人版" : "编码套餐");
  const planClass = isStartPlan ? "plan plan-free" : team ? "plan plan-team" : "plan plan-pro";
  const keyText = a.keyHint ? (a.keyHint.endsWith("…") ? a.keyHint : `${a.keyHint}…`) : `…${a.accountRef.slice(-6)}`;

  const windows = a.zcodeUsage?.windows ?? [];
  const rows = windows.slice(0, 2).map((w) => {
    const p = pct100(w.usedPercent);
    return {
      key: w.id,
      label: w.label,
      hint: `${w.label}已用 ${p}%`,
      percent: p,
      resetAt: w.resetAtMs ?? null,
    };
  });
  const worst =
    rows.length > 0 ? rows.reduce((acc, r) => Math.max(acc, r.percent), 0) : null;

  const kv =
    rows.length === 0 ? (
      <>
        <div>
          <span>凭证</span>
          <b className="mono">{keyText}</b>
        </div>
        <div>
          <span>形式</span>
          <b>{a.hasApiKey ? "编码套餐密钥" : "客户端登录态"}</b>
        </div>
        <div>
          <span>上游</span>
          <b>{a.provider === "bigmodel" ? "智谱开放平台" : "Z.ai"}</b>
        </div>
      </>
    ) : undefined;

  return (
    <DeviceCard
      {...base}
      title={title}
      logo={<VendorLogo vendor="zhipu" size={14} />}
      plan={plan}
      planClass={planClass}
      rows={rows.length > 0 ? rows : undefined}
      kv={kv}
      worst={worst}
      metered={rows.length > 0}
      checkedAt={a.zcodeUsage?.checkedAt ?? a.lastCheckedAt}
      checkedVerb={rows.length > 0 ? "更新" : "检查"}
      problem={a.status === "dead" ? undefined : "登录状态已失效，需要重新登录"}
      reloginLabel="登录"
    />
  );
}
