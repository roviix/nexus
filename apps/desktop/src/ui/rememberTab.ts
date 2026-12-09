/**
 * 记住各页面最近一次停留在哪个页签，切走再回来（或重开应用）时自动回到原地。
 *
 * 写入失败（无痕模式、配额满、单测环境）一律静默忽略，不阻断页面交互。
 */

export function readRemembered<T extends string>(
  key: string,
  valid: (v: string) => v is T,
): T | null {
  try {
    if (typeof localStorage === "undefined") return null;
    const raw = localStorage.getItem(key);
    return raw !== null && valid(raw) ? raw : null;
  } catch {
    return null;
  }
}

export function writeRemembered(key: string, value: string): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(key, value);
  } catch {
    // 忽略存储不可用
  }
}
