/**
 * 账号页每个平台共用的工具栏。
 *
 * 与顶栏合一：平台切换在左，搜索、状态与条件筛选（统一收进「筛选」浮层）、刷新、更多（⋯）与「添加账号」
 * 直接落进同一条顶栏右侧，彻底消除双层页签堆叠。多选操作条与批量查找结果仅在激活时贴在顶栏下方出现。
 */
import { createContext, Fragment, useContext, useEffect, useRef, useState, type ClipboardEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Icon } from "../../ui/primitives";
import { MenuList, Popover, type MenuItem } from "./Popover";
import "./accounts.css";

export type { MenuItem } from "./Popover";

export interface AccountsHeaderSlot {
  host: HTMLDivElement | null;
  globalMore: MenuItem[];
  setClaimed: (claimed: boolean) => void;
}

export const AccountsHeaderContext = createContext<AccountsHeaderSlot | null>(null);

export interface StatusPillItem<T extends string> {
  value: T;
  label: string;
  count: number;
  /** 状态点的档，画成 `status-dot is-${dot}`（`long_lived` 绿、`logged_out` 琥珀、`dead` 红 …）。「全部」不带点。 */
  dot?: string;
  icon?: string;
  /** 在它前面画一道分隔线：「已归档」和可用性那几档不是同一个维度。 */
  sep?: boolean;
  title?: string;
}

/** 状态胶囊（保留导出供独立局部场景复用）。 */
export function StatusPills<T extends string>({
  value,
  items,
  onChange,
  label = "按状态筛选",
}: {
  value: T;
  items: StatusPillItem<T>[];
  onChange: (v: T) => void;
  label?: string;
}) {
  return (
    <div className="status-pills" role="radiogroup" aria-label={label}>
      {items.map((it) => {
        const on = it.value === value;
        return (
          <Fragment key={it.value}>
            {it.sep ? <i className="status-pill-sep" aria-hidden /> : null}
            <button
              type="button"
              role="radio"
              aria-checked={on}
              tabIndex={on ? 0 : -1}
              className={`status-pill${on ? " is-active" : ""}`}
              title={it.title}
              onClick={() => onChange(it.value)}
            >
              {it.dot ? <i className={`status-dot is-${it.dot}`} /> : null}
              {it.icon ? <Icon name={it.icon} size={12} /> : null}
              <span>{it.label}</span>
              <span className="pill-n">{it.count}</span>
            </button>
          </Fragment>
        );
      })}
    </div>
  );
}

/** 「筛选」面板里的一行：左边一个词，右边一个控件。 */
export function FilterRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="acct-filter-row">
      <span className="acct-filter-k">{label}</span>
      <div className="acct-filter-v">{children}</div>
    </div>
  );
}

export interface ToolbarSearch {
  value: string;
  onChange: (v: string) => void;
  placeholder?: string;
  onPaste?: (e: ClipboardEvent<HTMLInputElement>) => void;
  /** 换掉输入框本身（Cursor 的「批量查找中」那枚标签）。 */
  replace?: ReactNode;
}

export interface ToolbarFilter {
  /** 生效中的筛子个数（排序不算）。大于 0 时键上带一个数。 */
  active: number;
  children: ReactNode;
  /** 「清除筛选」。不给就不显示。 */
  onClear?: () => void;
  /** 面板底部右侧的附加动作（Cursor 的「存为视图」）。 */
  footer?: ReactNode | ((close: () => void) => ReactNode);
  /** 键上的字。默认「筛选」。 */
  label?: string;
}

