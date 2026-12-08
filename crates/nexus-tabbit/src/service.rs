//! Tabbit 浏览器账号存储、本机浏览器加密 Cookie 扫描、自动识站、周期额度刷新与每日宠物签到。

use crate::protocol::{
    all_static_model_ids, build_tabbit_headers, decrypt_chromium_cookie, normalize_cookie_header,
    normalize_site, parse_models_catalog, parse_usage_snapshot, TabbitCheckinSnapshot, TabbitSite,
    TabbitUsageSnapshot, DEVICE_HASH, SITE_CN, SITE_GLOBAL,
};
use nexus_core::{now_iso, AppError, ErrorCode, Result, Secret, TabbitAccountId};
use nexus_store::{tabbit_secret, Db, SecretStore, SqlExt, TabbitSecret};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabbitStatus {
    Active,
    AuthFailed,
    Disabled,
}

impl TabbitStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TabbitStatus::Active => "active",
            TabbitStatus::AuthFailed => "auth_failed",
            TabbitStatus::Disabled => "disabled",
        }
    }

    pub fn from_db(s: &str, enabled: bool) -> Self {
        if !enabled {
            return TabbitStatus::Disabled;
        }
        match s {
            "auth_failed" => TabbitStatus::AuthFailed,
            "disabled" => TabbitStatus::Disabled,
            _ => TabbitStatus::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabbitAccount {
    pub id: TabbitAccountId,
    pub label: String,
    pub site: String,
    pub site_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub device_hash: String,
    pub status: TabbitStatus,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TabbitUsageSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkin: Option<TabbitCheckinSnapshot>,
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabbitImportReport {
    pub scanned_paths: Vec<String>,
    pub imported: Vec<TabbitAccount>,
}

fn build_tabbit_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut b = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20));
    match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => match reqwest::Proxy::all(url) {
            Ok(p) => {
                let p = match reqwest::NoProxy::from_string("127.0.0.1,localhost,::1") {
                    Some(np) => p.no_proxy(Some(np)),
                    None => p,
                };
                b = b.no_proxy().proxy(p);
            }
            Err(_) => {
                if let Ok(dead) = reqwest::Proxy::all("http://127.0.0.1:1") {
                    b = b.no_proxy().proxy(dead);
                }
            }
        },
        None => {
            b = b.no_proxy();
        }
    }
    b.build().unwrap_or_else(|_| reqwest::Client::new())
}

pub struct TabbitService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    site_override: Option<String>,
}

