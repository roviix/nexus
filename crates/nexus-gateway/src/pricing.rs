//! 权威微美元（micro-USD，`1 USD = 1_000_000 micros`）模型计费引擎与三层价目解析器。
//!
//! ## 三层容灾与单源一致性
//! 1. **云端热更（`https://nexus.roviix.com/v1/catalog/pricing.json`）**：应用启动后按 12 小时 TTL
//!    静默检查一次（带 `If-None-Match` ETag 省流），也支持用户在「模型」页手动刷新；
//! 2. **本地持久化缓存（`nexus.db` 的 `gateway.pricing_cache`）**：校验通过的云端价目落库保存，
//!    离线或下次冷启动也能立刻生效；
//! 3. **编译内置保底**：嵌入与前端完全同一份 `pricing-curated.json` + `pricing-catalog.json`，
//!    前后端共用单一真源，任何网络故障都不影响展示、记账与子密钥扣费。

use nexus_store::{settings, Db};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 1 美元 = 1,000,000 微美元（micros）。
pub const MICROS_PER_USD: i64 = 1_000_000;
/// 默认倍率基点：`10_000 bps = 1.00x`。
pub const DEFAULT_MULTIPLIER_BPS: u32 = 10_000;
/// 云端价目默认地址（可通过环境变量 `NEXUS_PRICING_URL` 覆盖）。
pub const DEFAULT_REMOTE_PRICING_URL: &str = "https://nexus.roviix.com/v1/catalog/pricing.json";
/// 本地持久化缓存的 settings 键名。
pub const SETTING_PRICING_CACHE: &str = "gateway.pricing_cache";
/// 自动后台同步间隔：12 小时。
pub const REMOTE_SYNC_TTL_MS: i64 = 12 * 60 * 60 * 1000;
/// 云端价目响应体体积上限（8 MB），防止异常响应撑爆内存或数据库。
const MAX_REMOTE_BYTES: usize = 8 * 1024 * 1024;
/// 当前支持的云端价目协议版本号。
pub const PRICING_SCHEMA_VERSION: u32 = 1;

const RAW_CURATED_JSON: &str =
    include_str!("../../../apps/desktop/src/gateway/pricing-curated.json");
