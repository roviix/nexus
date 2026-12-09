/**
 * 「这个号会被网关用到吗」在卡片和添加弹窗里的两种样子。
 *
 * - `ChannelChips`：卡片末行左边。进了哪几条通道就是哪几枚中性小标（网关此刻正用着它的那一枚
 *   多一颗绿点）；一条都没进时是一枚虚线的「+ 放进通道」—— 加了号还差这一步，直接在卡上补上，
 *   不用跑去通道页。
 * - `ChannelPickRow`：添加弹窗底部「同时放入通道：[Kiro ▾]」。默认勾上，选项是这个平台已有的
 *   通道，最后一项是「自动新建」。
 *
 * 两处放号走的是同一个 `placeAndToast`，说的话也一样。
 */
import type { GatewayStatus } from "../../ipc/types";
import { channelsOfPlatform } from "../../gateway/channels";
import { Icon } from "../../ui/primitives";
import { Select } from "../../ui/Select";
import { channelsOfAccount, isCurrentIn, NEW_CHANNEL, placementOptions } from "./channelPlacement";
import "./accounts.css";

export function ChannelChips({
  status,
  platform,
  platformLabel: _platformLabel,
  accountId,
  addable: _addable = true,
  unit: _unit = "个号",
  onChanged: _onChanged,
}: {
  /** 页面已经拉着的网关状态。每张卡各拉一份太贵，所以由页面传进来。 */
  status: GatewayStatus | null;
  platform: string;
  platformLabel: string;
  accountId: string;
  addable?: boolean;
  unit?: string;
  onChanged?: () => void | Promise<void>;
}) {
  if (!status) return null;
  const mine = channelsOfAccount(status, platform, accountId);
  if (mine.length === 0) return null;

  return (
    <span className="acct-chips" aria-label="所在通道">
      {mine.map((c) => {
        const live = isCurrentIn(c, accountId);
        return (
          <span key={c.id} className="use-chip" title={live ? `网关正在「${c.label}」里用它（${c.id}/）` : `在「${c.label}」通道里（${c.id}/）`}>
            {live ? <i className="use-chip-dot" aria-hidden /> : <Icon name="channels" size={10} />}
            <span className="truncate">{c.label}</span>
          </span>
        );
      })}
    </span>
  );
}

/** 添加弹窗里那一行的取值：勾没勾、放进哪条（通道 id 或 `NEW_CHANNEL`）。 */
export interface ChannelPick {
  on: boolean;
  target: string;
}

/**
 * 「同时放入通道」那一行。勾选框 + 一个通道下拉，下拉的最后一项是「自动新建」。
 *
 * 由弹窗持有取值（`useState<ChannelPick>`，初值用 `initialChannelPick`），号加好之后由弹窗
 * （或页面）拿着新号的 id 调 `placeAndToast`。勾选状态记在本地（`saveAutoPlace`）。
 */
export function ChannelPickRow({
  status,
  platform,
  platformLabel,
  value,
  onChange,
  unit = "个号",
  disabled,
}: {
  status: GatewayStatus | null;
  platform: string;
  platformLabel: string;
  value: ChannelPick;
  onChange: (next: ChannelPick) => void;
  unit?: string;
  disabled?: boolean;
}) {
  const options = placementOptions(status, platform, platformLabel, unit);
  const target = options.some((o) => o.value === value.target) ? value.target : (options[0]?.value ?? NEW_CHANNEL);
  return (
    <div className={`chn-pick${value.on ? "" : " is-off"}`}>
      <label className="chn-pick-check">
        <input
          type="checkbox"
          className="tick"
          checked={value.on}
          disabled={disabled}
          onChange={(e) => onChange({ on: e.target.checked, target })}
        />
        <span>同时放入通道</span>
      </label>
      <Select
        value={target}
        options={options.map((o) => ({ value: o.value, label: o.label, meta: o.meta }))}
        onChange={(v) => onChange({ on: true, target: v })}
        label="放进哪条通道"
        size="sm"
        disabled={disabled || !value.on}
        popWidth={260}
      />
      <span className="chn-pick-hint">
        {value.on
          ? target === NEW_CHANNEL
            ? `加好后新建一条 ${platformLabel} 通道，网关就能用它`
            : "加好后网关就能用它"
          : "只进账号库，网关先不用它"}
      </span>
    </div>
  );
}

/** 弹窗打开时的初值：勾选照上次的习惯，通道默认这个平台排在最前的那条（没有就自动新建）。 */
export function initialChannelPick(status: GatewayStatus | null, platform: string, on: boolean): ChannelPick {
  return { on, target: channelsOfPlatform(status, platform)[0]?.id ?? NEW_CHANNEL };
}