impl TabbitService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_tabbit_http_client(None)),
            proxy_url: RwLock::new(None),
            site_override: None,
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
        *self.http.write().unwrap_or_else(|e| e.into_inner()) =
            build_tabbit_http_client(clean.as_deref());
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[cfg(test)]
    pub fn with_test_site(db: Arc<Db>, secrets: Arc<dyn SecretStore>, site: String) -> Self {
        let mut s = Self::new(db, secrets);
        s.site_override = Some(site);
        s
    }

    fn effective_site<'a>(&'a self, site: &'a str) -> &'a str {
        self.site_override.as_deref().unwrap_or(site)
    }

    pub fn list(&self) -> Result<Vec<TabbitAccount>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, site, uid, display_name, device_hash, status, enabled,
                        note, expires_at, usage_json, models_json, checkin_json, last_checked_at,
                        last_error, created_at, updated_at
                 FROM tabbit_accounts
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], row_to_account)?;
            rows.collect()
        })
    }

    pub fn get(&self, id: &str) -> Result<TabbitAccount> {
        self.db
            .read(|conn| {
                conn.query_row(
                    "SELECT id, account_ref, site, uid, display_name, device_hash, status, enabled,
                            note, expires_at, usage_json, models_json, checkin_json, last_checked_at,
                            last_error, created_at, updated_at
                     FROM tabbit_accounts WHERE id = ?1",
                    [id],
                    row_to_account,
                )
                .optional()
            })?
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, format!("找不到 Tabbit 账号：{id}")))
    }

    pub fn find_by_label_or_id(&self, needle: &str) -> Option<TabbitAccount> {
        let needle = needle.trim();
        if needle.is_empty() {
            return None;
        }
        self.list().ok()?.into_iter().find(|a| {
            a.id.as_str().eq_ignore_ascii_case(needle)
                || a.label.eq_ignore_ascii_case(needle)
                || a.uid
                    .as_deref()
                    .map(|u| u.eq_ignore_ascii_case(needle))
                    .unwrap_or(false)
        })
    }

    pub fn cookie_for(&self, id: &str) -> Result<String> {
        let acct = self.get(id)?;
        let sec = self
            .secrets
            .get(&tabbit_secret(&acct.id, TabbitSecret::Cookie))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "缺少 Tabbit 登录 Cookie，请重新导入。",
                )
            })?;
        Ok(sec.expose().to_string())
    }

    /// 导入粘贴的 `token` JWT、完整 Cookie 字符串或导出的 JSON；未指定站点时自动探测国内站 / 国际站。
    pub async fn import_cookie_or_json(
        &self,
        raw: &str,
        site_hint: Option<&str>,
        display_name: Option<String>,
        note: Option<String>,
    ) -> Result<TabbitAccount> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::invalid(
                "请粘贴 Tabbit 网页或客户端里的 token 值、Cookie 或 JSON。",
            ));
        }

        let mut explicit_site: Option<String> = site_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| normalize_site(Some(s)));
        let mut raw_cookie = trimmed.to_string();
        let mut name_opt = display_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 格式无法解析：{e}")))?;
            let creds = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
            if let Some(c) = creds
                .get("cookie")
                .or_else(|| creds.get("token"))
                .or_else(|| creds.get("key"))
                .or_else(|| v.get("cookie"))
                .or_else(|| v.get("token"))
                .or_else(|| v.get("key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                raw_cookie = c.to_string();
            }
            if explicit_site.is_none() {
                if let Some(s) = v
                    .get("site")
                    .or_else(|| creds.get("site"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    explicit_site = Some(normalize_site(Some(s)));
                }
            }
            if name_opt.is_none() {
                name_opt = v
                    .get("displayName")
                    .or_else(|| v.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
            }
        }

        let (cookie_header, token_val, uid_opt, exp_epoch) = normalize_cookie_header(&raw_cookie)?;

        // 自动探测 token 属于国内站 (.com) 还是国际站 (.ai)
        let candidates: Vec<String> = if let Some(s) = explicit_site {
            vec![s]
        } else if let Some(ref ov) = self.site_override {
            vec![ov.clone()]
        } else {
            vec![SITE_CN.to_string(), SITE_GLOBAL.to_string()]
        };

        let mut chosen_site = candidates[0].clone();
        let mut resolved_usage: Option<TabbitUsageSnapshot> = None;
        let mut resolved_name = name_opt.clone();

        for candidate in &candidates {
            if let Ok(snap) = self
                .fetch_usage_on_site(candidate, &cookie_header, uid_opt.as_deref())
                .await
            {
                chosen_site = candidate.clone();
                resolved_usage = Some(snap);
                break;
            }
        }

        if resolved_name.is_none() {
            if let Ok(Some(nick)) = self
                .fetch_user_base_info(&chosen_site, &cookie_header)
                .await
            {
                resolved_name = Some(nick);
            }
        }

        let mut models = all_static_model_ids();
        if let Ok(live) = self
            .fetch_models_on_site(&chosen_site, &cookie_header)
            .await
        {
            if !live.is_empty() {
                models = live;
            }
        }

        let acct = self.upsert_account_record(
            &chosen_site,
            uid_opt,
            resolved_name,
            &cookie_header,
            &token_val,
            exp_epoch,
            resolved_usage,
            models,
            note,
        )?;
        Ok(acct)
    }

    /// 扫描 macOS 上已安装并登录的 Tabbit 浏览器（国内版 `Tabbit Browser` / 国际版 `Tabbit`）Cookie 库。
    pub async fn scan_local_sessions(&self) -> Result<TabbitImportReport> {
        let stores = local_tabbit_cookie_stores();
        let mut scanned_paths = Vec::new();
        let mut imported = Vec::new();

        for store_path in stores {
            if !store_path.is_file() {
                continue;
            }
            scanned_paths.push(store_path.display().to_string());
            let Ok(extracted) = extract_cookies_from_store(&store_path) else {
                continue;
            };
            for (site, cookie_header) in extracted {
                if let Ok(acct) = self
                    .import_cookie_or_json(&cookie_header, Some(&site), None, None)
                    .await
                {
                    imported.push(acct);
                }
            }
        }

        Ok(TabbitImportReport {
            scanned_paths,
            imported,
        })
    }

    pub fn export_json(&self, id: &str) -> Result<String> {
        let acct = self.get(id)?;
        let cookie = self.cookie_for(acct.id.as_str())?;
        let payload = serde_json::json!({
            "platform": "tabbit",
            "site": acct.site,
            "uid": acct.uid,
            "displayName": acct.display_name,
            "cookie": cookie,
            "note": acct.note,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|e| AppError::internal(format!("序列化 Tabbit 导出数据失败：{e}")))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_account_record(
        &self,
        site: &str,
        uid: Option<String>,
        display_name: Option<String>,
        cookie_header: &str,
        token_val: &str,
        exp_epoch: Option<i64>,
        usage: Option<TabbitUsageSnapshot>,
        models: Vec<String>,
        note: Option<String>,
    ) -> Result<TabbitAccount> {
        let now = now_iso();
        let site_clean = normalize_site(Some(site));
        let who = uid
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| {
                token_val
                    .chars()
                    .rev()
                    .take(10)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect()
            });
        let site_tag = if site_clean.contains("tabbit.ai") {
            "ai"
        } else {
            "cn"
        };
        let account_ref = format!("tabbit-{site_tag}:{who}");

        let existing_id: Option<String> = self.db.read(|conn| {
            conn.query_row(
                "SELECT id FROM tabbit_accounts WHERE account_ref = ?1",
                [&account_ref],
                |r| r.get(0),
            )
            .optional()
        })?;
        let id = existing_id
            .map(TabbitAccountId::from_raw)
            .unwrap_or_default();
        let exp_iso = exp_epoch.and_then(|secs| {
            OffsetDateTime::from_unix_timestamp(secs)
                .ok()
                .and_then(|t| t.format(&Rfc3339).ok())
        });
        let usage_json = usage.as_ref().and_then(|u| serde_json::to_string(u).ok());
        let models_json = serde_json::to_string(&models).ok();
        let checked_at = usage_json.as_ref().map(|_| now.clone());

        self.db.tx(|tx| {
            tx.execute(
                "INSERT INTO tabbit_accounts (
                    id, account_ref, site, uid, display_name, device_hash, status, enabled,
                    note, expires_at, usage_json, models_json, last_checked_at, last_error,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', 1, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?12)
                 ON CONFLICT(account_ref) DO UPDATE SET
                    site = excluded.site,
                    uid = COALESCE(excluded.uid, tabbit_accounts.uid),
                    display_name = COALESCE(excluded.display_name, tabbit_accounts.display_name),
                    status = 'active',
                    note = COALESCE(excluded.note, tabbit_accounts.note),
                    expires_at = COALESCE(excluded.expires_at, tabbit_accounts.expires_at),
                    usage_json = COALESCE(excluded.usage_json, tabbit_accounts.usage_json),
                    models_json = COALESCE(excluded.models_json, tabbit_accounts.models_json),
                    last_checked_at = COALESCE(excluded.last_checked_at, tabbit_accounts.last_checked_at),
                    last_error = NULL,
                    updated_at = excluded.updated_at",
                params![
                    id.as_str(),
                    account_ref,
                    site_clean,
                    uid,
                    display_name,
                    DEVICE_HASH,
                    note,
                    exp_iso,
                    usage_json,
                    models_json,
                    checked_at,
                    now,
                ],
            )
            .sql()?;
            Ok(())
        })?;

        self.secrets.set(
            &tabbit_secret(&id, TabbitSecret::Cookie),
            &Secret::new(cookie_header),
        )?;
        self.get(id.as_str())
    }

    async fn fetch_usage_on_site(
        &self,
        site: &str,
        cookie_header: &str,
        uid: Option<&str>,
    ) -> Result<TabbitUsageSnapshot> {
        let base = self.effective_site(site).trim_end_matches('/');
        let url = match uid.filter(|s| !s.is_empty()) {
            Some(u) => format!("{base}/api/commerce/quota/v1/usage?user_id={u}"),
            None => format!("{base}/api/commerce/quota/v1/usage"),
        };
        let mut req = self.http_client().get(&url);
        for (k, v) in build_tabbit_headers(cookie_header, site) {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Tabbit 周期用量失败：{e}")))?;
        let status = resp.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "Tabbit 登录态已失效或不属于当前站点。",
            ));
        }
        if !status.is_success() {
            return Err(AppError::new(
                ErrorCode::Upstream,
                format!("查询 Tabbit 用量返回 HTTP {}", status.as_u16()),
            ));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Tabbit 用量失败：{e}")))?;
        Ok(parse_usage_snapshot(&body))
    }

    async fn fetch_user_base_info(
        &self,
        site: &str,
        cookie_header: &str,
    ) -> Result<Option<String>> {
        let base = self.effective_site(site).trim_end_matches('/');
        let url = format!("{base}/proxy/v0/user/base-info");
        let mut req = self.http_client().get(&url);
        for (k, v) in build_tabbit_headers(cookie_header, site) {
            req = req.header(k, v);
        }
        let Ok(resp) = req.send().await else {
            return Ok(None);
        };
        if !resp.status().is_success() {
            return Ok(None);
        }
        let Ok(body) = resp.json::<Value>().await else {
            return Ok(None);
        };
        let d = body.get("data").unwrap_or(&body);
        let name = d
            .get("nickname")
            .or_else(|| d.get("name"))
            .or_else(|| d.get("email"))
            .or_else(|| d.get("username"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Ok(name)
    }

    async fn fetch_models_on_site(&self, site: &str, cookie_header: &str) -> Result<Vec<String>> {
        let base = self.effective_site(site).trim_end_matches('/');
        let url = format!("{base}/proxy/v1/model_config/models?a=0&scene=chat");
        let mut req = self.http_client().get(&url);
        for (k, v) in build_tabbit_headers(cookie_header, site) {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Tabbit 模型目录失败：{e}")))?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Tabbit 模型列表失败：{e}")))?;
        Ok(parse_models_catalog(&body))
    }

    pub async fn refresh_quota(&self, id: &str) -> Result<TabbitAccount> {
        let acct = self.get(id)?;
        let cookie = self.cookie_for(acct.id.as_str())?;
        let snap = match self
            .fetch_usage_on_site(&acct.site, &cookie, acct.uid.as_deref())
            .await
        {
            Ok(s) => s,
            Err(err) => {
                if err.code == ErrorCode::Unauthorized {
                    let _ = self.mark_auth_failed(acct.id.as_str(), &err.message);
                }
                return Err(err);
            }
        };

        let mut next_models = acct.models.clone();
        if let Ok(live) = self.fetch_models_on_site(&acct.site, &cookie).await {
            if !live.is_empty() {
                next_models = live;
            }
        }

        let usage_json = serde_json::to_string(&snap).ok();
        let models_json = serde_json::to_string(&next_models).ok();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE tabbit_accounts
                 SET usage_json = ?1,
                     models_json = COALESCE(?2, models_json),
                     status = CASE WHEN enabled = 1 THEN 'active' ELSE 'disabled' END,
                     last_checked_at = ?3,
                     last_error = NULL,
                     updated_at = ?3
                 WHERE id = ?4",
                params![usage_json, models_json, now, acct.id.as_str()],
            )
        })?;
        self.get(acct.id.as_str())
    }

    pub async fn refresh_all_quotas(&self) -> Vec<Result<TabbitAccount>> {
        let accounts = match self.list() {
            Ok(a) => a,
            Err(e) => return vec![Err(e)],
        };
        let mut out = Vec::with_capacity(accounts.len());
        for acct in accounts {
            out.push(self.refresh_quota(acct.id.as_str()).await);
        }
        out
    }

    /// Tabbit 每日签到（`desktop_pet` 场景）。
    pub async fn checkin(&self, id: &str) -> Result<TabbitAccount> {
        let acct = self.get(id)?;
        let cookie = self.cookie_for(acct.id.as_str())?;
        let base = self.effective_site(&acct.site).trim_end_matches('/');

        let status_url =
            format!("{base}/api/commerce/activity/v1/sign-in/status?scene_codes=desktop_pet");
        let mut s_req = self.http_client().get(&status_url);
        for (k, v) in build_tabbit_headers(&cookie, &acct.site) {
            s_req = s_req.header(k, v);
        }
        let s_resp = s_req
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Tabbit 签到状态失败：{e}")))?;
        if s_resp.status().as_u16() == 401 {
            let msg = "Tabbit 登录已失效，请重新导入。";
            let _ = self.mark_auth_failed(acct.id.as_str(), msg);
            return Err(AppError::new(ErrorCode::Unauthorized, msg));
        }
        let s_body: Value = s_resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Tabbit 签到状态失败：{e}")))?;
        let row = s_body
            .get("results")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);

        if row.get("activity_open").and_then(Value::as_bool) == Some(false) {
            return self.save_checkin(
                acct.id.as_str(),
                TabbitCheckinSnapshot {
                    outcome: "inactive".to_string(),
                    signed_today: false,
                    streak_days: None,
                    reward: None,
                    message: "当前暂无开放的签到活动".to_string(),
                    checked_at: now_iso(),
                },
            );
        }
        if row.get("signed_today").and_then(Value::as_bool) == Some(true) {
            let streak = row
                .get("signed_days")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            return self.save_checkin(
                acct.id.as_str(),
                TabbitCheckinSnapshot {
                    outcome: "done".to_string(),
                    signed_today: true,
                    streak_days: streak,
                    reward: None,
                    message: match streak {
                        Some(d) if d > 0 => format!("今日已签到（累计 {d} 天）"),
                        _ => "今日已签到".to_string(),
                    },
                    checked_at: now_iso(),
                },
            );
        }

        let claim_url = format!("{base}/api/commerce/activity/v1/sign-in");
        let mut c_req = self.http_client().post(&claim_url);
        for (k, v) in build_tabbit_headers(&cookie, &acct.site) {
            c_req = c_req.header(k, v);
        }
        let c_body: Value = c_req
            .json(&serde_json::json!({
                "request_no": uuid::Uuid::new_v4().to_string(),
                "scene_codes": ["desktop_pet"],
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("发送 Tabbit 签到请求失败：{e}")))?
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Tabbit 签到响应失败：{e}")))?;

        let ans = c_body
            .get("results")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        let result_word = ans
            .get("sign_in_result")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let streak = ans
            .get("signed_days")
            .or_else(|| row.get("signed_days"))
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        let reward = ans.get("usage_reward_result").and_then(|r| {
            r.as_f64()
                .or_else(|| r.get("amount").and_then(Value::as_f64))
        });

        let (outcome, signed, msg) =
            if matches!(result_word.as_str(), "signed" | "success" | "signed_in") {
                let _ = self.refresh_quota(acct.id.as_str()).await;
                (
                    "claimed".to_string(),
                    true,
                    match streak {
                        Some(d) if d > 0 => format!("签到成功（累计 {d} 天）"),
                        _ => "签到成功".to_string(),
                    },
                )
            } else if matches!(
                result_word.as_str(),
                "already_signed" | "already" | "duplicate"
            ) {
                ("done".to_string(), true, "今日已签到".to_string())
            } else {
                (
                    "failed".to_string(),
                    false,
                    format!(
                        "签到未通过：{}",
                        if result_word.is_empty() {
                            "无返回结果"
                        } else {
                            &result_word
                        }
                    ),
                )
            };

        self.save_checkin(
            acct.id.as_str(),
            TabbitCheckinSnapshot {
                outcome,
                signed_today: signed,
                streak_days: streak,
                reward,
                message: msg,
                checked_at: now_iso(),
            },
        )
    }

    fn save_checkin(&self, id: &str, snap: TabbitCheckinSnapshot) -> Result<TabbitAccount> {
        let json_str = serde_json::to_string(&snap).ok();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE tabbit_accounts SET checkin_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![json_str, now, id],
            )
        })?;
        self.get(id)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<TabbitAccount> {
        let now = now_iso();
        let status = if enabled { "active" } else { "disabled" };
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE tabbit_accounts SET enabled = ?1, status = ?2, updated_at = ?3 WHERE id = ?4",
                params![i32::from(enabled), status, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 Tabbit 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn update_note(&self, id: &str, note: Option<String>) -> Result<TabbitAccount> {
        let clean = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE tabbit_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 Tabbit 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn mark_auth_failed(&self, id: &str, reason: &str) -> Result<()> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE tabbit_accounts
                 SET status = CASE WHEN enabled = 1 THEN 'auth_failed' ELSE 'disabled' END,
                     last_error = ?1,
                     updated_at = ?2
                 WHERE id = ?3",
                params![reason, now, id],
            )
        })?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        let acct = self.get(id)?;
        let _ = self
            .secrets
            .delete(&tabbit_secret(&acct.id, TabbitSecret::Cookie));
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM tabbit_accounts WHERE id = ?1",
                [acct.id.as_str()],
            )
        })?;
        Ok(())
    }
}

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<TabbitAccount> {
    let raw_id: String = row.get(0)?;
    let account_ref: String = row.get(1)?;
    let site: String = row.get(2)?;
    let uid: Option<String> = row.get(3)?;
    let display_name: Option<String> = row.get(4)?;
    let device_hash: String = row.get(5)?;
    let raw_status: String = row.get(6)?;
    let enabled_int: i32 = row.get(7)?;
    let note: Option<String> = row.get(8)?;
    let expires_at: Option<String> = row.get(9)?;
    let usage_json: Option<String> = row.get(10)?;
    let models_json: Option<String> = row.get(11)?;
    let checkin_json: Option<String> = row.get(12)?;
    let last_checked_at: Option<String> = row.get(13)?;
    let last_error: Option<String> = row.get(14)?;
    let created_at: String = row.get(15)?;
    let updated_at: String = row.get(16)?;

    let enabled = enabled_int != 0;
    let status = TabbitStatus::from_db(&raw_status, enabled);
    let usage = usage_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<TabbitUsageSnapshot>(s).ok());
    let checkin = checkin_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<TabbitCheckinSnapshot>(s).ok());
    let models = models_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(all_static_model_ids);
    let site_enum = TabbitSite::from_url(&site);
    let site_label = site_enum.label().to_string();
    let short_uid = uid
        .as_deref()
        .map(|u| if u.len() > 8 { &u[..8] } else { u });
    let base_name = display_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(short_uid)
        .unwrap_or(&account_ref);
    let label = format!("{base_name} ({site_label})");

    Ok(TabbitAccount {
        id: TabbitAccountId::from_raw(raw_id),
        label,
        site,
        site_label,
        uid,
        display_name,
        device_hash,
        status,
        enabled,
        note,
        expires_at,
        usage,
        checkin,
        models,
        last_checked_at,
        last_error,
        created_at,
        updated_at,
    })
}

