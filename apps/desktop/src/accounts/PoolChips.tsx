/**
 * 账号卡末行左边的网关号池小标。
 *
 * 桌面切号已直接统一读取账号库，不再需要独立的「切号池」概念，因此卡片只标是否已加入网关号池：
 * 网关此刻正用它接力 → 绿点；名单里有但拿不到凭证（接力时跳过）→ 琥珀点；
 * 给了 `onEnroll` 且这个号出得了流量 → 虚线「+ 放进网关号池」键，直接在卡上补。
 */
import { useState } from "react";
import { Icon, Spinner } from "../ui/primitives";
import { inGatewayRoster, type PoolMembership } from "./pools";
import "../pages/accounts/acct-cursor.css";

export function PoolChips({
  membership,
  addable,
  onEnroll,
}: {
  membership: PoolMembership;
  /**
   * 这个号此刻能不能出流量（不是掉登录、已失效，也没归档）。不给就照网关自己的判断：
   * 它看得到这个号的凭证来源（`available`）才算能。
   */
  addable?: boolean;
  /** 放进网关号池。给了才出现那枚虚线小标；按下后转圈，等它结束（成功失败都一样）才复位。 */
  onEnroll?: () => void | Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const gw = membership.gateway;
  const inGateway = inGatewayRoster(gw);
  // 网关自己说用不了（`none`：没有凭证来源）的号，放进名单也只会被跳过，别给这枚键。
  const canAdd = Boolean(onEnroll) && !inGateway && gw !== "none" && (addable ?? gw === "available");
  if (!inGateway && !canAdd) return null;

  async function enroll() {
    if (!onEnroll || busy) return;
    setBusy(true);
    try {
      await onEnroll();
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      {inGateway ? (
        <span
          className="use-chip"
          title={
            gw === "current"
              ? "在网关号池里，网关此刻正用它接力"
              : gw === "skipped"
                ? "在网关号池里，但此刻拿不到凭证，接力时跳过"
                : "在网关号池里，额度到线时接力用它"
          }
        >
          {gw === "current" ? (
            <i className="use-chip-dot" aria-label="正在接力" />
          ) : gw === "skipped" ? (
            <i className="use-chip-dot is-warn" aria-label="接力时跳过" />
          ) : (
            <Icon name="gateway" size={10} />
          )}
          网关号池
        </span>
      ) : null}
      {canAdd ? (
        <button
          type="button"
          className="use-chip is-add"
          disabled={busy}
          title="放进本地网关的 Cursor 号池，额度到线时接力用它"
          onClick={() => void enroll()}
        >
          {busy ? <Spinner /> : <Icon name="plus" size={10} />}
          放进网关号池
        </button>
      ) : null}
    </>
  );
}