const RAW_CATALOG_JSON: &str =
    include_str!("../../../apps/desktop/src/gateway/pricing-catalog.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    Token,
    PerRequest,
    Image,
    Video,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LongContextTier {
    pub threshold_tokens: u64,
    #[serde(default)]
    pub input_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub output_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub cache_read_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub cache_write_usd_per_mtok: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceCard {
    pub id: String,
    pub mode: BillingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_usd_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_usd_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_usd_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_usd_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_image: Option<HashMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_second: Option<HashMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_request: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub long_context_tiers: Vec<LongContextTier>,
    /// 精选 JSON 里用简写标记 `>200k 2x` 阶梯，构建索引时自动展开到 `long_context_tiers`。
    #[serde(default, skip_serializing_if = "is_false")]
    pub long_context_200k_2x: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCuratedFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    curated: Vec<PriceCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCatalogFile {
    #[serde(default)]
    generated_at: String,
    #[serde(default)]
    cards: HashMap<String, PriceCard>,
}

/// 托管在 `nexus.roviix.com/v1/catalog/pricing.json` 的统一云端价目包。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePricingBundle {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub curated: Vec<PriceCard>,
    #[serde(default)]
    pub cards: HashMap<String, PriceCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedPricingRecord {
    etag: Option<String>,
    fetched_at_ms: i64,
    source_url: String,
    bundle: RemotePricingBundle,
}

/// 暴露给桌面端前端的当前生效价目快照。
///
/// 内置保底态时 `cards` 为 `None`（前端已内置同一份 `pricing-catalog.json`，省去 6,000+ 条重复 IPC 传输）；
/// 一旦命中云端热更或本地缓存，`curated` 与 `cards` 完整下发，保证模型页展示与网关计费 100% 一致。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingSnapshot {
    pub schema_version: u32,
    pub generated_at: String,
    /// `"remote"` | `"cache"` | `"builtin"`
    pub source: String,
    pub etag: Option<String>,
    pub fetched_at_ms: Option<i64>,
    pub curated_count: usize,
    pub catalog_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub curated: Option<Vec<PriceCard>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cards: Option<HashMap<String, PriceCard>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingSyncOutcome {
    /// `"updated"` | `"not_modified"` | `"skipped_fresh"` | `"failed"`
    pub status: String,
    pub error: Option<String>,
    pub snapshot: PricingSnapshot,
}

fn default_schema_version() -> u32 {
    PRICING_SCHEMA_VERSION
}

struct PricingIndex {
    generated_at: String,
    source: String,
    etag: Option<String>,
    fetched_at_ms: Option<i64>,
    curated: Vec<PriceCard>,
    raw_cards: Option<HashMap<String, PriceCard>>,
    by_exact: HashMap<String, PriceCard>,
    by_bare: HashMap<String, PriceCard>,
    /// 按归一化 bare 名长度降序排，做确定性的最长边界前缀匹配。
    bare_prefixes: Vec<(String, PriceCard)>,
}

fn expand_card(mut card: PriceCard) -> PriceCard {
    if card.mode == BillingMode::Token {
        if let Some(inp) = card.input_usd_per_mtok {
            if card.cache_read_usd_per_mtok.is_none() {
                card.cache_read_usd_per_mtok = Some((inp * 0.1 * 10_000.0).round() / 10_000.0);
            }
            if card.cache_write_usd_per_mtok.is_none() {
                card.cache_write_usd_per_mtok = Some(inp);
            }
        }
        if card.long_context_200k_2x && card.long_context_tiers.is_empty() {
            if let (Some(inp), Some(out)) = (card.input_usd_per_mtok, card.output_usd_per_mtok) {
                let cr = card.cache_read_usd_per_mtok.unwrap_or(inp * 0.1);
                let cw = card.cache_write_usd_per_mtok.unwrap_or(inp);
                card.long_context_tiers.push(LongContextTier {
                    threshold_tokens: 200_000,
                    input_usd_per_mtok: Some(inp * 2.0),
                    output_usd_per_mtok: Some(out * 2.0),
                    cache_read_usd_per_mtok: Some(cr * 2.0),
                    cache_write_usd_per_mtok: Some(cw * 2.0),
                });
            }
        }
    }
    card
}

fn build_index(
    curated_in: Vec<PriceCard>,
    cards_in: HashMap<String, PriceCard>,
    generated_at: String,
    source: String,
    etag: Option<String>,
    fetched_at_ms: Option<i64>,
    retain_raw_cards: bool,
) -> PricingIndex {
    let curated: Vec<PriceCard> = curated_in.into_iter().map(expand_card).collect();
    let raw_cards = if retain_raw_cards {
        Some(cards_in.clone())
    } else {
        None
    };

    // 按字典序排序再建索引，保证同名 bare 模型在任何平台上确定性地落到同一张卡。
    let mut keys: Vec<(String, PriceCard)> = cards_in.into_iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));

    let mut by_exact: HashMap<String, PriceCard> = HashMap::with_capacity(keys.len());
    let mut by_bare: HashMap<String, PriceCard> = HashMap::new();

    for (key, card) in keys {
        let card = expand_card(card);
        let lower_key = key.trim().to_ascii_lowercase();
        if !lower_key.is_empty() {
            by_exact
                .entry(lower_key.clone())
                .or_insert_with(|| card.clone());
        }
        let bare = match lower_key.rfind('/') {
            Some(pos) => lower_key[pos + 1..].trim(),
            None => lower_key.as_str(),
        };
        if !bare.is_empty() {
            let norm_bare = normalize_model_key(bare);
            by_bare
                .entry(bare.to_string())
                .or_insert_with(|| card.clone());
            if norm_bare != bare {
                by_bare.entry(norm_bare).or_insert(card);
            }
        }
    }

    let mut bare_prefixes: Vec<(String, PriceCard)> = by_bare
        .iter()
        .map(|(k, v)| (normalize_model_key(k), v.clone()))
        .collect();
    bare_prefixes.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    bare_prefixes.dedup_by(|a, b| a.0 == b.0);

    PricingIndex {
        generated_at,
        source,
        etag,
        fetched_at_ms,
        curated,
        raw_cards,
        by_exact,
        by_bare,
        bare_prefixes,
    }
}

fn build_builtin_index() -> PricingIndex {
    let curated_file: RawCuratedFile =
        serde_json::from_str(RAW_CURATED_JSON).unwrap_or(RawCuratedFile {
            schema_version: PRICING_SCHEMA_VERSION,
            updated_at: String::new(),
            curated: Vec::new(),
        });
    let catalog_file: RawCatalogFile =
        serde_json::from_str(RAW_CATALOG_JSON).unwrap_or(RawCatalogFile {
            generated_at: String::new(),
            cards: HashMap::new(),
        });
    let generated_at = if !curated_file.updated_at.is_empty()
        && curated_file.updated_at >= catalog_file.generated_at
    {
        curated_file.updated_at
    } else {
        catalog_file.generated_at
    };
    build_index(
        curated_file.curated,
        catalog_file.cards,
        generated_at,
        "builtin".to_string(),
        None,
        None,
        false,
    )
}

/// 构造内置全量云端包（供 `nexus-broker` 或离线导出脚本复用）。
pub fn built_in_bundle() -> RemotePricingBundle {
    let curated_file: RawCuratedFile =
        serde_json::from_str(RAW_CURATED_JSON).unwrap_or(RawCuratedFile {
            schema_version: PRICING_SCHEMA_VERSION,
            updated_at: String::new(),
            curated: Vec::new(),
        });
    let catalog_file: RawCatalogFile =
        serde_json::from_str(RAW_CATALOG_JSON).unwrap_or(RawCatalogFile {
            generated_at: String::new(),
            cards: HashMap::new(),
        });
    let generated_at = if !curated_file.updated_at.is_empty()
        && curated_file.updated_at >= catalog_file.generated_at
    {
        curated_file.updated_at
    } else {
        catalog_file.generated_at
    };
    RemotePricingBundle {
        schema_version: PRICING_SCHEMA_VERSION,
        generated_at,
        source: "nexus-builtin".to_string(),
        curated: curated_file.curated,
        cards: catalog_file.cards,
    }
}

static CATALOG: LazyLock<RwLock<Arc<PricingIndex>>> =
    LazyLock::new(|| RwLock::new(Arc::new(build_builtin_index())));

fn active_index() -> Arc<PricingIndex> {
    CATALOG.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn install_index(next: PricingIndex) {
    let mut guard = CATALOG.write().unwrap_or_else(|e| e.into_inner());
    *guard = Arc::new(next);
}

/// 校验云端或缓存价目包，避免损坏或空白配置覆盖有效价目表。
pub fn validate_bundle(bundle: &RemotePricingBundle) -> std::result::Result<(), String> {
    if bundle.schema_version != PRICING_SCHEMA_VERSION {
        return Err(format!(
            "不支持的价目协议版本：{}（期望 {}）",
            bundle.schema_version, PRICING_SCHEMA_VERSION
        ));
    }
    if bundle.curated.is_empty() && bundle.cards.is_empty() {
        return Err("价目包内容为空".to_string());
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 应用启动时调用：从 `nexus.db` 加载上一次校验通过的本地价目缓存；无缓存或缓存损坏时静默回退内置保底。
pub fn init_from_db(db: &Db) {
    let cached: Option<CachedPricingRecord> = settings::get_or(db, SETTING_PRICING_CACHE, None);
    let Some(record) = cached else {
        return;
    };
    if let Err(err) = validate_bundle(&record.bundle) {
        tracing::warn!(%err, "本地价目缓存校验未通过，已回退内置价目");
        return;
    }
    let idx = build_index(
        record.bundle.curated,
        record.bundle.cards,
        record.bundle.generated_at,
        "cache".to_string(),
        record.etag,
        Some(record.fetched_at_ms),
        true,
    );
    install_index(idx);
    tracing::info!("已从本地缓存加载模型价目表");
}

/// 当前生效价目的元信息与热更载荷（供桌面端前端对齐同一份价目）。
pub fn active_snapshot() -> PricingSnapshot {
    let idx = active_index();
    let is_overlay = idx.source != "builtin";
    PricingSnapshot {
        schema_version: PRICING_SCHEMA_VERSION,
        generated_at: idx.generated_at.clone(),
        source: idx.source.clone(),
        etag: idx.etag.clone(),
        fetched_at_ms: idx.fetched_at_ms,
        curated_count: idx.curated.len(),
        catalog_count: idx.by_exact.len(),
        curated: if is_overlay {
            Some(idx.curated.clone())
        } else {
            None
        },
        cards: if is_overlay {
            idx.raw_cards.clone()
        } else {
            None
        },
    }
}

/// 云端同步最新价目表（默认 `https://nexus.roviix.com/v1/catalog/pricing.json`）。
///
/// - `force = false` 时遵守 12 小时 TTL，避免频繁发起请求；
/// - 携带 `If-None-Match` ETag，未变化时直接收 `304 Not Modified`；
/// - 任何网络/超时/解析失败都静默保底，绝不清空现有缓存或内置表。
pub async fn sync_remote(db: &Db, proxy_url: Option<&str>, force: bool) -> PricingSyncOutcome {
    let url = std::env::var("NEXUS_PRICING_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_REMOTE_PRICING_URL.to_string());
    sync_remote_from_url(db, &url, proxy_url, force).await
}

pub async fn sync_remote_from_url(
    db: &Db,
    url: &str,
    proxy_url: Option<&str>,
    force: bool,
) -> PricingSyncOutcome {
    let cached: Option<CachedPricingRecord> = settings::get_or(db, SETTING_PRICING_CACHE, None);
    let now = now_ms();
    if !force {
        if let Some(ref rec) = cached {
            if now.saturating_sub(rec.fetched_at_ms) < REMOTE_SYNC_TTL_MS {
                return PricingSyncOutcome {
                    status: "skipped_fresh".to_string(),
                    error: None,
                    snapshot: active_snapshot(),
                };
            }
        }
    }

    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(format!("nexus-gateway/{}", env!("CARGO_PKG_VERSION")));
    if let Some(p) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(proxy) = reqwest::Proxy::all(p) {
            builder = builder.proxy(proxy);
        }
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(%err, "构建价目同步 HTTP 客户端失败");
            return PricingSyncOutcome {
                status: "failed".to_string(),
                error: Some(err.to_string()),
                snapshot: active_snapshot(),
            };
        }
    };

    let mut req = client.get(url);
    if let Some(etag) = cached.as_ref().and_then(|c| c.etag.as_deref()) {
        req = req.header(reqwest::header::IF_NONE_MATCH, etag);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            tracing::info!(%err, %url, "云端价目同步不可达，继续使用本地缓存/内置保底");
            return PricingSyncOutcome {
                status: "failed".to_string(),
                error: Some(err.to_string()),
                snapshot: active_snapshot(),
            };
        }
    };

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(mut rec) = cached {
            rec.fetched_at_ms = now;
            let _ = settings::set(db, SETTING_PRICING_CACHE, &rec);
            let idx = build_index(
                rec.bundle.curated,
                rec.bundle.cards,
                rec.bundle.generated_at,
                "remote".to_string(),
                rec.etag,
                Some(now),
                true,
            );
            install_index(idx);
        }
        return PricingSyncOutcome {
            status: "not_modified".to_string(),
            error: None,
            snapshot: active_snapshot(),
        };
    }

    if !resp.status().is_success() {
        let code = resp.status();
        tracing::info!(%code, %url, "云端价目返回非成功状态，继续使用保底价目");
        return PricingSyncOutcome {
            status: "failed".to_string(),
            error: Some(format!("HTTP {code}")),
            snapshot: active_snapshot(),
        };
    }

    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(%err, "读取云端价目响应失败");
            return PricingSyncOutcome {
                status: "failed".to_string(),
                error: Some(err.to_string()),
                snapshot: active_snapshot(),
            };
        }
    };
    if bytes.len() > MAX_REMOTE_BYTES {
        return PricingSyncOutcome {
            status: "failed".to_string(),
            error: Some("云端价目文件超过体积上限".to_string()),
            snapshot: active_snapshot(),
        };
    }

    let bundle: RemotePricingBundle = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(%err, "解析云端价目 JSON 失败");
            return PricingSyncOutcome {
                status: "failed".to_string(),
                error: Some(err.to_string()),
                snapshot: active_snapshot(),
            };
        }
    };
    if let Err(err) = validate_bundle(&bundle) {
        tracing::warn!(%err, "云端价目校验失败");
        return PricingSyncOutcome {
            status: "failed".to_string(),
            error: Some(err),
            snapshot: active_snapshot(),
        };
    }

    let record = CachedPricingRecord {
        etag: etag.clone(),
        fetched_at_ms: now,
        source_url: url.to_string(),
        bundle: bundle.clone(),
    };
    if let Err(err) = settings::set(db, SETTING_PRICING_CACHE, &record) {
        tracing::warn!(%err, "写入本地价目缓存失败");
    }

    let idx = build_index(
        bundle.curated,
        bundle.cards,
        bundle.generated_at,
        "remote".to_string(),
        etag,
        Some(now),
        true,
    );
    install_index(idx);
    tracing::info!(%url, "已更新云端模型价目表并写入本地缓存");

    PricingSyncOutcome {
        status: "updated".to_string(),
        error: None,
        snapshot: active_snapshot(),
    }
}