fn local_tabbit_cookie_stores() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for env_key in ["TABBIT_PROFILE_DIR", "TABBIT_USER_DATA_DIR"] {
        if let Ok(v) = std::env::var(env_key) {
            if !v.trim().is_empty() {
                roots.push(PathBuf::from(v));
            }
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let home = PathBuf::from(home);
        #[cfg(target_os = "macos")]
        {
            roots.push(home.join("Library/Application Support/Tabbit Browser"));
            roots.push(home.join("Library/Application Support/Tabbit/User Data"));
            roots.push(home.join("Library/Application Support/Tabbit"));
        }
        #[cfg(target_os = "windows")]
        {
            let local = std::env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Local"));
            roots.push(local.join("Tabbit Browser/User Data"));
            roots.push(local.join("Tabbit/User Data"));
        }
        #[cfg(target_os = "linux")]
        {
            roots.push(home.join(".config/Tabbit Browser"));
            roots.push(home.join(".config/Tabbit/User Data"));
        }
    }
    let mut found = Vec::new();
    for root in roots {
        for rel in ["Default/Cookies", "Network/Cookies", "Cookies"] {
            let p = root.join(rel);
            if p.is_file() {
                if !found.contains(&p) {
                    found.push(p);
                }
                break;
            }
        }
    }
    found
}

