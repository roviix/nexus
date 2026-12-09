/**
 * 全量官方模型定价库与解析器（与 Rust `nexus-gateway::pricing` 共用同一份 JSON 真源）。
 *
 * 三层保底：
 * 1. 桌面端启动时自动从 Rust 侧接收云端热更（`https://nexus.roviix.com/v1/catalog/pricing.json`）或本地持久化缓存；
 * 2. 无云端覆盖或离线预览时，直接回退到编译内置的 `pricing-curated.json` + `pricing-catalog.json`；
 * 3. 仍未收录的模型标 `estimated: true`（界面显示 `≈`），不冒充官方单价。
 */
import type { Modality } from "../ipc/models";
import catalogData from "./pricing-catalog.json";
import curatedData from "./pricing-curated.json";

export type BillingMode = "token" | "per_request" | "image" | "video";

export interface PriceCard {
  id: string;
  mode: BillingMode;
  inputUsdPerMtok?: number;
  outputUsdPerMtok?: number;
  cacheReadUsdPerMtok?: number;
  cacheWriteUsdPerMtok?: number;
  usdPerImage?: Record<string, number>;
  usdPerSecond?: Record<string, number>;
  usdPerRequest?: number;
  estimated?: boolean;
}

/** Rust `pricing::PricingSnapshot` 的前端映射。 */
export interface PricingSnapshot {
  schemaVersion: number;
  generatedAt: string;
  source: "remote" | "cache" | "builtin" | string;
  etag?: string | null;
  fetchedAtMs?: number | null;
  curatedCount: number;
  catalogCount: number;
  curated?: PriceCard[] | null;
  cards?: Record<string, PriceCard> | null;
}

export interface PricingSyncOutcome {
  status: "updated" | "not_modified" | "skipped_fresh" | "failed" | string;
  error?: string | null;
  snapshot: PricingSnapshot;
}

export const FALLBACK_PRICE: PriceCard = {
  id: "*",
  mode: "token",
  inputUsdPerMtok: 1.25,
  outputUsdPerMtok: 10,
  cacheReadUsdPerMtok: 0.3,
  cacheWriteUsdPerMtok: 1.25,
  estimated: true,
};

/** 出图模型查不到单价时的估算（按张）。 */
export const FALLBACK_IMAGE_PRICE: PriceCard = {
  id: "*",
  mode: "image",
  usdPerImage: { default: 0.04 },
  estimated: true,
};

/** 视频模型查不到单价：没有可信的默认费率，不编一个，界面写「—」。 */
const UNPRICED_VIDEO: PriceCard = { id: "*", mode: "video" };

export const CURATED_PRICES: PriceCard[] = (curatedData as unknown as { curated: PriceCard[] }).curated || [];

/** 剥除通道前缀与路由命名空间（如 `cursor/`, `chatgpt/`, `test01/`, `mesh/`）。 */
export function stripChannelPrefix(modelId: string): string {
  const slash = modelId.indexOf("/");
  return slash >= 0 ? modelId.slice(slash + 1) : modelId;
}

/** 剥除档位与变体后缀（如 `-thinking-max-fast`, `-effort-high`, `-preview`, `-1m`, `-20251101`）。 */
export function stripTierSuffix(modelId: string): string {
  return modelId
    .replace(/-202\d{5}$/, "")
    .replace(/-effort-(?:max|xhigh|high|medium|low)$/, "")
    .replace(/-thinking-max-fast$/, "")
    .replace(/-thinking-max$/, "")
    .replace(/-thinking-high$/, "")
    .replace(/-thinking$/, "")
    .replace(/-max-fast$/, "")
    .replace(/-xhigh$/, "")
    .replace(/-tiered$/, "")
    .replace(/-preview$/, "")
    .replace(/-latest$/, "")
    .replace(/-1m$/, "")
    .replace(/-high$/, "")
    .replace(/-medium$/, "")
    .replace(/-low$/, "")
    .replace(/-fast$/, "");
}

/** 统一把小数点转横杠，避免 `claude-sonnet-4.6` / `claude-sonnet-4-6` 因标点差异漏匹配。 */
function normalizeModelKey(id: string): string {
  return id.toLowerCase().trim().replace(/\./g, "-");
}

/** 前缀匹配时要求落在完整边界上，避免 `glm-4` 误命中 `glm-40`。 */
function matchesPrefixBoundary(candidate: string, prefix: string): boolean {
  if (!candidate.startsWith(prefix)) return false;
  if (candidate.length === prefix.length) return true;
  const next = candidate[prefix.length];
  return next === "-" || next === "." || next === ":" || next === "_";
}

function buildBareMap(rawCards: Record<string, PriceCard>): Map<string, PriceCard> {
  const map = new Map<string, PriceCard>();
  for (const [key, card] of Object.entries(rawCards)) {
    const slash = key.lastIndexOf("/");
    const bare = (slash >= 0 ? key.slice(slash + 1) : key).toLowerCase().trim();
    if (!bare) continue;
    if (!map.has(bare)) {
      const pc = { ...card };
      if (pc.mode === "token" && pc.inputUsdPerMtok !== undefined) {
        if (pc.cacheReadUsdPerMtok === undefined) {
          pc.cacheReadUsdPerMtok = Number((pc.inputUsdPerMtok * 0.1).toFixed(4));
        }
        if (pc.cacheWriteUsdPerMtok === undefined) {
          pc.cacheWriteUsdPerMtok = pc.inputUsdPerMtok;
        }
      }
      map.set(bare, pc);
    }
  }
  return map;
}