fn fallback_chat_card() -> PriceCard {
    PriceCard {
        id: "*".to_string(),
        mode: BillingMode::Token,
        input_usd_per_mtok: Some(1.25),
        output_usd_per_mtok: Some(10.0),
        cache_read_usd_per_mtok: Some(0.3),
        cache_write_usd_per_mtok: Some(1.25),
        usd_per_image: None,
        usd_per_second: None,
        usd_per_request: None,
        long_context_tiers: Vec::new(),
        long_context_200k_2x: false,
        estimated: true,
    }
}

fn fallback_image_card() -> PriceCard {
    let mut map = HashMap::new();
    map.insert("default".to_string(), 0.04);
    PriceCard {
        id: "*".to_string(),
        mode: BillingMode::Image,
        input_usd_per_mtok: None,
        output_usd_per_mtok: None,
        cache_read_usd_per_mtok: None,
        cache_write_usd_per_mtok: None,
        usd_per_image: Some(map),
        usd_per_second: None,
        usd_per_request: None,
        long_context_tiers: Vec::new(),
        long_context_200k_2x: false,
        estimated: true,
    }
}

fn fallback_video_card() -> PriceCard {
    let mut map = HashMap::new();
    map.insert("default".to_string(), 0.05);
    PriceCard {
        id: "*".to_string(),
        mode: BillingMode::Video,
        input_usd_per_mtok: None,
        output_usd_per_mtok: None,
        cache_read_usd_per_mtok: None,
        cache_write_usd_per_mtok: None,
        usd_per_image: None,
        usd_per_second: Some(map),
        usd_per_request: None,
        long_context_tiers: Vec::new(),
        long_context_200k_2x: false,
        estimated: true,
    }
}