fn extract_cookies_from_store(store_path: &Path) -> Result<Vec<(String, String)>> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = store_path;
        return Err(AppError::invalid(
            "当前系统暂不支持直接解密 Tabbit 浏览器数据库，请粘贴 token 导入。",
        ));
    }
    #[cfg(target_os = "macos")]
    {
        let temp_dir = std::env::temp_dir().join(format!("nexus-tabbit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir)?;
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(temp_dir.clone());

        let copied = temp_dir.join("Cookies");
        std::fs::copy(store_path, &copied)?;
        for suffix in ["-wal", "-shm"] {
            let mut src_os = store_path.as_os_str().to_os_string();
            src_os.push(suffix);
            let src_p = PathBuf::from(src_os);
            if src_p.is_file() {
                let mut dst_os = copied.as_os_str().to_os_string();
                dst_os.push(suffix);
                let _ = std::fs::copy(src_p, PathBuf::from(dst_os));
            }
        }

        let is_cn_build = store_path.to_string_lossy().contains("Tabbit Browser");
        let services = if is_cn_build {
            ["Tabbit Browser Safe Storage", "Tabbit Safe Storage"]
        } else {
            ["Tabbit Safe Storage", "Tabbit Browser Safe Storage"]
        };

        let conn = rusqlite::Connection::open_with_flags(
            &copied,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|e| AppError::internal(format!("打开临时 Cookie 副本失败：{e}")))?;

        let mut results = Vec::new();
        let mut cached_pw: Option<String> = None;

        for host in ["web.tabbit.com", "web.tabbit.ai"] {
            let mut stmt = conn
                .prepare("SELECT name, value, encrypted_value FROM cookies WHERE host_key = ?1 AND name IN ('token', 'user_id')")
                .map_err(|e| AppError::internal(format!("查询 Cookie 表失败：{e}")))?;
            let rows: Vec<(String, String, Vec<u8>)> = stmt
                .query_map([host], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| AppError::internal(format!("读取 Cookie 行失败：{e}")))?
                .filter_map(|r| r.ok())
                .collect();

            let Some((_, tok_plain, tok_enc)) = rows.iter().find(|(n, _, _)| n == "token") else {
                continue;
            };
            let token_val = if tok_plain.starts_with("ey") {
                tok_plain.clone()
            } else {
                if cached_pw.is_none() {
                    cached_pw = Some(read_macos_keychain_password(&services)?);
                }
                decrypt_chromium_cookie(tok_enc, cached_pw.as_deref().unwrap_or(""), host)?
            };
            let uid_val = rows
                .iter()
                .find(|(n, _, _)| n == "user_id")
                .and_then(|(_, v, enc)| {
                    if !v.is_empty() {
                        Some(v.clone())
                    } else if !enc.is_empty() {
                        cached_pw
                            .as_deref()
                            .and_then(|pw| decrypt_chromium_cookie(enc, pw, host).ok())
                    } else {
                        None
                    }
                });

            let mut parts = vec![format!("token={token_val}")];
            if let Some(u) = uid_val.filter(|s| !s.is_empty()) {
                parts.push(format!("user_id={u}"));
                parts.push(format!("SAPISID={u}"));
            }
            parts.push("managed=tab_browser".to_string());
            results.push((format!("https://{host}"), parts.join("; ")));
        }
        Ok(results)
    }
}

#[cfg(target_os = "macos")]
fn read_macos_keychain_password(services: &[&str]) -> Result<String> {
    for svc in services {
        let out = std::process::Command::new("security")
            .args(["find-generic-password", "-s", svc, "-w"])
            .output()
            .map_err(|e| AppError::internal(format!("调用 macOS 钥匙串命令失败：{e}")))?;
        if out.status.success() {
            let pw = String::from_utf8_lossy(&out.stdout)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if !pw.is_empty() {
                return Ok(pw);
            }
        }
    }
    Err(AppError::new(
        ErrorCode::AccountNotFound,
        "未在 macOS 登录钥匙串中找到 Tabbit Safe Storage 密码，请确认已打开并登录 Tabbit 浏览器，或改用粘贴 token 方式。",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;
    use serde_json::json;

    #[tokio::test]
    async fn tabbit_import_quota_and_checkin_work_offline() {
        let app = axum::Router::new()
            .route(
                "/api/commerce/quota/v1/usage",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "usage_percentage": "24.5%",
                        "cycle_start_date": "2026.12.01",
                        "cycle_end_date": "2026.12.08"
                    }))
                }),
            )
            .route(
                "/proxy/v0/user/base-info",
                axum::routing::get(|| async {
                    axum::Json(json!({ "data": { "nickname": "TabbitTester" } }))
                }),
            )
            .route(
                "/proxy/v1/model_config/models",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "models": [
                            { "display_name": "Default", "hidden": false },
                            { "display_name": "DeepSeek-V4.1-Flash", "hidden": false }
                        ]
                    }))
                }),
            )
            .route(
                "/api/commerce/activity/v1/sign-in/status",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "results": [{
                            "scene_code": "desktop_pet",
                            "activity_open": true,
                            "signed_today": false,
                            "signed_days": 2
                        }]
                    }))
                }),
            )
            .route(
                "/api/commerce/activity/v1/sign-in",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "results": [{
                            "scene_code": "desktop_pet",
                            "sign_in_result": "signed",
                            "signed_days": 3
                        }]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = TabbitService::with_test_site(db, secrets, format!("http://{addr}"));

        let acct = svc
            .import_cookie_or_json(
                "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyLTk5In0.sig",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(acct.display_name.as_deref(), Some("TabbitTester"));
        assert_eq!(acct.usage.as_ref().unwrap().used_percent, 24.5);
        assert_eq!(acct.models, vec!["Default", "DeepSeek-V4.1-Flash"]);

        let checked = svc.checkin(acct.id.as_str()).await.unwrap();
        assert_eq!(checked.checkin.as_ref().unwrap().outcome, "claimed");
        assert_eq!(checked.checkin.as_ref().unwrap().streak_days, Some(3));
    }
}
