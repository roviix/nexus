/**
 * 账号卡末行左边的网关号池状态小标。
 *
 * 卡片上只展示「已在网关号池」的轻状态标（网关正在用 → 绿点，接力时跳过 → 琥珀点）；
 * 加入 / 移出网关号池统一收进账号详情抽屉的「使用位置」中，避免每张卡底部挂虚线操作按钮。
 */
import { Icon } from "../ui/primitives";
import { inGatewayRoster, type PoolMembership } from "./pools";
import "../pages/accounts/acct-cursor.css";

export function PoolChips({
  membership,
  addable: _addable,
  onEnroll: _onEnroll,
}: {
  membership: PoolMembership;
  addable?: boolean;
  onEnroll?: () => void | Promise<void>;
}) {
  const gw = membership.gateway;
  const inGateway = inGatewayRoster(gw);
  if (!inGateway) return null;

  return (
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
  );
}