/// 剥除通道前缀与 `[1m]` 上下文标记。
pub fn strip_channel_prefix(model: &str) -> String {
    let trimmed = model.trim();
    let without_ctx = if trimmed.to_ascii_lowercase().ends_with("[1m]") {
        trimmed[..trimmed.len() - 4].trim_end()
    } else {
        trimmed
    };
    match without_ctx.split_once('/') {
        Some((_, rest)) => rest.trim().to_ascii_lowercase(),
        None => without_ctx.to_ascii_lowercase(),
    }
}

/// 剥除日期、推理档位与变体后缀（与 `pricing.ts::stripTierSuffix` 保持完全一致）。
pub fn strip_tier_suffix(model: &str) -> &str {
    let mut s = model;
    // 剥除尾部 8 位日期戳（如 `-20251001`）
    if let Some(pos) = s.rfind('-') {
        let tail = &s[pos + 1..];
        if tail.len() == 8 && tail.starts_with("202") && tail.bytes().all(|b| b.is_ascii_digit()) {
            let head = &s[..pos];
            if !head.is_empty() {
                s = head;
            }
        }
    }
    for suffix in [
        "-effort-xhigh",
        "-effort-max",
        "-effort-high",
        "-effort-medium",
        "-effort-low",
        "-thinking-max-fast",
        "-thinking-max",
        "-thinking-high",
        "-thinking",
        "-max-fast",
        "-xhigh",
        "-tiered",
        "-preview",
        "-latest",
        "-1m",
        "-high",
        "-medium",
        "-low",
        "-fast",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            if !stripped.is_empty() {
                return stripped;
            }
        }
    }
    s
}