const builtinCards = (catalogData as unknown as { cards: Record<string, PriceCard> }).cards || {};
const builtinBareMap = buildBareMap(builtinCards);

let activeCurated: PriceCard[] = CURATED_PRICES;
let activeBareMap: Map<string, PriceCard> = builtinBareMap;
let activeMeta: { generatedAt: string; source: string; fetchedAtMs: number | null } = {
  generatedAt: (curatedData as { updatedAt?: string }).updatedAt || (catalogData as { generatedAt?: string }).generatedAt || "",
  source: "builtin",
  fetchedAtMs: null,
};

/** 接收 Rust 侧同步好的云端/缓存价目快照，热替换前端解析索引。 */
export function applyPricingSnapshot(snapshot: PricingSnapshot | null | undefined): void {
  if (!snapshot) return;
  if (Array.isArray(snapshot.curated) && snapshot.curated.length > 0) {
    activeCurated = snapshot.curated;
  } else {
    activeCurated = CURATED_PRICES;
  }
  if (snapshot.cards && Object.keys(snapshot.cards).length > 0) {
    activeBareMap = buildBareMap(snapshot.cards);
  } else {
    activeBareMap = builtinBareMap;
  }
  activeMeta = {
    generatedAt: snapshot.generatedAt || activeMeta.generatedAt,
    source: snapshot.source || "builtin",
    fetchedAtMs: snapshot.fetchedAtMs ?? null,
  };
}

/** 读取当前生效价目的来源与更新日期（供界面悬浮提示展示）。 */
export function getPricingMeta(): { generatedAt: string; source: string; fetchedAtMs: number | null } {
  return activeMeta;
}

function lookupPrice(modelId: string): PriceCard | null {
  if (!modelId) return null;
  const raw = stripChannelPrefix(modelId).toLowerCase().trim();
  if (!raw) return null;

  const normRaw = normalizeModelKey(raw);
  const withoutTier = stripTierSuffix(raw);
  const normWithoutTier = normalizeModelKey(withoutTier);

  // 1. 精选表精确匹配（兼容 `.` 与 `-`）
  for (const c of activeCurated) {
    const cid = normalizeModelKey(c.id);
    if (cid === normRaw) return c;
  }

  // 2. 剥除档位后缀后再精确匹配
  if (normWithoutTier !== normRaw) {
    for (const c of activeCurated) {
      const cid = normalizeModelKey(c.id);
      if (cid === normWithoutTier) return c;
    }
  }

  // 3. 最长边界前缀匹配精选表
  let bestCurated: PriceCard | undefined;
  let bestLen = -1;
  for (const c of activeCurated) {
    const cid = normalizeModelKey(c.id);
    if (cid === "*") continue;
    if (matchesPrefixBoundary(normRaw, cid) || matchesPrefixBoundary(normWithoutTier, cid)) {
      if (cid.length > bestLen) {
        bestCurated = c;
        bestLen = cid.length;
      }
    }
  }
  if (bestCurated) return bestCurated;

  // 4. LiteLLM 全量表精确匹配
  const bareHit =
    activeBareMap.get(raw) ||
    activeBareMap.get(withoutTier) ||
    activeBareMap.get(normRaw) ||
    activeBareMap.get(normWithoutTier);
  if (bareHit) return bareHit;

  // 5. LiteLLM 最长边界前缀匹配
  let bestLite: PriceCard | undefined;
  let bestLiteLen = -1;
  for (const [bare, card] of activeBareMap) {
    const normBare = normalizeModelKey(bare);
    if (
      matchesPrefixBoundary(raw, bare) ||
      matchesPrefixBoundary(normRaw, normBare) ||
      matchesPrefixBoundary(normWithoutTier, normBare)
    ) {
      if (normBare.length > bestLiteLen) {
        bestLite = card;
        bestLiteLen = normBare.length;
      }
    }
  }
  if (bestLite) return bestLite;

  return null;
}

/**
 * 解析任意模型 ID 的官方定价；查不到就给兜底估算（`estimated: true`）。
 */
export function resolveModelPrice(modelId: string, modality?: Modality): PriceCard {
  const hit = lookupPrice(modelId);
  if (modality === "image") return hit?.mode === "image" ? hit : FALLBACK_IMAGE_PRICE;
  if (modality === "video") return hit?.mode === "video" ? hit : UNPRICED_VIDEO;
  if (modality === "chat") return hit && (hit.mode === "token" || hit.mode === "per_request") ? hit : FALLBACK_PRICE;
  return hit ?? FALLBACK_PRICE;
}

/** 格式化美元价格数字，确保精致工整。 */
export function formatPrice(n: number | undefined): string {
  if (n === undefined || !Number.isFinite(n)) return "0.00";
  if (n >= 1) {
    return n.toFixed(2);
  }
  if (n >= 0.01) {
    const s = n.toFixed(3);
    return s.endsWith("0") ? n.toFixed(2) : s;
  }
  return n.toFixed(4).replace(/0+$/, "");
}
