#!/usr/bin/env node
/**
 * 从 LiteLLM 官方开源价目表拉取最新数据，更新本地内置兜底目录 `pricing-catalog.json`，
 * 并可选导出供 `https://nexus.roviix.com/v1/catalog/pricing.json` 托管的合并云端包。
 *
 * 用法：
 *   node scripts/update-pricing-catalog.mjs
 *   node scripts/update-pricing-catalog.mjs --bundle /tmp/pricing.json
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");
const CATALOG_PATH = path.join(ROOT, "apps/desktop/src/gateway/pricing-catalog.json");
const CURATED_PATH = path.join(ROOT, "apps/desktop/src/gateway/pricing-curated.json");
const LITELLM_URL =
  process.env.LITELLM_PRICING_URL ||
  "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

function roundUsd(v) {
  if (typeof v !== "number" || !Number.isFinite(v) || v < 0) return undefined;
  return Number(v.toFixed(6));
}

function toMtok(perToken) {
  if (typeof perToken !== "number" || !Number.isFinite(perToken) || perToken < 0) return undefined;
  return roundUsd(perToken * 1_000_000);
}

function convertEntry(id, raw) {
  if (!raw || typeof raw !== "object") return null;
  const mode = String(raw.mode || "").toLowerCase();

  if (mode === "image_generation") {
    const perImg =
      typeof raw.output_cost_per_image === "number"
        ? roundUsd(raw.output_cost_per_image)
        : typeof raw.input_cost_per_image === "number"
          ? roundUsd(raw.input_cost_per_image)
          : undefined;
    if (perImg === undefined || perImg <= 0) return null;
    return { id, mode: "image", usdPerImage: { default: perImg } };
  }

  if (mode === "video_generation") {
    const perSec =
      typeof raw.output_cost_per_second === "number"
        ? roundUsd(raw.output_cost_per_second)
        : typeof raw.cost_per_second === "number"
          ? roundUsd(raw.cost_per_second)
          : undefined;
    if (perSec === undefined || perSec <= 0) return null;
    return { id, mode: "video", usdPerSecond: { default: perSec } };
  }

  if (mode === "chat" || mode === "completion" || mode === "responses" || mode === "embedding" || mode === "") {
    const inp = toMtok(raw.input_cost_per_token);
    const out = toMtok(raw.output_cost_per_token);
    if (inp === undefined && out === undefined) return null;
    const card = {
      id,
      mode: "token",
      inputUsdPerMtok: inp ?? 0,
      outputUsdPerMtok: out ?? 0,
    };
    const cr = toMtok(raw.cache_read_input_token_cost);
    const cw = toMtok(raw.cache_creation_input_token_cost);
    if (cr !== undefined) card.cacheReadUsdPerMtok = cr;
    if (cw !== undefined) card.cacheWriteUsdPerMtok = cw;
    return card;
  }

  return null;
}

async function main() {
  const bundleIdx = process.argv.indexOf("--bundle");
  const bundleOut = bundleIdx >= 0 ? process.argv[bundleIdx + 1] : null;

  console.log(`Fetching ${LITELLM_URL} ...`);
  const res = await fetch(LITELLM_URL, { signal: AbortSignal.timeout(30_000) });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} fetching LiteLLM pricing`);
  }
  const raw = await res.json();
  const entries = Object.entries(raw).filter(([k]) => k !== "sample_spec");
  entries.sort(([a], [b]) => a.localeCompare(b));

  const cards = {};
  let converted = 0;
  let skipped = 0;
  for (const [key, val] of entries) {
    const card = convertEntry(key, val);
    if (card) {
      cards[key] = card;
      converted++;
    } else {
      skipped++;
    }
  }

  const today = new Date().toISOString().slice(0, 10);
  const catalog = {
    generatedAt: today,
    source: LITELLM_URL,
    stats: {
      total: entries.length,
      converted,
      skipped,
    },
    cards,
  };

  fs.writeFileSync(CATALOG_PATH, JSON.stringify(catalog) + "\n", "utf8");
  console.log(`Updated ${CATALOG_PATH}: ${converted} models converted (${skipped} skipped), generatedAt=${today}`);

  if (bundleOut) {
    const curated = JSON.parse(fs.readFileSync(CURATED_PATH, "utf8"));
    const bundle = {
      schemaVersion: 1,
      generatedAt: today,
      source: "nexus-cloud",
      curated: curated.curated || [],
      cards,
    };
    fs.writeFileSync(bundleOut, JSON.stringify(bundle) + "\n", "utf8");
    console.log(`Wrote remote pricing bundle to ${bundleOut} (${(fs.statSync(bundleOut).size / 1024).toFixed(1)} KB)`);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