export function AccountsToolbar<T extends string>({
  status,
  search,
  filter,
  select,
  refresh,
  more,
  add,
  children,
}: {
  status?: { value: T; items: StatusPillItem<T>[]; onChange: (v: T) => void; label?: string };
  search?: ToolbarSearch;
  filter?: ToolbarFilter;
  /** 多选开关。收进「更多」菜单，选中态下操作条直接在列表上方展开。 */
  select?: { on: boolean; onToggle: () => void; disabled?: boolean };
  /** 刷新用量。 */
  refresh?: { busy: boolean; onClick: () => void; label?: string; disabled?: boolean };
  /** 「更多」菜单。 */
  more?: MenuItem[];
  /** 这一页唯一的主键。 */
  add?: { label?: string; onClick: () => void; disabled?: boolean };
  /** 工具栏下方紧贴着的一行（批量查找结果、多选操作条）。 */
  children?: ReactNode;
}) {
  const slot = useContext(AccountsHeaderContext);
  const filterKey = useRef<HTMLButtonElement | null>(null);
  const moreKey = useRef<HTMLButtonElement | null>(null);
  const [filterOpen, setFilterOpen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);

  useEffect(() => {
    if (!slot) return;
    slot.setClaimed(true);
    return () => slot.setClaimed(false);
  }, [slot]);

  const hasStatus = Boolean(status && status.items.length > 0);
  const hasFilter = Boolean(filter);
  const statusChanged = Boolean(status && status.value !== "all");
  const activeStatus = statusChanged ? status?.items.find((i) => i.value === status.value) : null;
  const facetCount = filter?.active ?? 0;
  const totalFilterCount = (statusChanged ? 1 : 0) + facetCount;

  const combinedMore: MenuItem[] = [];
  if (select && !select.disabled) {
    combinedMore.push({
      label: select.on ? "退出批量选择" : "批量选择",
      icon: "check",
      onSelect: select.onToggle,
    });
  }
  if (more?.length) {
    combinedMore.push(
      ...more.map((item, idx) => (idx === 0 && combinedMore.length > 0 ? { ...item, sep: true } : item)),
    );
  }
  if (slot?.globalMore.length) {
    combinedMore.push(
      ...slot.globalMore.map((item, idx) => (idx === 0 && combinedMore.length > 0 ? { ...item, sep: true } : item)),
    );
  }

  const tools = (
    <>
      {search ? (
        search.replace ?? (
          <label className="ti-search top-rail-search acct-bar-search">
            <Icon name="search" size={13} />
            <input
              value={search.value}
              onChange={(e) => search.onChange(e.target.value)}
              onPaste={search.onPaste}
              onKeyDown={(e) => {
                if (e.key === "Escape" && search.value) {
                  e.preventDefault();
                  search.onChange("");
                }
              }}
              placeholder={search.placeholder ?? "搜索"}
              spellCheck={false}
              aria-label={search.placeholder ?? "搜索账号"}
            />
            {search.value ? (
              <button type="button" className="ti-search-x" onClick={() => search.onChange("")} aria-label="清空搜索">
                <Icon name="close" size={11} />
              </button>
            ) : null}
          </label>
        )
      ) : null}

      {hasStatus || hasFilter ? (
        <>
          <button
            ref={filterKey}
            type="button"
            className={`ti-key acct-bar-filter${totalFilterCount > 0 ? " is-filtered" : ""}`}
            aria-haspopup="dialog"
            aria-expanded={filterOpen}
            onClick={() => setFilterOpen((v) => !v)}
          >
            {activeStatus ? (
              <>
                {activeStatus.dot ? <i className={`status-dot is-${activeStatus.dot}`} /> : null}
                {activeStatus.icon ? <Icon name={activeStatus.icon} size={12} /> : null}
                <span>{activeStatus.label}</span>
                <span className="ti-tab-n">{activeStatus.count}</span>
                {facetCount > 0 ? <span className="acct-bar-n">+{facetCount}</span> : null}
              </>
            ) : (
              <>
                <Icon name="filter" size={13} />
                <span>筛选</span>
                {facetCount > 0 ? <span className="acct-bar-n">{facetCount}</span> : null}
              </>
            )}
          </button>
          <Popover
            anchor={filterKey}
            open={filterOpen}
            onClose={() => setFilterOpen(false)}
            label={filter?.label ?? "状态与筛选"}
            width={hasFilter ? 308 : 228}
          >
            {status ? (
              <div className="acct-status-pop" role="radiogroup" aria-label={status.label ?? "按状态筛选"}>
                {hasFilter ? <div className="acct-status-cap">状态</div> : null}
                <div className="acct-status-list">
                  {status.items.map((it) => {
                    const on = it.value === status.value;
                    return (
                      <Fragment key={it.value}>
                        {it.sep ? <div className="rail-pop-sep" /> : null}
                        <button
                          type="button"
                          role="radio"
                          aria-checked={on}
                          title={it.title}
                          className={`rail-pop-opt${on ? " is-on" : ""}`}
                          onClick={() => {
                            status.onChange(it.value);
                            if (!hasFilter) setFilterOpen(false);
                          }}
                        >
                          <span className="rail-pop-ico">
                            {it.dot ? (
                              <i className={`status-dot is-${it.dot}`} />
                            ) : it.icon ? (
                              <Icon name={it.icon} size={13} />
                            ) : (
                              <i className="status-dot is-all" />
                            )}
                          </span>
                          <span className="rail-pop-name truncate">{it.label}</span>
                          <span className="rail-pop-meta">{it.count}</span>
                          {on ? <Icon name="check" size={12} className="sel-check" /> : null}
                        </button>
                      </Fragment>
                    );
                  })}
                </div>
              </div>
            ) : null}

            {filter ? (
              <>
                {status ? <div className="acct-filter-div" /> : null}
                <div className="acct-filter">{filter.children}</div>
              </>
            ) : null}

            {filter?.onClear || filter?.footer || (statusChanged && hasFilter) ? (
              <div className="acct-filter-foot">
                {filter?.onClear || statusChanged ? (
                  <button
                    type="button"
                    className="ti-key is-sm is-quiet"
                    disabled={totalFilterCount === 0}
                    onClick={() => {
                      if (statusChanged && status) status.onChange("all" as T);
                      filter?.onClear?.();
                    }}
                  >
                    重置
                  </button>
                ) : null}
                <span className="grow" />
                {typeof filter?.footer === "function" ? filter.footer(() => setFilterOpen(false)) : filter?.footer}
              </div>
            ) : null}
          </Popover>
        </>
      ) : null}

      {refresh ? (
        <button
          type="button"
          className="ti-key is-icon"
          disabled={refresh.disabled || refresh.busy}
          data-tip={refresh.busy ? "刷新中…" : (refresh.label ?? "刷新用量")}
          aria-label={refresh.label ?? "刷新用量"}
          onClick={refresh.onClick}
        >
          <Icon name="refresh" size={14} className={refresh.busy ? "is-spinning" : undefined} />
        </button>
      ) : null}

      {combinedMore.length > 0 ? (
        <>
          <button
            ref={moreKey}
            type="button"
            className="ti-key is-icon"
            aria-haspopup="menu"
            aria-expanded={moreOpen}
            aria-label="更多操作"
            data-tip={moreOpen ? undefined : "更多"}
            onClick={() => setMoreOpen((v) => !v)}
          >
            <Icon name="more" size={15} />
          </button>
          <Popover anchor={moreKey} open={moreOpen} onClose={() => setMoreOpen(false)} label="更多操作" role="menu" width={236}>
            <MenuList items={combinedMore} onClose={() => setMoreOpen(false)} />
          </Popover>
        </>
      ) : null}

      {add ? (
        <button type="button" className="ti-key is-ink acct-bar-add" disabled={add.disabled} onClick={add.onClick}>
          <Icon name="plus" size={14} />
          {add.label ?? "添加账号"}
        </button>
      ) : null}
    </>
  );

  if (slot?.host) {
    return (
      <>
        {createPortal(tools, slot.host)}
        {children ? <div className="acct-subbar">{children}</div> : null}
      </>
    );
  }

  return (
    <div className="acct-bar-wrap">
      <div className="acct-bar" role="toolbar" aria-label="账号工具栏">
        <div className="acct-bar-tools">{tools}</div>
      </div>
      {children}
    </div>
  );
}
