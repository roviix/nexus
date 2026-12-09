/**
 * 轻量平台账号详情抽屉（豆包工作 / WorkBuddy / Copilot / Trae / Tabbit / Quick / Kimi / MiniMax / StepCode / 美团妙手 / Gemini Web）。
 *
 * 与 `DeviceDrawer` / `ChatGptDrawer` / `AccountDrawer` 共用同一套标题区、通道放置区、用量进度条、
 * 信息键值与页脚启停/两步删除，把卡片上多余的「暂停 / 删除 / 签到」按钮全部收敛进抽屉。
 */
import { useState, type ReactNode } from "react";
import type { GatewayStatus } from "../../ipc/types";
import { Banner, CopyButton, Drawer, Health, Icon, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { agoText, DrawerChannels, DrawerFoot, DrawerSection } from "./ChatGptProviderParts";
import { DrawerMeters, DrawerRow, type MeterRow } from "./DeviceDrawer";
import type { GatewayQuotaRow } from "./GatewayCard";
import "./acct-chatgpt-provider.css";

export interface SimpleDrawerField {
  label: string;
  value: string;
  copy?: string;
  mono?: boolean;
  tone?: "bad";
  faint?: boolean;
}

export interface SimpleDrawerAction {
  label: string;
  icon?: string;
  busy?: boolean;
  disabled?: boolean;
  title?: string;
  onClick: () => void | Promise<void>;
}

export function SimpleAccountDrawer({
  status,
  platform,
  platformLabel,
  accountId,
  title,
  logo,
  plan,
  planClass,
  badges,
  enabled,
  usable,
  problem,
  createdAt,
  lastCheckedAt,
  source,
  quotaRows,
  quotaEmptyHint,
  fields,
  reloginLabel = "重新登录",
  refreshing = false,
  onClose,
  onRefresh,
  onRelogin,
  extraAction,
  onToggle,
  onRemove,
  onStatusChanged,
  deleteWarning,
}: {
  status: GatewayStatus | null;
  platform: string;
  platformLabel: string;
  accountId: string;
  title: string;
  logo: ReactNode;
  plan?: string | null;
  planClass?: string;
  badges?: ReactNode;
  enabled: boolean;
  usable: boolean;
  problem?: string | null;
  createdAt?: string | null;
  lastCheckedAt?: string | null;
  source?: string | null;
  quotaRows?: GatewayQuotaRow[];
  quotaEmptyHint?: string;
  fields?: SimpleDrawerField[];
  reloginLabel?: string;
  refreshing?: boolean;
  onClose: () => void;
  onRefresh?: () => void | Promise<void>;
  onRelogin?: () => void;
  extraAction?: SimpleDrawerAction | null;
  onToggle: (next: boolean) => Promise<void>;
  onRemove: () => Promise<void>;
  onStatusChanged: () => void | Promise<void>;
  deleteWarning?: string;
}) {
  const [masked] = useEmailMask();
  const [busyRefresh, setBusyRefresh] = useState(false);
  const shown = shownEmail(title, masked);
  const isRefreshing = refreshing || busyRefresh;

  const meterRows: MeterRow[] = (quotaRows ?? []).map((r) => ({
    key: r.key,
    label: r.label,
    detail: r.note || r.resetText || null,
    percent: r.percent,
    hint: r.hint,
  }));

  const worst = meterRows.reduce<number | null>((acc, r) => {
    if (r.percent == null) return acc;
    return acc == null ? r.percent : Math.max(acc, r.percent);
  }, null);

  const health: { label: string; tone: "warn" | "bad" } | null = !usable
    ? { label: reloginLabel, tone: "warn" }
    : worst != null && worst >= 100
      ? { label: "额度用尽", tone: "bad" }
      : null;

  async function runRefresh() {
    if (!onRefresh || isRefreshing) return;
    setBusyRefresh(true);
    try {
      await onRefresh();
    } finally {
      setBusyRefresh(false);
    }
  }

  const hasActions = Boolean((usable && onRefresh) || onRelogin || (usable && extraAction));

  const head = (
    <div className="dr-id">
      <div className="dr-title">
        <span className="dr-logo" aria-hidden>
          {logo}
        </span>
        <span className="dr-email selectable truncate" title={shown}>
          {shown}
        </span>
        <CopyButton value={title} icon label="复制账号" />
      </div>
      <div className="dr-badges">
        {plan ? <span className={planClass ?? "plan"}>{plan}</span> : null}
        {badges}
        <span className="dr-meta">
          {health ? <Health tone={health.tone}>{health.label}</Health> : null}
          {!enabled ? <span>已暂停</span> : null}
          {lastCheckedAt ? <span>{agoText(lastCheckedAt)}更新</span> : null}
        </span>
      </div>
      {hasActions ? (
        <div className="dr-actions">
          {usable && onRefresh ? (
            <button
              type="button"
              className="btn btn-sm btn-icon btn-soft"
              data-tip={isRefreshing ? "刷新中…" : "刷新用量"}
              aria-label="刷新用量"
              disabled={isRefreshing}
              onClick={() => void runRefresh()}
            >
              <Icon name="refresh" size={14} className={isRefreshing ? "is-spinning" : undefined} />
            </button>
          ) : null}
          {onRelogin ? (
            <button type="button" className="btn btn-sm btn-soft" onClick={onRelogin}>
              <Icon name="external" size={13} />
              {usable ? reloginLabel : "去授权"}
            </button>
          ) : null}
          {usable && extraAction ? (
            <button
              type="button"
              className="btn btn-sm btn-soft dr-cta"
              disabled={extraAction.disabled || extraAction.busy}
              title={extraAction.title}
              onClick={() => void extraAction.onClick()}
            >
              {extraAction.busy ? <Spinner /> : extraAction.icon ? <Icon name={extraAction.icon} size={13} /> : null}
              {extraAction.label}
            </button>
          ) : null}
        </div>
      ) : null}
    </div>
  );

  const foot = (
    <DrawerFoot
      meta={
        <>
          {createdAt ? `${agoText(createdAt)}添加` : platformLabel}
          {source ? (
            <>
              <span className="dr-foot-sep">·</span>
              {source}
            </>
          ) : null}
        </>
      }
      enabled={enabled}
      onToggle={onToggle}
      deleteWarning={deleteWarning ?? `会连同此 ${platformLabel} 账号的本地凭证一起删除，不可恢复。`}
      onDelete={async () => {
        await onRemove();
        onClose();
      }}
    />
  );

  return (
    <Drawer label={`账号详情 ${shown}`} onClose={onClose} head={head} footer={foot}>
      <div className="dr-body">
        {!usable && problem ? (
          <Banner tone="warn" title="登录状态已失效" hint={problem} />
        ) : usable && problem ? (
          <Banner tone="warn" title="最近一次操作提示" hint={problem} />
        ) : null}

        <div className="dr-well">
          <DrawerChannels
            status={status}
            platform={platform}
            platformLabel={platformLabel}
            accountId={accountId}
            enabled={enabled}
            addable={enabled && usable}
            onChanged={onStatusChanged}
          />
        </div>

        <div className="cgp-pane">
          {meterRows.length > 0 ? (
            <DrawerSection title="额度与用量" aside={lastCheckedAt ? `${agoText(lastCheckedAt)}更新` : undefined}>
              <DrawerMeters rows={meterRows} />
            </DrawerSection>
          ) : quotaEmptyHint ? (
            <DrawerSection title="额度与用量">
              <div className="cgp-line">
                <span className="cgp-none">{quotaEmptyHint}</span>
                {usable && onRefresh ? (
                  <button type="button" className="btn btn-sm" disabled={isRefreshing} onClick={() => void runRefresh()}>
                    {isRefreshing ? <Spinner /> : <Icon name="refresh" size={12} />}
                    查一次
                  </button>
                ) : null}
              </div>
            </DrawerSection>
          ) : null}

          {fields && fields.length > 0 ? (
            <DrawerSection title="账号信息">
              <div className="kv">
                {fields.map((f) => (
                  <DrawerRow
                    key={f.label}
                    label={f.label}
                    value={f.value}
                    copy={f.copy}
                    mono={f.mono}
                    tone={f.tone}
                    faint={f.faint}
                  />
                ))}
              </div>
            </DrawerSection>
          ) : null}
        </div>
      </div>
    </Drawer>
  );
}