fn normalize_model_key(id: &str) -> String {
    id.trim().to_ascii_lowercase().replace('.', "-")
}

fn matches_prefix_boundary(candidate: &str, prefix: &str) -> bool {
    if !candidate.starts_with(prefix) {
        return false;
    }
    if candidate.len() == prefix.len() {
        return true;
    }
    matches!(
        candidate.as_bytes()[prefix.len()],
        b'-' | b'.' | b':' | b'_'
    )
}

fn lookup_price_in(idx: &PricingIndex, model: &str) -> Option<PriceCard> {
    let raw = strip_channel_prefix(model);
    if raw.is_empty() {
        return None;
    }
    let tail = raw.rsplit('/').next().unwrap_or(raw.as_str());
    let without_tier = strip_tier_suffix(&raw);
    let tail_without_tier = strip_tier_suffix(tail);

    let norm_raw = normalize_model_key(&raw);
    let norm_tail = normalize_model_key(tail);
    let norm_without_tier = normalize_model_key(without_tier);
    let norm_tail_without_tier = normalize_model_key(tail_without_tier);

    // 1. 精选表精确匹配（兼容 `.` 与 `-`）
    for candidate in [&norm_raw, &norm_tail] {
        if let Some(card) = idx
            .curated
            .iter()
            .find(|c| normalize_model_key(&c.id) == *candidate)
        {
            return Some(card.clone());
        }
    }

    // 2. 剥除档位后缀后再精确匹配精选表
    for candidate in [&norm_without_tier, &norm_tail_without_tier] {
        if let Some(card) = idx
            .curated
            .iter()
            .find(|c| normalize_model_key(&c.id) == *candidate)
        {
            return Some(card.clone());
        }
    }

    // 3. 最长边界前缀匹配精选表
    let mut best_curated: Option<&PriceCard> = None;
    let mut best_len: usize = 0;
    for card in &idx.curated {
        let cid = normalize_model_key(&card.id);
        if cid == "*" {
            continue;
        }
        if (matches_prefix_boundary(&norm_raw, &cid)
            || matches_prefix_boundary(&norm_without_tier, &cid)
            || matches_prefix_boundary(&norm_tail, &cid)
            || matches_prefix_boundary(&norm_tail_without_tier, &cid))
            && (best_curated.is_none() || cid.len() > best_len)
        {
            best_curated = Some(card);
            best_len = cid.len();
        }
    }
    if let Some(card) = best_curated {
        return Some(card.clone());
    }

    // 4. LiteLLM 全量官方模型库精确匹配
    if let Some(card) = idx
        .by_exact
        .get(model.trim().to_ascii_lowercase().as_str())
        .or_else(|| idx.by_exact.get(&raw))
        .or_else(|| idx.by_bare.get(&raw))
        .or_else(|| idx.by_bare.get(tail))
        .or_else(|| idx.by_bare.get(without_tier))
        .or_else(|| idx.by_bare.get(tail_without_tier))
        .or_else(|| idx.by_bare.get(&norm_raw))
        .or_else(|| idx.by_bare.get(&norm_tail))
        .or_else(|| idx.by_bare.get(&norm_without_tier))
        .or_else(|| idx.by_bare.get(&norm_tail_without_tier))
    {
        return Some(card.clone());
    }

    // 5. LiteLLM 最长边界前缀匹配
    for (bare, card) in &idx.bare_prefixes {
        if matches_prefix_boundary(&norm_raw, bare)
            || matches_prefix_boundary(&norm_tail, bare)
            || matches_prefix_boundary(&norm_without_tier, bare)
            || matches_prefix_boundary(&norm_tail_without_tier, bare)
        {
            return Some(card.clone());
        }
    }

    None
}

