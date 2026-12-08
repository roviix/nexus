//! Kimi Work 账号服务：本机桌面导入、粘贴凭证、会员续期、月度额度同步与网关取票。

use crate::protocol::{
    account_ref_for_token, account_ref_for_user, default_kimi_user_data_dir, desktop_platform_tag,
    desktop_user_agent, is_valid_device_id, jwt_exp_ms, jwt_sub, label_for_ref,
    parse_subscription_stats, resolve_share_dir, scan_kimi_desktop, KimiDesktopFound,
    KimiWorkUsage, CLI_VERSION, CONFIG_URL, DESKTOP_VERSION, REFRESH_URL, STATIC_MODELS, STATS_URL,
    WORK_BASE_URL,
};
use nexus_core::{now_iso, AppError, ErrorCode, KimiWorkAccountId, Result, Secret};
use nexus_store::{kimi_work_secret, Db, KimiWorkSecret, SecretStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KimiWorkStatus {
    Active,
    NeedsLogin,
    Dead,
}

impl KimiWorkStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::NeedsLogin => "needs_login",
            Self::Dead => "dead",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "needs_login" => Self::NeedsLogin,
            "dead" => Self::Dead,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiWorkAccount {
    pub id: KimiWorkAccountId,
    pub account_ref: String,
    pub label: String,
    pub user_id: Option<String>,
    pub device_id: Option<String>,
    pub status: KimiWorkStatus,
    pub enabled: bool,
    pub note: Option<String>,
    pub has_work_token: bool,
    pub has_web_token: bool,
    pub has_web_refresh: bool,
    pub usage: Option<KimiWorkUsage>,
    pub models: Vec<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl KimiWorkAccount {
    pub fn usable(&self) -> bool {
        self.enabled && self.status == KimiWorkStatus::Active && self.has_work_token
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiWorkProbe {
    pub present: bool,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiWorkImportReport {
    pub accounts: Vec<KimiWorkAccount>,
    pub created: usize,
    pub updated: usize,
}

pub struct KimiWorkService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    locks: std::sync::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

fn build_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30));
    if let Some(url) = proxy_url {
        if let Ok(p) = reqwest::Proxy::all(url) {
            let p = p.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
            b = b.no_proxy().proxy(p);
        }
    }
    b.build().unwrap_or_else(|_| reqwest::Client::new())
}

impl KimiWorkService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn set_proxy(&self, proxy_url: Option<String>) {
        let clean = proxy_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        {
            let cur = self.proxy_url.read().unwrap_or_else(|e| e.into_inner());
            if *cur == clean {
                return;
            }
        }
        *self.http.write().unwrap_or_else(|e| e.into_inner()) = build_http_client(clean.as_deref());
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn lock_for(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn probe_local(&self) -> KimiWorkProbe {
        let Some(ud) = default_kimi_user_data_dir() else {
            return KimiWorkProbe {
                present: false,
                path: "~/Library/Application Support/kimi-desktop".into(),
            };
        };
        let share = resolve_share_dir(&ud);
        let cfg = share.join("daimon").join("config.json");
        KimiWorkProbe {
            present: cfg.is_file(),
            path: cfg.display().to_string(),
        }
    }

    pub fn list(&self) -> Result<Vec<KimiWorkAccount>> {
        let rows = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, display_name, user_id, device_id, status, enabled, note,
                        usage_json, models_json, last_checked_at, last_error, created_at, updated_at
                 FROM kimi_work_accounts ORDER BY created_at ASC",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)? != 0,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            Ok(out)
        })?;

        let mut list = Vec::with_capacity(rows.len());
        for (
            raw_id,
            account_ref,
            display_name,
            user_id,
            device_id_raw,
            status_s,
            enabled,
            note,
            usage_json,
            models_json,
            last_checked_at,
            last_error,
            created_at,
            updated_at,
        ) in rows
        {
            let id = KimiWorkAccountId::from_raw(raw_id);
            let label = display_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| label_for_ref(&account_ref));
            let device_id = (!device_id_raw.trim().is_empty()).then_some(device_id_raw);
            let has_work_token = self
                .secrets
                .get(&kimi_work_secret(&id, KimiWorkSecret::WorkToken))
                .ok()
                .flatten()
                .is_some();
            let has_web_token = self
                .secrets
                .get(&kimi_work_secret(&id, KimiWorkSecret::WebToken))
                .ok()
                .flatten()
                .is_some();
            let has_web_refresh = self
                .secrets
                .get(&kimi_work_secret(&id, KimiWorkSecret::WebRefresh))
                .ok()
                .flatten()
                .is_some();
            let usage = usage_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<KimiWorkUsage>(s).ok());
            let models = models_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();
            list.push(KimiWorkAccount {
                id,
                account_ref,
                label,
                user_id,
                device_id,
                status: KimiWorkStatus::parse(&status_s),
                enabled,
                note,
                has_work_token,
                has_web_token,
                has_web_refresh,
                usage,
                models,
                last_checked_at,
                last_error,
                created_at,
                updated_at,
            });
        }
        Ok(list)
    }

    pub fn get(&self, id: &KimiWorkAccountId) -> Result<KimiWorkAccount> {
        self.list()?
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "找不到这个 Kimi Work 账号"))
    }

    pub fn find_by_label_or_id(&self, key: &str) -> Option<KimiWorkAccount> {
        let k = key.trim();
        self.list()
            .ok()?
            .into_iter()
            .find(|a| a.id.as_str().eq_ignore_ascii_case(k) || a.label.eq_ignore_ascii_case(k))
    }

    pub fn active_models(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(list) = self.list() {
            for a in list.into_iter().filter(|a| a.usable()) {
                for m in a.models {
                    if !out.iter().any(|x| x.eq_ignore_ascii_case(&m)) {
                        out.push(m);
                    }
                }
            }
        }
        for &m in STATIC_MODELS {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(m)) {
                out.push(m.to_string());
            }
        }
        out
    }

    pub fn upsert_found(
        &self,
        found: KimiDesktopFound,
        note: Option<&str>,
    ) -> Result<(KimiWorkAccount, bool)> {
        let now = now_iso();
        let existing = self
            .list()?
            .into_iter()
            .find(|a| a.account_ref == found.account_ref);

        let has_ref_flag = i64::from(
            found
                .web_refresh
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
        );
        let (id, created) = match existing {
            Some(ex) => {
                let next_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or(ex.note);
                let next_dev = found.device_id.or(ex.device_id).unwrap_or_default();
                let next_uid = found.user_id.or(ex.user_id);
                self.db.with(|conn| {
                    conn.execute(
                        "UPDATE kimi_work_accounts
                         SET display_name = ?1, user_id = ?2, device_id = ?3, status = 'active',
                             note = ?4, has_web_refresh = ?5, last_error = NULL, updated_at = ?6
                         WHERE id = ?7",
                        rusqlite::params![
                            found.label,
                            next_uid,
                            next_dev,
                            next_note,
                            has_ref_flag,
                            now,
                            ex.id.as_str()
                        ],
                    )
                })?;
                (ex.id, false)
            }
            None => {
                let id = KimiWorkAccountId::new();
                let clean_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let dev_str = found.device_id.unwrap_or_default();
                self.db.with(|conn| {
                    conn.execute(
                        "INSERT INTO kimi_work_accounts
                         (id, account_ref, display_name, user_id, device_id, status, enabled, note, has_web_refresh, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'active', 1, ?6, ?7, ?8, ?8)",
                        rusqlite::params![
                            id.as_str(),
                            found.account_ref,
                            found.label,
                            found.user_id,
                            dev_str,
                            clean_note,
                            has_ref_flag,
                            now
                        ],
                    )
                })?;
                (id, true)
            }
        };

        self.secrets.set(
            &kimi_work_secret(&id, KimiWorkSecret::WorkToken),
            &Secret::new(found.work_token),
        )?;
        if let Some(wt) = found.web_token.filter(|s| !s.trim().is_empty()) {
            self.secrets.set(
                &kimi_work_secret(&id, KimiWorkSecret::WebToken),
                &Secret::new(wt),
            )?;
        }
        if let Some(wr) = found.web_refresh.filter(|s| !s.trim().is_empty()) {
            self.secrets.set(
                &kimi_work_secret(&id, KimiWorkSecret::WebRefresh),
                &Secret::new(wr),
            )?;
        }

        Ok((self.get(&id)?, created))
    }

    pub async fn import_local(&self, note: Option<&str>) -> Result<KimiWorkImportReport> {
        let found_list = scan_kimi_desktop(None)?;
        let mut created = 0usize;
        let mut updated = 0usize;
        let mut accounts = Vec::with_capacity(found_list.len());
        for item in found_list {
            let (acct, is_new) = self.upsert_found(item, note)?;
            if is_new {
                created += 1;
            } else {
                updated += 1;
            }
            let refreshed = if acct.has_web_token {
                self.refresh_quota(&acct.id).await.unwrap_or(acct)
            } else {
                acct
            };
            accounts.push(refreshed);
        }
        Ok(KimiWorkImportReport {
            accounts,
            created,
            updated,
        })
    }

    /// 粘贴 `config.json` 原文、`{workToken, webToken, webRefresh}` JSON 或单行 `workToken` 导入。
    pub async fn import_text(
        &self,
        text: &str,
        note: Option<&str>,
    ) -> Result<KimiWorkImportReport> {
        let trimmed = text.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            return Err(AppError::invalid("粘贴内容不能为空"));
        }

        let mut effective_note = note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let found = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 格式无法解析：{e}")))?;
            let creds = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
            if effective_note.is_none() {
                effective_note = v
                    .get("note")
                    .or_else(|| v.get("notes"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            let work_token = v
                .pointer("/credentials/kimiCode/apiKey")
                .or_else(|| creds.get("workToken"))
                .or_else(|| creds.get("work_token"))
                .or_else(|| creds.get("apiKey"))
                .or_else(|| creds.get("api_key"))
                .or_else(|| v.get("workToken"))
                .or_else(|| v.get("work_token"))
                .or_else(|| v.get("apiKey"))
                .or_else(|| v.get("api_key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::invalid("JSON 里没有找到 Kimi Work 的 apiKey 或 workToken 字段")
                })?
                .to_string();
            let web_token = v
                .pointer("/credentials/kimiWeb/accessToken")
                .or_else(|| creds.get("webToken"))
                .or_else(|| creds.get("web_token"))
                .or_else(|| creds.get("accessToken"))
                .or_else(|| v.get("webToken"))
                .or_else(|| v.get("web_token"))
                .or_else(|| v.get("accessToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let web_refresh = v
                .pointer("/credentials/kimiWeb/refreshToken")
                .or_else(|| creds.get("webRefresh"))
                .or_else(|| creds.get("web_refresh"))
                .or_else(|| creds.get("refreshToken"))
                .or_else(|| v.get("webRefresh"))
                .or_else(|| v.get("web_refresh"))
                .or_else(|| v.get("refreshToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let user_id = v
                .pointer("/credentials/kimiWeb/userId")
                .or_else(|| creds.get("userId"))
                .or_else(|| creds.get("user_id"))
                .or_else(|| v.get("userId"))
                .or_else(|| v.get("user_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| web_token.as_deref().and_then(jwt_sub));
            let device_id = creds
                .get("deviceId")
                .or_else(|| creds.get("device_id"))
                .or_else(|| v.get("deviceId"))
                .or_else(|| v.get("device_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_device_id(s))
                .map(str::to_string);
            let account_ref = match &user_id {
                Some(uid) => account_ref_for_user(uid),
                None => account_ref_for_token(&work_token),
            };
            let explicit_label = v
                .get("name")
                .or_else(|| v.get("label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            KimiDesktopFound {
                label: explicit_label.unwrap_or_else(|| label_for_ref(&account_ref)),
                account_ref,
                user_id,
                device_id,
                work_token,
                web_token,
                web_refresh,
            }
        } else {
            let line = trimmed.lines().next().unwrap_or("").trim();
            if line.len() < 12 || line.chars().any(char::is_whitespace) {
                return Err(AppError::invalid(
                    "没认出这段 Kimi Work 凭证，请粘贴 Kimi 桌面端 config.json 或有效的 Work 密钥。",
                ));
            }
            let account_ref = account_ref_for_token(line);
            KimiDesktopFound {
                label: label_for_ref(&account_ref),
                account_ref,
                user_id: None,
                device_id: None,
                work_token: line.to_string(),
                web_token: None,
                web_refresh: None,
            }
        };

        let (acct, is_new) = self.upsert_found(found, effective_note.as_deref())?;
        let refreshed = if acct.has_web_token {
            self.refresh_quota(&acct.id).await.unwrap_or(acct)
        } else {
            acct
        };
        Ok(KimiWorkImportReport {
            accounts: vec![refreshed],
            created: usize::from(is_new),
            updated: usize::from(!is_new),
        })
    }

    pub fn work_token(&self, id: &KimiWorkAccountId) -> Result<Secret> {
        self.secrets
            .get(&kimi_work_secret(id, KimiWorkSecret::WorkToken))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "这个 Kimi Work 账号的凭证不在本机了，请重新导入。",
                )
            })
    }

    pub fn export_json(&self, id_str: &str) -> Result<String> {
        let id = KimiWorkAccountId::from_raw(id_str.to_string());
        let acct = self.get(&id)?;
        let wt = self.work_token(&id)?;
        let web_tok = self
            .secrets
            .get(&kimi_work_secret(&id, KimiWorkSecret::WebToken))?
            .map(|s| s.expose().to_string());
        let web_ref = self
            .secrets
            .get(&kimi_work_secret(&id, KimiWorkSecret::WebRefresh))?
            .map(|s| s.expose().to_string());
        Ok(json!({
            "platform": "kimi-work",
            "type": "oauth",
            "name": acct.label,
            "userId": acct.user_id,
            "deviceId": acct.device_id,
            "note": acct.note,
            "credentials": {
                "workToken": wt.expose(),
                "webToken": web_tok,
                "webRefresh": web_ref,
            }
        })
        .to_string())
    }

    pub fn mark_auth_failed(&self, label_or_id: &str, reason: &str) {
        if let Some(acct) = self.find_by_label_or_id(label_or_id) {
            let now = now_iso();
            let _ = self.db.with(|conn| {
                conn.execute(
                    "UPDATE kimi_work_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![reason, now, acct.id.as_str()],
                )?;
                Ok(())
            });
        }
    }

    async fn fresh_web_token(&self, id: &KimiWorkAccountId) -> Option<String> {
        let _guard = self.lock_for(id.as_str()).lock_owned().await;
        let current = self
            .secrets
            .get(&kimi_work_secret(id, KimiWorkSecret::WebToken))
            .ok()
            .flatten()
            .map(|s| s.expose().to_string());
        let now_ms = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        let now_ms = now_ms as i64;
        if let Some(tok) = &current {
            if jwt_exp_ms(tok).is_none_or(|exp| exp - now_ms >= 60_000) {
                return Some(tok.clone());
            }
        }
        let refresh = self
            .secrets
            .get(&kimi_work_secret(id, KimiWorkSecret::WebRefresh))
            .ok()
            .flatten()
            .map(|s| s.expose().to_string())?;

        // 注意：RefreshToken 严禁带 Authorization / Cookie 头
        let resp = self
            .http_client()
            .post(REFRESH_URL)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("Connect-Protocol-Version", "1")
            .header("User-Agent", desktop_user_agent())
            .header("x-msh-platform", desktop_platform_tag())
            .header("x-msh-version", DESKTOP_VERSION)
            .header("R-Timezone", "Asia/Shanghai")
            .header("X-Language", "zh-CN")
            .json(&json!({ "refresh_token": refresh }))
            .send()
            .await
            .ok()?;

        if !resp.status().is_success() {
            if matches!(resp.status().as_u16(), 400 | 401 | 403)
                && current
                    .as_deref()
                    .and_then(jwt_exp_ms)
                    .is_some_and(|exp| exp <= now_ms)
            {
                return None;
            }
            return current;
        }
        let body: Value = resp.json().await.ok()?;
        let new_access = body
            .get("access_token")
            .or_else(|| body.get("accessToken"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let new_refresh = body
            .get("refresh_token")
            .or_else(|| body.get("refreshToken"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let _ = self.secrets.set(
            &kimi_work_secret(id, KimiWorkSecret::WebToken),
            &Secret::new(new_access.to_string()),
        );
        if let Some(nr) = new_refresh {
            let _ = self.secrets.set(
                &kimi_work_secret(id, KimiWorkSecret::WebRefresh),
                &Secret::new(nr.to_string()),
            );
        }
        Some(new_access.to_string())
    }

    pub async fn refresh_quota(&self, id: &KimiWorkAccountId) -> Result<KimiWorkAccount> {
        let acct = self.get(id)?;
        let work_tok = self.work_token(id)?;
        let http = self.http_client();

        // 1. 拉模型清单（验证 workToken + 合并 DescribeKimiWorkConfig）
        let mut discovered_models: Vec<String> = Vec::new();
        let web_tok = self.fresh_web_token(id).await;

        if let Some(wt) = &web_tok {
            if let Ok(resp) = http
                .post(CONFIG_URL)
                .header("Authorization", format!("Bearer {wt}"))
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .header("Connect-Protocol-Version", "1")
                .header("User-Agent", format!("kimi-code-cli/{CLI_VERSION}"))
                .header("x-msh-platform", desktop_platform_tag())
                .header("x-msh-version", "3.2.20")
                .json(&json!({}))
                .send()
                .await
            {
                if let Ok(cfg) = resp.json::<Value>().await {
                    for arr_key in ["models", "moreModels"] {
                        if let Some(arr) = cfg.get(arr_key).and_then(Value::as_array) {
                            for item in arr {
                                let mid = item
                                    .pointer("/requestParams/modelId")
                                    .or_else(|| item.get("key"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                if let Some(mid) = mid {
                                    if !discovered_models
                                        .iter()
                                        .any(|m| m.eq_ignore_ascii_case(mid))
                                    {
                                        discovered_models.push(mid.to_string());
                                    }
                                    let has_fast = item
                                        .get("speedOptions")
                                        .and_then(Value::as_array)
                                        .is_some_and(|opts| {
                                            opts.iter().any(|o| {
                                                o.get("speedValue").and_then(Value::as_str)
                                                    == Some("fast")
                                                    && o.get("available").and_then(Value::as_bool)
                                                        == Some(true)
                                            })
                                        });
                                    if has_fast {
                                        let fast_id = format!("{mid}-fast");
                                        if !discovered_models
                                            .iter()
                                            .any(|m| m.eq_ignore_ascii_case(&fast_id))
                                        {
                                            discovered_models.push(fast_id);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut models_req = http
            .get(format!("{WORK_BASE_URL}/models"))
            .header("Authorization", format!("Bearer {}", work_tok.expose()));
        for (k, v) in crate::protocol::work_headers(acct.device_id.as_deref(), false) {
            models_req = models_req.header(k, v);
        }
        if let Ok(resp) = models_req.send().await {
            if resp.status().as_u16() == 401 {
                self.mark_auth_failed(
                    acct.id.as_str(),
                    "Kimi Work 凭证已失效，请在桌面端重新登录后导入",
                );
                return Err(AppError::new(
                    ErrorCode::Unauthorized,
                    "Kimi Work 凭证已失效，请在 Kimi 桌面端重新登录后再导入。",
                ));
            }
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(arr) = v.get("data").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(mid) = item.get("id").and_then(Value::as_str).map(str::trim) {
                            if !mid.is_empty()
                                && !discovered_models
                                    .iter()
                                    .any(|m| m.eq_ignore_ascii_case(mid))
                            {
                                discovered_models.push(mid.to_string());
                            }
                        }
                    }
                }
            }
        }

        // 2. 月度会员额度（需要 webToken）
        let mut usage = acct.usage.clone();
        if let Some(wt) = &web_tok {
            let resp = http
                .post(STATS_URL)
                .header("Authorization", format!("Bearer {wt}"))
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .header("Connect-Protocol-Version", "1")
                .header("User-Agent", format!("kimi-code-cli/{CLI_VERSION}"))
                .header("x-msh-platform", desktop_platform_tag())
                .header("x-msh-version", "3.2.20")
                .header("R-Timezone", "Asia/Shanghai")
                .json(&json!({}))
                .send()
                .await
                .map_err(|e| AppError::upstream(format!("查询 Kimi Work 月度额度失败：{e}")))?;

            if resp.status().is_success() {
                let v: Value = resp
                    .json()
                    .await
                    .map_err(|e| AppError::upstream(format!("解析 Kimi Work 额度响应失败：{e}")))?;
                usage = Some(parse_subscription_stats(&v));
            }
        }

        let now = now_iso();
        let usage_str = usage.as_ref().and_then(|u| serde_json::to_string(u).ok());
        let models_str = if discovered_models.is_empty() {
            None
        } else {
            serde_json::to_string(&discovered_models).ok()
        };

        self.db.with(|conn| {
            conn.execute(
                "UPDATE kimi_work_accounts
                 SET status = 'active',
                     usage_json = COALESCE(?1, usage_json),
                     models_json = COALESCE(?2, models_json),
                     last_checked_at = ?3,
                     last_error = NULL,
                     updated_at = ?3
                 WHERE id = ?4",
                rusqlite::params![usage_str, models_str, now, id.as_str()],
            )?;
            Ok(())
        })?;

        self.get(id)
    }

    pub fn remove(&self, id: &KimiWorkAccountId) -> Result<()> {
        for k in [
            KimiWorkSecret::WorkToken,
            KimiWorkSecret::WebToken,
            KimiWorkSecret::WebRefresh,
        ] {
            let _ = self.secrets.delete(&kimi_work_secret(id, k));
        }
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM kimi_work_accounts WHERE id = ?1",
                rusqlite::params![id.as_str()],
            )?;
            Ok(())
        })
    }

    pub fn set_enabled(&self, id: &KimiWorkAccountId, enabled: bool) -> Result<KimiWorkAccount> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE kimi_work_accounts SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![i64::from(enabled), now, id.as_str()],
            )?;
            Ok(())
        })?;
        self.get(id)
    }

    pub fn set_note(&self, id: &KimiWorkAccountId, note: Option<&str>) -> Result<KimiWorkAccount> {
        let now = now_iso();
        let clean = note.map(str::trim).filter(|s| !s.is_empty());
        self.db.with(|conn| {
            conn.execute(
                "UPDATE kimi_work_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![clean, now, id.as_str()],
            )?;
            Ok(())
        })?;
        self.get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    #[tokio::test]
    async fn imports_json_and_roundtrips_without_exposing_secrets() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = KimiWorkService::new(db, secrets);

        let report = svc
            .import_text(
                &json!({
                    "credentials": {
                        "kimiCode": {
                            "apiKey": "sk-kimi-work-secret",
                            "baseUrl": WORK_BASE_URL
                        },
                        "kimiWeb": {
                            "userId": "user-42"
                        }
                    }
                })
                .to_string(),
                Some("主力会员"),
            )
            .await
            .unwrap();
        assert_eq!(report.created, 1);
        assert_eq!(report.accounts.len(), 1);
        let acct = &report.accounts[0];
        assert!(acct.usable());
        assert_eq!(acct.note.as_deref(), Some("主力会员"));
        assert_eq!(
            svc.work_token(&acct.id).unwrap().expose(),
            "sk-kimi-work-secret"
        );
    }
}