fn lookup_price(model: &str) -> Option<PriceCard> {
    let idx = active_index();
    lookup_price_in(&idx, model)
}

/// 解析对话 / 文本推理请求的官方基础成本（微美元，`1 USD = 1_000_000 micros`）。
///
/// `uncached_input` 必须是不含缓存读写的新输入 token 数（与 `Ledger` / Anthropic 口径一致）。
pub fn chat_cost_micros(
    model: &str,
    uncached_input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> i64 {
    let card = match lookup_price(model) {
        Some(c) if matches!(c.mode, BillingMode::Token | BillingMode::PerRequest) => c,
        _ => fallback_chat_card(),
    };

    if card.mode == BillingMode::PerRequest {
        let usd = card.usd_per_request.unwrap_or(0.0).max(0.0);
        return (usd * (MICROS_PER_USD as f64)).round() as i64;
    }

    let base_in = card.input_usd_per_mtok.unwrap_or(1.25).max(0.0);
    let base_out = card.output_usd_per_mtok.unwrap_or(10.0).max(0.0);
    let base_cr = card
        .cache_read_usd_per_mtok
        .unwrap_or(base_in * 0.1)
        .max(0.0);
    let base_cw = card.cache_write_usd_per_mtok.unwrap_or(base_in).max(0.0);

    let total_context = uncached_input
        .saturating_add(cache_read)
        .saturating_add(cache_write);

    let mut eff_in = base_in;
    let mut eff_out = base_out;
    let mut eff_cr = base_cr;
    let mut eff_cw = base_cw;

    if let Some(tier) = card
        .long_context_tiers
        .iter()
        .filter(|t| total_context > t.threshold_tokens)
        .max_by_key(|t| t.threshold_tokens)
    {
        let next_in = tier.input_usd_per_mtok.unwrap_or(base_in).max(0.0);
        let scale = if base_in > 0.0 {
            next_in / base_in
        } else {
            1.0
        };
        eff_in = next_in;
        eff_out = tier
            .output_usd_per_mtok
            .unwrap_or(base_out * scale)
            .max(0.0);
        eff_cr = tier
            .cache_read_usd_per_mtok
            .unwrap_or(base_cr * scale)
            .max(0.0);
        eff_cw = tier
            .cache_write_usd_per_mtok
            .unwrap_or(base_cw * scale)
            .max(0.0);
    }

    // 1 USD / 1M tokens == 1 micro-USD / 1 token。
    let micros = (uncached_input as f64) * eff_in
        + (output as f64) * eff_out
        + (cache_read as f64) * eff_cr
        + (cache_write as f64) * eff_cw;
    micros.round().max(0.0) as i64
}

/// 解析出图请求的基础成本（微美元）。
pub fn image_cost_micros(model: &str, count: u32, size: Option<&str>) -> i64 {
    if count == 0 {
        return 0;
    }
    let card = match lookup_price(model) {
        Some(c) if c.mode == BillingMode::Image => c,
        _ => fallback_image_card(),
    };
    let rate_usd = card
        .usd_per_image
        .as_ref()
        .and_then(|map| lookup_dimension_rate(map, size))
        .unwrap_or(0.04)
        .max(0.0);
    ((count as f64) * rate_usd * (MICROS_PER_USD as f64)).round() as i64
}

/// 解析出视频请求的基础成本（微美元）。
pub fn video_cost_micros(model: &str, seconds: u32, size: Option<&str>) -> i64 {
    if seconds == 0 {
        return 0;
    }
    let card = match lookup_price(model) {
        Some(c) if c.mode == BillingMode::Video => c,
        _ => fallback_video_card(),
    };
    let rate_usd = card
        .usd_per_second
        .as_ref()
        .and_then(|map| lookup_dimension_rate(map, size))
        .unwrap_or(0.05)
        .max(0.0);
    ((seconds as f64) * rate_usd * (MICROS_PER_USD as f64)).round() as i64
}

fn lookup_dimension_rate(map: &HashMap<String, f64>, size: Option<&str>) -> Option<f64> {
    if let Some(s) = size.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(&v) = map.get(s) {
            return Some(v);
        }
        let lower = s.to_ascii_lowercase();
        if let Some((_, &v)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(&lower)) {
            return Some(v);
        }
    }
    map.get("default")
        .copied()
        .or_else(|| map.values().next().copied())
}

/// 叠乘通道倍率与子密钥倍率（`10_000 bps = 1.0x`），或按次定额计费。
pub fn apply_multipliers(
    base_micros: i64,
    channel_bps: u32,
    key_bps: u32,
    per_request_micros: Option<i64>,
) -> i64 {
    if let Some(flat) = per_request_micros {
        if flat <= 0 || key_bps == 0 {
            return 0;
        }
        return ((flat as i128 * key_bps as i128 + 5_000) / 10_000) as i64;
    }
    if base_micros <= 0 || channel_bps == 0 || key_bps == 0 {
        return 0;
    }
    ((base_micros as i128 * channel_bps as i128 * key_bps as i128 + 50_000_000) / 100_000_000)
        as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_flagships_and_channel_prefixes_match_official_rates() {
        // claude-sonnet-5: $3/M in, $15/M out, $0.3/M cache_read, $3.75/M cache_write
        let cost = chat_cost_micros("team-claude/claude-sonnet-5[1m]", 1_000, 200, 10_000, 400);
        // 1000*3 + 200*15 + 10000*0.3 + 400*3.75 = 3000 + 3000 + 3000 + 1500 = 10_500 micros ($0.0105)
        assert_eq!(cost, 10_500);

        // Tier-suffixed flagship: gpt-6.1-sol-xhigh -> $3/M in, $18/M out
        assert_eq!(
            chat_cost_micros("chatgpt/gpt-6.1-sol-xhigh", 2_000, 500, 0, 0),
            15_000
        );

        // claude-opus-5-5: $15/M in, $75/M out
        assert_eq!(
            chat_cost_micros("claude-opus-5-5-thinking-high", 1_000, 100, 0, 0),
            22_500
        );

        // claude-opus-4.6 dot/hyphen normalized: $5/M in, $25/M out
        assert_eq!(
            chat_cost_micros("claude/claude-opus-4.6-effort-high", 1_000, 1_000, 0, 0),
            30_000
        );

        // gemini-4-carbon: $2/M in, $12/M out
        assert_eq!(
            chat_cost_micros("antigravity/gemini-4-carbon", 4_000, 100, 0, 0),
            9_200
        );

        // deepseek-v4-pro: $0.55/M in, $2.20/M out
        assert_eq!(
            chat_cost_micros("provider/deepseek-v4-pro", 1_000, 1_000, 0, 0),
            2_750
        );

        // Domestic platforms: GLM-5.3, MiniMax-M3, Step-5, Doubao 2.1, Qwen3.8
        assert_eq!(chat_cost_micros("zcode/glm-5.3", 1_000, 1_000, 0, 0), 4_200);
        assert_eq!(
            chat_cost_micros("minimax/MiniMax-M3", 1_000, 1_000, 0, 0),
            2_500
        );
        assert_eq!(
            chat_cost_micros("stepcode/step-5", 1_000, 1_000, 0, 0),
            4_000
        );

        // grok-4.7-build-fast uses fast rate ($1/$5) before grok-4.7 flagship ($3/$15)
        assert_eq!(
            chat_cost_micros("grok/grok-4.7-build-fast", 1_000, 1_000, 0, 0),
            6_000
        );
        assert_eq!(
            chat_cost_micros("grok/grok-4.7", 1_000, 1_000, 0, 0),
            18_000
        );
    }

    #[test]
    fn long_context_above_200k_triggers_2x_tier() {
        // <= 200k: standard $3 / $15
        let normal = chat_cost_micros("claude-sonnet-4-6", 200_000, 1_000, 0, 0);
        assert_eq!(normal, 600_000 + 15_000);

        // > 200k (uncached + cache_read = 210k): 2x -> $6 / $30 / $0.6
        let long = chat_cost_micros("claude-sonnet-4-6", 10_000, 1_000, 200_000, 0);
        // 10_000*6 + 1_000*30 + 200_000*0.6 = 60_000 + 30_000 + 120_000 = 210_000
        assert_eq!(long, 210_000);
    }

    #[test]
    fn embedded_litellm_catalog_resolves_non_curated_models() {
        // voyage-4-large in pricing-catalog.json: input $0.12/M, output $0
        let v = chat_cost_micros("voyage/voyage-4-large", 100_000, 0, 0, 0);
        assert_eq!(v, 12_000);

        // Unknown model falls back to $1.25 / $10
        let unknown = chat_cost_micros("totally-unknown-2099", 1_000, 100, 0, 0);
        assert_eq!(unknown, 2_250);
    }

    #[test]
    fn image_and_video_costs_scale_by_count_seconds_and_size() {
        assert_eq!(
            image_cost_micros("chatgpt/gpt-image-2", 2, Some("1024x1024")),
            80_000
        );
        assert_eq!(
            image_cost_micros("chatgpt/gpt-image-2", 1, Some("1536x1024")),
            80_000
        );
        assert_eq!(image_cost_micros("cursor/nano-banana-2", 3, None), 120_000);
        assert_eq!(
            video_cost_micros("grok/grok-imagine-video-1.5", 6, Some("720p")),
            420_000
        );
    }

    #[test]
    fn multipliers_compound_in_basis_points_and_support_per_request_flat_fees() {
        assert_eq!(apply_multipliers(10_000, 15_000, 12_000, None), 18_000);
        assert_eq!(apply_multipliers(3, 15_000, 10_000, None), 5);
        assert_eq!(
            apply_multipliers(999_999, 15_000, 10_000, Some(50_000)),
            50_000
        );
        assert_eq!(
            apply_multipliers(999_999, 15_000, 20_000, Some(50_000)),
            100_000
        );
        assert_eq!(apply_multipliers(50_000, 0, 10_000, None), 0);
    }

    #[test]
    fn remote_bundle_validation_rejects_bad_schema_and_empty_payload() {
        let bad_ver = RemotePricingBundle {
            schema_version: 99,
            generated_at: "2026-12-08".into(),
            source: "test".into(),
            curated: vec![fallback_chat_card()],
            cards: HashMap::new(),
        };
        assert!(validate_bundle(&bad_ver).is_err());

        let empty = RemotePricingBundle {
            schema_version: PRICING_SCHEMA_VERSION,
            generated_at: "2026-12-08".into(),
            source: "test".into(),
            curated: Vec::new(),
            cards: HashMap::new(),
        };
        assert!(validate_bundle(&empty).is_err());

        let ok = built_in_bundle();
        assert!(validate_bundle(&ok).is_ok());
        assert!(!ok.curated.is_empty());
        assert!(!ok.cards.is_empty());
    }

    #[tokio::test]
    async fn remote_sync_persists_db_cache_and_handles_etag_and_offline_fallback() {
        use axum::http::{header, HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use axum::Router;

        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("nexus.db")).unwrap();

        let test_bundle = serde_json::json!({
            "schemaVersion": 1,
            "generatedAt": "2026-12-09",
            "source": "test-cloud",
            "curated": [
                {
                    "id": "cloud-test-model",
                    "mode": "token",
                    "inputUsdPerMtok": 7.5,
                    "outputUsdPerMtok": 30.0,
                    "cacheReadUsdPerMtok": 0.75,
                    "cacheWriteUsdPerMtok": 7.5
                }
            ],
            "cards": {}
        });
        let payload = serde_json::to_vec(&test_bundle).unwrap();
        let etag = "\"test-etag-v1\"".to_string();

        let payload_c = payload.clone();
        let etag_c = etag.clone();
        let app = Router::new().route(
            "/v1/catalog/pricing.json",
            get(move |headers: HeaderMap| {
                let payload = payload_c.clone();
                let etag = etag_c.clone();
                async move {
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .and_then(|v| v.to_str().ok())
                        == Some(etag.as_str())
                    {
                        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
                    }
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "application/json".to_string()),
                            (header::ETAG, etag),
                        ],
                        payload,
                    )
                        .into_response()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = format!("http://{addr}/v1/catalog/pricing.json");
        let first = sync_remote_from_url(&db, &url, None, true).await;
        assert_eq!(first.status, "updated");
        assert_eq!(
            chat_cost_micros("provider/cloud-test-model", 1_000, 1_000, 0, 0),
            37_500
        );

        // 12h 内非强制同步跳过网络
        let skipped = sync_remote_from_url(&db, &url, None, false).await;
        assert_eq!(skipped.status, "skipped_fresh");

        // 强制同步带 ETag 命中 304 Not Modified
        let not_mod = sync_remote_from_url(&db, &url, None, true).await;
        assert_eq!(not_mod.status, "not_modified");

        // 重置内存为内置后，从本地 DB 缓存重启恢复仍然命中云端新价
        install_index(build_builtin_index());
        init_from_db(&db);
        assert_eq!(
            chat_cost_micros("provider/cloud-test-model", 1_000, 1_000, 0, 0),
            37_500
        );

        // 远端不可达时静默失败且不破坏已有缓存
        handle.abort();
        let failed = sync_remote_from_url(&db, "http://127.0.0.1:1/unreachable", None, true).await;
        assert_eq!(failed.status, "failed");
        assert_eq!(
            chat_cost_micros("provider/cloud-test-model", 1_000, 1_000, 0, 0),
            37_500
        );

        // 清理全局索引回内置，避免污染同进程其余测试
        install_index(build_builtin_index());
    }
}
