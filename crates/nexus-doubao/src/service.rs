//! 豆包工作账号服务：Cookie 导入、手机豆包扫码登录、剩余额度查询与每日签到。

use crate::protocol::{
    default_query_params, parse_cookie_input, parse_quota_payload, CHAT_UA, CHECKIN_URL,
    QR_CHECK_URL, QR_GET_URL, QUOTA_URL,
};
use nexus_core::{now_iso, AppError, DoubaoAccountId, ErrorCode, Result, Secret};
use nexus_store::keys::{doubao_secret, DoubaoSecret};
use nexus_store::{Db, SecretStore, SqlExt};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoubaoStatus {
    Active,
    NeedsLogin,
    Dead,
}

impl DoubaoStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "active" => Self::Active,
            "dead" => Self::Dead,
            _ => Self::NeedsLogin,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::NeedsLogin => "needs_login",
            Self::Dead => "dead",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoQuotaGroup {
    pub name: String,
    pub total: f64,
    pub used: f64,
    pub percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoUsageSnapshot {
    pub total: f64,
    pub used: f64,
    pub remaining: f64,
    pub percent: f64,
    #[serde(default)]
    pub groups: Vec<DoubaoQuotaGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin_days: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoCheckinResult {
    pub id: String,
    pub status: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoAccount {
    pub id: DoubaoAccountId,
    pub account_ref: String,
    pub display_name: Option<String>,
    pub device_id: String,
    pub web_id: Option<String>,
    pub status: DoubaoStatus,
    pub enabled: bool,
    pub note: Option<String>,
    pub label: String,
    pub usage: Option<DoubaoUsageSnapshot>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl DoubaoAccount {
    pub fn usable(&self) -> bool {
        self.enabled && self.status == DoubaoStatus::Active
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoImportReport {
    pub scanned_paths: Vec<String>,
    pub imported: Vec<DoubaoAccount>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoQrSession {
    pub id: String,
    /// `waiting` | `scanned` | `confirmed` | `expired` | `canceled`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qrcode_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<DoubaoAccount>,
}

struct PendingQr {
    token: String,
    status: String,
    image: Option<String>,
    qrcode_url: Option<String>,
    created_at: Instant,
}

fn normalize_proxy(proxy_url: Option<String>) -> Option<String> {
    proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(proxy_url: Option<&str>, follow_redirects: bool) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .redirect(if follow_redirects {
            reqwest::redirect::Policy::limited(5)
        } else {
            reqwest::redirect::Policy::none()
        });
    if let Some(url) = proxy_url {
        if let Ok(proxy) = reqwest::Proxy::all(url) {
            let proxy = proxy.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
            builder = builder.no_proxy().proxy(proxy);
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

pub struct DoubaoService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    no_redirect_http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    qr_sessions: Mutex<HashMap<String, PendingQr>>,
}

impl DoubaoService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_http_client(None, true)),
            no_redirect_http: RwLock::new(build_http_client(None, false)),
            proxy_url: RwLock::new(None),
            qr_sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_proxy(&self, proxy_url: Option<String>) {
        let clean = normalize_proxy(proxy_url);
        {
            let cur = self.proxy_url.read().unwrap_or_else(|e| e.into_inner());
            if *cur == clean {
                return;
            }
        }
        *self.http.write().unwrap_or_else(|e| e.into_inner()) =
            build_http_client(clean.as_deref(), true);
        *self
            .no_redirect_http
            .write()
            .unwrap_or_else(|e| e.into_inner()) = build_http_client(clean.as_deref(), false);
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn no_redirect_client(&self) -> reqwest::Client {
        self.no_redirect_http
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn list(&self) -> Result<Vec<DoubaoAccount>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, display_name, device_id, web_id, status, enabled, note,
                        usage_json, last_checked_at, last_error, created_at, updated_at
                 FROM doubao_accounts ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                let id = DoubaoAccountId::from_raw(row.get::<_, String>(0)?);
                let account_ref: String = row.get(1)?;
                let display_name: Option<String> = row.get(2)?;
                let device_id: String = row.get(3)?;
                let web_id: Option<String> = row.get(4)?;
                let status = DoubaoStatus::parse(&row.get::<_, String>(5)?);
                let enabled = row.get::<_, i64>(6)? != 0;
                let note: Option<String> = row.get(7)?;
                let usage_raw: Option<String> = row.get(8)?;
                let usage = usage_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<DoubaoUsageSnapshot>(s).ok());
                let label = display_name
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| account_ref.clone());
                Ok(DoubaoAccount {
                    id,
                    account_ref,
                    display_name,
                    device_id,
                    web_id,
                    status,
                    enabled,
                    note,
                    label,
                    usage,
                    last_checked_at: row.get(9)?,
                    last_error: row.get(10)?,
                    created_at: row.get(11)?,
                    updated_at: row.get(12)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn get(&self, id: &DoubaoAccountId) -> Result<DoubaoAccount> {
        self.list()?
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "找不到这个豆包工作账号。"))
    }

    pub fn cookie(&self, id: &str) -> Result<Secret> {
        let aid = DoubaoAccountId::from_raw(id);
        self.secrets
            .require(&doubao_secret(&aid, DoubaoSecret::Cookie))
    }

    pub fn import_cookie(
        &self,
        raw_cookie: &str,
        display_name: Option<String>,
        note: Option<String>,
    ) -> Result<DoubaoAccount> {
        let parsed = parse_cookie_input(raw_cookie).map_err(|msg| {
            AppError::new(ErrorCode::InvalidInput, msg).with_hint(
                "可用手机豆包扫码登录，或在已登录的 www.doubao.com 网页请求头里复制整段 Cookie。",
            )
        })?;
        let display_name = display_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or(parsed.name_hint);
        let note = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();

        let existing: Option<String> = self.db.with(|conn| {
            conn.query_row(
                "SELECT id FROM doubao_accounts WHERE account_ref = ?1",
                [&parsed.account_ref],
                |r| r.get(0),
            )
            .optional()
        })?;
        let id = existing.map(DoubaoAccountId::from_raw).unwrap_or_default();

        self.db.tx(|tx| {
            tx.execute(
                "INSERT INTO doubao_accounts
                   (id, account_ref, display_name, device_id, web_id, status, enabled, note, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'active', 1, ?6, ?7, ?7)
                 ON CONFLICT(account_ref) DO UPDATE SET
                   display_name = COALESCE(excluded.display_name, doubao_accounts.display_name),
                   device_id = excluded.device_id,
                   web_id = COALESCE(excluded.web_id, doubao_accounts.web_id),
                   status = 'active',
                   note = COALESCE(excluded.note, doubao_accounts.note),
                   last_error = NULL,
                   updated_at = excluded.updated_at",
                params![
                    id.as_str(),
                    parsed.account_ref,
                    display_name,
                    parsed.device_id,
                    parsed.web_id,
                    note,
                    now
                ],
            )
            .sql()?;
            Ok(())
        })?;
        self.secrets.set(
            &doubao_secret(&id, DoubaoSecret::Cookie),
            &Secret::new(parsed.cookie),
        )?;
        self.get(&id)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<DoubaoAccount> {
        let aid = DoubaoAccountId::from_raw(id);
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE doubao_accounts SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                params![enabled as i64, now, aid.as_str()],
            )
        })?;
        self.get(&aid)
    }

    pub fn set_note(&self, id: &str, note: Option<String>) -> Result<DoubaoAccount> {
        let aid = DoubaoAccountId::from_raw(id);
        let clean = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE doubao_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean, now, aid.as_str()],
            )
        })?;
        self.get(&aid)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        let aid = DoubaoAccountId::from_raw(id);
        let _ = self
            .secrets
            .delete(&doubao_secret(&aid, DoubaoSecret::Cookie));
        self.db.with(|conn| {
            conn.execute("DELETE FROM doubao_accounts WHERE id = ?1", [aid.as_str()])?;
            Ok(())
        })
    }

    pub fn mark_auth_failed(&self, id: &str, message: &str) -> Result<()> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE doubao_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                params![message, now, id],
            )?;
            Ok(())
        })
    }

    /// 发起手机豆包扫码登录，返回二维码图片（`data:image/png;base64,...`）。
    pub async fn start_qr_login(&self) -> Result<DoubaoQrSession> {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|_| "0".into());
        let mut url = reqwest::Url::parse(QR_GET_URL).expect("valid qr url");
        {
            let mut qp = url.query_pairs_mut();
            for (k, v) in qr_passport_params(&ts) {
                qp.append_pair(k, v);
            }
        }
        let resp = self
            .client()
            .get(url)
            .header(reqwest::header::USER_AGENT, CHAT_UA)
            .header(reqwest::header::REFERER, "https://www.doubao.com/")
            .send()
            .await
            .map_err(|e| AppError::network(format!("请求豆包登录二维码失败：{e}")))?;
        let raw = resp
            .text()
            .await
            .map_err(|e| AppError::network(format!("读取二维码响应失败：{e}")))?;
        let payload: Value = serde_json::from_str(&raw)
            .map_err(|e| AppError::network(format!("二维码接口返回格式异常：{e}")))?;
        let data = payload.get("data").unwrap_or(&Value::Null);
        let err_code = data.get("error_code").and_then(Value::as_i64).unwrap_or(0);
        let token = data
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                data.get("qrcode")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        let Some(token) = token.filter(|_| err_code == 0) else {
            let msg = data
                .get("description")
                .or_else(|| payload.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("豆包未返回登录二维码");
            return Err(AppError::network(format!("生成豆包二维码失败：{msg}")));
        };
        let raw_img = data
            .get("base64_image")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                data.get("qrcode")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(|s| {
                if s.starts_with("data:image/") {
                    s.to_string()
                } else {
                    format!("data:image/png;base64,{s}")
                }
            });
        let qrcode_url = data
            .get("qrcode_index_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        {
            let mut map = self.qr_sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, v| v.created_at.elapsed() < Duration::from_secs(600));
            map.insert(
                id.clone(),
                PendingQr {
                    token: token.to_string(),
                    status: "waiting".into(),
                    image: raw_img.clone(),
                    qrcode_url: qrcode_url.clone(),
                    created_at: Instant::now(),
                },
            );
        }
        Ok(DoubaoQrSession {
            id,
            status: "waiting".into(),
            image: raw_img,
            qrcode_url,
            message: None,
            account: None,
        })
    }

    /// 轮询手机豆包扫码登录状态；用户在手机确认后自动入库并返回账号。
    pub async fn poll_qr_login(
        &self,
        session_id: &str,
        note: Option<String>,
    ) -> Result<DoubaoQrSession> {
        let (token, prev_status, image, qrcode_url) = {
            let map = self.qr_sessions.lock().unwrap_or_else(|e| e.into_inner());
            let Some(s) = map.get(session_id) else {
                return Err(AppError::new(
                    ErrorCode::InvalidInput,
                    "二维码已过期，请重新生成。",
                ));
            };
            (
                s.token.clone(),
                s.status.clone(),
                s.image.clone(),
                s.qrcode_url.clone(),
            )
        };

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|_| "0".into());
        let mut url = reqwest::Url::parse(QR_CHECK_URL).expect("valid qr check url");
        {
            let mut qp = url.query_pairs_mut();
            for (k, v) in qr_passport_params(&ts) {
                qp.append_pair(k, v);
            }
            qp.append_pair("token", &token);
        }

        let resp = self
            .no_redirect_client()
            .get(url)
            .header(reqwest::header::USER_AGENT, CHAT_UA)
            .header(reqwest::header::REFERER, "https://www.doubao.com/")
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询扫码状态失败：{e}")))?;

        let mut cookies = collect_set_cookies(resp.headers());
        let raw = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let data = payload.get("data").unwrap_or(&Value::Null);
        let raw_status = data
            .get("status")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        let status = map_qr_status(&raw_status)
            .unwrap_or(&prev_status)
            .to_string();
        let redirect_url = data
            .get("redirect_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut imported_account = None;
        let mut message = data
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if status == "confirmed" {
            if let Some(ref redir) = redirect_url {
                if let Ok(extra) = self.follow_official_redirect_cookies(redir).await {
                    cookies.extend(extra);
                }
            }
            let joined = merge_cookie_pairs(&cookies);
            if !joined.is_empty() {
                match self.import_cookie(&joined, None, note) {
                    Ok(acct) => {
                        let _ = self.refresh_quota(acct.id.as_str()).await;
                        let refreshed = self.get(&acct.id).unwrap_or(acct);
                        imported_account = Some(refreshed);
                        let mut map = self.qr_sessions.lock().unwrap_or_else(|e| e.into_inner());
                        map.remove(session_id);
                    }
                    Err(err) => {
                        message = Some(err.message);
                    }
                }
            } else {
                message = Some("扫码确认成功，但未收到登录 Cookie，请重试或粘贴 Cookie。".into());
            }
        } else {
            let mut map = self.qr_sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get_mut(session_id) {
                slot.status = status.clone();
            }
        }

        Ok(DoubaoQrSession {
            id: session_id.to_string(),
            status,
            image,
            qrcode_url,
            message,
            account: imported_account,
        })
    }

    async fn follow_official_redirect_cookies(
        &self,
        initial_url: &str,
    ) -> std::result::Result<Vec<(String, String)>, String> {
        let mut current = reqwest::Url::parse(initial_url).map_err(|e| e.to_string())?;
        let mut all = Vec::new();
        for _ in 0..5 {
            if current.scheme() != "https" || !is_allowed_doubao_redirect_host(current.host_str()) {
                return Err("拒绝跳转到非豆包官方域名".into());
            }
            let cookie_header = merge_cookie_pairs(&all);
            let mut req = self
                .no_redirect_client()
                .get(current.clone())
                .header(reqwest::header::USER_AGENT, CHAT_UA)
                .header(reqwest::header::REFERER, "https://www.doubao.com/");
            if !cookie_header.is_empty() {
                req = req.header(reqwest::header::COOKIE, cookie_header);
            }
            let resp = req.send().await.map_err(|e| e.to_string())?;
            all.extend(collect_set_cookies(resp.headers()));
            if resp.status().is_redirection() {
                if let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    if let Ok(next) = current.join(loc) {
                        current = next;
                        continue;
                    }
                }
            }
            break;
        }
        Ok(all)
    }

    /// 查询该豆包账号的剩余工作额度并写回 `usage_json`。
    pub async fn refresh_quota(&self, id: &str) -> Result<DoubaoAccount> {
        let aid = DoubaoAccountId::from_raw(id);
        let acct = self.get(&aid)?;
        let cookie = self.cookie(id)?;

        let mut url = reqwest::Url::parse(QUOTA_URL).expect("valid quota url");
        {
            let mut qp = url.query_pairs_mut();
            for (k, v) in default_query_params(&acct.device_id, acct.web_id.as_deref()) {
                qp.append_pair(k, &v);
            }
        }
        let resp = self
            .client()
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::REFERER, "https://www.doubao.com/")
            .header(reqwest::header::USER_AGENT, CHAT_UA)
            .header(reqwest::header::COOKIE, cookie.expose())
            .body("{}")
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询豆包额度失败：{e}")))?;

        let status = resp.status().as_u16();
        let raw = resp.text().await.unwrap_or_default();
        if status == 401 || status == 403 {
            let _ = self.mark_auth_failed(id, "Cookie 已过期，请重新扫码或粘贴 Cookie");
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "豆包登录态已过期，请重新扫码或粘贴 Cookie。",
            ));
        }
        if status != 200 {
            return Err(AppError::network(format!("豆包额度接口返回 HTTP {status}")));
        }

        let payload: Value = serde_json::from_str(&raw)
            .map_err(|e| AppError::network(format!("解析豆包额度失败：{e}")))?;
        if let Some(code) = payload.get("code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = payload
                    .get("message")
                    .or_else(|| payload.get("msg"))
                    .and_then(Value::as_str)
                    .unwrap_or("豆包额度接口返回错误");
                let lower = msg.to_ascii_lowercase();
                if matches!(code, 401 | 403 | 10003)
                    || lower.contains("login")
                    || msg.contains("登录")
                    || msg.contains("未授权")
                {
                    let _ = self.mark_auth_failed(id, msg);
                    return Err(AppError::new(
                        ErrorCode::Unauthorized,
                        format!("豆包登录态已过期：{msg}"),
                    ));
                }
                return Err(AppError::upstream(format!(
                    "查询豆包额度失败（{code}）：{msg}"
                )));
            }
        }
        let parsed = parse_quota_payload(&payload);
        let mut prev = acct.usage.unwrap_or_default();
        prev.total = parsed.total;
        prev.used = parsed.used;
        prev.remaining = parsed.remaining;
        prev.percent = parsed.percent;
        prev.groups = parsed
            .groups
            .into_iter()
            .map(|g| DoubaoQuotaGroup {
                name: g.name,
                total: g.total,
                used: g.used,
                percent: g.percent,
                end_time: g.end_time,
            })
            .collect();
        let usage_json = serde_json::to_string(&prev).unwrap_or_default();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE doubao_accounts
                 SET status = 'active', last_error = NULL, usage_json = ?1, last_checked_at = ?2, updated_at = ?2
                 WHERE id = ?3",
                params![usage_json, now, aid.as_str()],
            )
        })?;
        self.get(&aid)
    }

    /// 执行一次豆包工作模式每日签到（幂等），领取赠送积分并刷新额度。
    pub async fn checkin(&self, id: &str) -> Result<DoubaoCheckinResult> {
        let aid = DoubaoAccountId::from_raw(id);
        let acct = self.get(&aid)?;
        let cookie = self.cookie(id)?;

        let mut url = reqwest::Url::parse(CHECKIN_URL).expect("valid checkin url");
        {
            let mut qp = url.query_pairs_mut();
            for (k, v) in default_query_params(&acct.device_id, acct.web_id.as_deref()) {
                qp.append_pair(k, &v);
            }
        }
        let resp = self
            .client()
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::REFERER, "https://www.doubao.com/")
            .header(reqwest::header::USER_AGENT, CHAT_UA)
            .header(reqwest::header::COOKIE, cookie.expose())
            .json(&json!({ "scene": "pc_incentive_task_mvp_v3" }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("请求豆包签到失败：{e}")))?;

        let status_code = resp.status().as_u16();
        let raw = resp.text().await.unwrap_or_default();
        if status_code == 401 || status_code == 403 {
            let _ = self.mark_auth_failed(id, "Cookie 已过期，请重新登录");
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "豆包登录态已过期，请重新扫码或粘贴 Cookie。",
            ));
        }

        let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let data = payload.get("data").unwrap_or(&Value::Null);
        let idempotent = data
            .get("idempotent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let checked_in = data
            .get("checked_in")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let days = data
            .get("continuous_days")
            .and_then(Value::as_u64)
            .filter(|&d| d > 0)
            .map(|d| d as u32);
        let reward_amt = data
            .get("reward_amount")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let reward = (reward_amt > 0).then(|| format!("{reward_amt} 积分"));
        let msg_text = format!(
            "{}{}",
            payload.get("message").and_then(Value::as_str).unwrap_or(""),
            payload.get("msg").and_then(Value::as_str).unwrap_or("")
        );

        let (st, msg) = if status_code == 200 && code == 0 && idempotent {
            ("already".to_string(), "今日已签到".to_string())
        } else if status_code == 200 && code == 0 && checked_in {
            ("ok".to_string(), "签到成功".to_string())
        } else if msg_text.contains("already") || msg_text.contains("已签到") {
            ("already".to_string(), "今日已签到".to_string())
        } else if code == 710_010_702 {
            (
                "no_campaign".to_string(),
                "当前账号暂无签到活动".to_string(),
            )
        } else {
            let detail = if msg_text.trim().is_empty() {
                format!("签到未通过（状态 {status_code}）")
            } else {
                msg_text.trim().chars().take(120).collect()
            };
            ("error".to_string(), detail)
        };

        let mut snap = acct.usage.unwrap_or_default();
        snap.checkin_status = Some(st.clone());
        snap.checkin_message = Some(msg.clone());
        if days.is_some() {
            snap.checkin_days = days;
        }
        let snap_json = serde_json::to_string(&snap).unwrap_or_default();
        let now = now_iso();
        let _ = self.db.with(|conn| {
            conn.execute(
                "UPDATE doubao_accounts SET usage_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![snap_json, now, aid.as_str()],
            )
        });
        if st == "ok" || st == "already" {
            let _ = self.refresh_quota(id).await;
        }

        Ok(DoubaoCheckinResult {
            id: aid.as_str().to_string(),
            status: st,
            message: msg,
            reward,
            days,
        })
    }

    /// 扫描本机已安装并登录的豆包 / 豆包工作桌面客户端 Cookie 数据库，只读拷贝副本后解密导入。
    pub async fn scan_local_sessions(&self) -> Result<DoubaoImportReport> {
        let stores = local_doubao_cookie_stores();
        let mut scanned_paths = Vec::new();
        let mut imported = Vec::new();

        for store_path in stores {
            if !store_path.is_file() {
                continue;
            }
            scanned_paths.push(store_path.display().to_string());
            let Ok(cookie_headers) = extract_doubao_cookies_from_store(&store_path) else {
                continue;
            };
            for (name_hint, cookie_header) in cookie_headers {
                if let Ok(acct) = self.import_cookie(&cookie_header, name_hint, None) {
                    let id_str = acct.id.as_str().to_string();
                    let refreshed = self.refresh_quota(&id_str).await.unwrap_or(acct);
                    imported.push(refreshed);
                }
            }
        }

        Ok(DoubaoImportReport {
            scanned_paths,
            imported,
        })
    }
}

fn local_doubao_cookie_stores() -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut roots = Vec::new();
    for env_key in ["DOUBAO_USER_DATA_DIR", "DOUBAO_WORK_USER_DATA_DIR"] {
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
            roots.push(home.join("Library/Application Support/DoubaoWork"));
            roots.push(home.join("Library/Application Support/Doubao Work"));
            roots.push(home.join("Library/Application Support/Doubao"));
            roots.push(home.join("Library/Application Support/Doubao/User Data"));
            roots.push(home.join("Library/Application Support/Doubao Browser"));
            roots.push(home.join("Library/Application Support/Samantha"));
        }
        #[cfg(target_os = "windows")]
        {
            let local = std::env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Local"));
            let roaming = std::env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Roaming"));
            roots.push(local.join("DoubaoWork/User Data"));
            roots.push(local.join("Doubao/User Data"));
            roots.push(roaming.join("DoubaoWork"));
            roots.push(roaming.join("Doubao"));
        }
        #[cfg(target_os = "linux")]
        {
            roots.push(home.join(".config/DoubaoWork"));
            roots.push(home.join(".config/Doubao"));
        }
    }
    let mut found = Vec::new();
    for root in roots {
        for rel in [
            "Default/Network/Cookies",
            "Default/Cookies",
            "Network/Cookies",
            "Cookies",
            "Profile 1/Network/Cookies",
            "Profile 1/Cookies",
        ] {
            let p = root.join(rel);
            if p.is_file() && !found.contains(&p) {
                found.push(p);
            }
        }
    }
    found
}

fn decrypt_doubao_chromium_cookie(raw: &[u8], password: &str, host_key: &str) -> Result<String> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit};
    use sha2::{Digest, Sha256};

    if raw.len() < 3 || (&raw[..3] != b"v10" && &raw[..3] != b"v11") {
        return String::from_utf8(raw.to_vec())
            .map_err(|_| AppError::invalid("豆包本机 Cookie 不是可读文本。"));
    }
    let ciphertext = &raw[3..];
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(AppError::invalid("豆包加密 Cookie 长度异常。"));
    }
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    let iv = [0x20u8; 16];
    let mut buf = ciphertext.to_vec();
    let dec = cbc::Decryptor::<aes::Aes128>::new((&key).into(), (&iv).into());
    let decrypted = dec
        .decrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut buf)
        .map_err(|_| AppError::invalid("解密豆包本机 Cookie 失败。"))?;

    let pad = *decrypted.last().unwrap_or(&0) as usize;
    let unpadded = if (1..=16).contains(&pad) && pad <= decrypted.len() {
        &decrypted[..decrypted.len() - pad]
    } else {
        decrypted
    };

    let host_hash = Sha256::digest(host_key.as_bytes());
    let alt_hash = Sha256::digest(host_key.trim_start_matches('.').as_bytes());
    let payload = if unpadded.len() > 32
        && (unpadded[..32] == host_hash[..] || unpadded[..32] == alt_hash[..])
    {
        &unpadded[32..]
    } else {
        unpadded
    };
    String::from_utf8(payload.to_vec())
        .map_err(|_| AppError::invalid("解密后的豆包 Cookie 不是有效文本。"))
}

fn extract_doubao_cookies_from_store(
    store_path: &std::path::Path,
) -> Result<Vec<(Option<String>, String)>> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = store_path;
        return Err(AppError::invalid(
            "当前系统暂不支持直接解密豆包客户端数据库，请使用手机扫码或粘贴网页 Cookie。",
        ));
    }
    #[cfg(target_os = "macos")]
    {
        use std::path::PathBuf;
        let temp_dir = std::env::temp_dir().join(format!("nexus-doubao-{}", uuid::Uuid::new_v4()));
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

        let lossy = store_path.to_string_lossy();
        let label_hint = if lossy.contains("DoubaoWork") || lossy.contains("Doubao Work") {
            Some("豆包工作客户端".to_string())
        } else {
            Some("豆包客户端".to_string())
        };
        let services: &[&str] = if lossy.contains("DoubaoWork") || lossy.contains("Doubao Work") {
            &[
                "DoubaoWork Safe Storage",
                "Doubao Work Safe Storage",
                "Doubao Safe Storage",
                "Samantha Safe Storage",
            ]
        } else {
            &[
                "Doubao Safe Storage",
                "Doubao Browser Safe Storage",
                "DoubaoWork Safe Storage",
                "Samantha Safe Storage",
            ]
        };

        let conn = rusqlite::Connection::open_with_flags(
            &copied,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|e| AppError::internal(format!("打开临时豆包 Cookie 副本失败：{e}")))?;

        let mut stmt = conn
            .prepare("SELECT host_key, name, value, encrypted_value FROM cookies WHERE host_key LIKE '%doubao.com'")
            .map_err(|e| AppError::internal(format!("查询豆包 Cookie 表失败：{e}")))?;
        let rows: Vec<(String, String, String, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| AppError::internal(format!("读取豆包 Cookie 行失败：{e}")))?
            .filter_map(|r| r.ok())
            .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut cached_pw: Option<String> = None;
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (host_key, name, plain, enc) in rows {
            let val = if !plain.is_empty() {
                plain
            } else if !enc.is_empty() {
                if cached_pw.is_none() {
                    cached_pw = read_doubao_macos_keychain_password(services).ok();
                }
                let Some(ref pw) = cached_pw else {
                    continue;
                };
                let Ok(dec) = decrypt_doubao_chromium_cookie(&enc, pw, &host_key) else {
                    continue;
                };
                dec
            } else {
                continue;
            };
            if !val.trim().is_empty() {
                pairs.push((name, val));
            }
        }

        let has_session = pairs.iter().any(|(k, _)| {
            matches!(
                k.as_str(),
                "sessionid" | "sessionid_ss" | "sid_tt" | "ssid_ucp_v1"
            )
        });
        if !has_session {
            return Ok(Vec::new());
        }
        Ok(vec![(label_hint, merge_cookie_pairs(&pairs))])
    }
}

#[cfg(target_os = "macos")]
fn read_doubao_macos_keychain_password(services: &[&str]) -> Result<String> {
    for svc in services {
        let out = std::process::Command::new("security")
            .args(["find-generic-password", "-s", svc, "-w"])
            .output()
            .map_err(|e| AppError::internal(format!("读取系统钥匙串失败：{e}")))?;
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
        "未在钥匙串中找到豆包客户端密码。",
    ))
}

fn qr_passport_params(ts: &str) -> [(&'static str, &str); 13] {
    [
        ("aid", "497858"),
        ("language", "zh"),
        ("account_app_language", "zh-CN"),
        ("next", "https://www.doubao.com"),
        ("is_from_ttaccountsdk", "1"),
        ("passport_jssdk_version", "4.4.6"),
        ("passport_jssdk_type", "normal"),
        ("account_sdk_source", "web"),
        ("device_platform", "web"),
        ("os_type", "1"),
        ("terminal_type", "2"),
        ("multi_login", "1"),
        ("ts", ts),
    ]
}

fn map_qr_status(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "new" | "1" | "0" | "waiting" => Some("waiting"),
        "scanning" | "scanned" | "2" | "5" => Some("scanned"),
        "confirmed" | "success" | "3" | "6" => Some("confirmed"),
        "expired" | "4" | "7" => Some("expired"),
        "canceled" | "cancelled" | "8" => Some("canceled"),
        _ => None,
    }
}

fn is_allowed_doubao_redirect_host(host: Option<&str>) -> bool {
    let Some(h) = host.map(|s| s.trim_end_matches('.').to_ascii_lowercase()) else {
        return false;
    };
    h == "doubao.com"
        || h.ends_with(".doubao.com")
        || h == "bytedance.com"
        || h.ends_with(".bytedance.com")
}

fn collect_set_cookies(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(s) = val.to_str() else { continue };
        let Some(first) = s.split(';').next() else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if !k.is_empty() && !v.is_empty() {
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

fn merge_cookie_pairs(pairs: &[(String, String)]) -> String {
    let mut dedup: Vec<(String, String)> = Vec::new();
    for (k, v) in pairs {
        if let Some(slot) = dedup.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.clone();
        } else {
            dedup.push((k.clone(), v.clone()));
        }
    }
    dedup
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    #[test]
    fn doubao_service_imports_cookie_without_leaking_secrets_to_table() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = DoubaoService::new(db.clone(), secrets.clone());

        let acct = svc
            .import_cookie(
                "sessionid=my_secret_session_tok_999; s_v_web_id=verify_111",
                Some("测试工作号".into()),
                Some("日常主力".into()),
            )
            .unwrap();
        assert_eq!(acct.label, "测试工作号");
        assert!(acct.usable());
        assert_eq!(
            svc.cookie(acct.id.as_str()).unwrap().expose(),
            "sessionid=my_secret_session_tok_999; s_v_web_id=verify_111"
        );

        let raw_row: String = db
            .with(|c| {
                c.query_row(
                    "SELECT account_ref || '|' || COALESCE(display_name, '') || '|' || device_id FROM doubao_accounts WHERE id = ?1",
                    [acct.id.as_str()],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert!(
            !raw_row.contains("my_secret_session_tok_999"),
            "业务表不得包含 Cookie 明文"
        );
    }

    #[test]
    fn redirect_host_allowlist_blocks_third_party_domains() {
        assert!(is_allowed_doubao_redirect_host(Some("www.doubao.com")));
        assert!(is_allowed_doubao_redirect_host(Some("sso.bytedance.com")));
        assert!(!is_allowed_doubao_redirect_host(Some(
            "doubao.com.evil.example"
        )));
        assert!(!is_allowed_doubao_redirect_host(Some("127.0.0.1")));
    }

    #[test]
    fn decrypts_doubao_v10_chromium_cookie_with_leading_dot_host() {
        use aes::cipher::{BlockEncryptMut, KeyIvInit};
        use sha2::{Digest, Sha256};

        let password = "doubao-safe-storage-pw";
        let host = ".doubao.com";
        let cookie_val = "doubao_test_val";

        let mut plain = Vec::new();
        plain.extend_from_slice(&Sha256::digest(host.as_bytes()));
        plain.extend_from_slice(cookie_val.as_bytes());
        let pad = 16 - (plain.len() % 16);
        plain.extend(std::iter::repeat_n(pad as u8, pad));

        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
        let iv = [0x20u8; 16];
        let enc = cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into());
        let cipher = enc.encrypt_padded_vec_mut::<aes::cipher::block_padding::NoPadding>(&plain);
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&cipher);

        let out = decrypt_doubao_chromium_cookie(&blob, password, host).unwrap();
        assert_eq!(out, cookie_val);
    }
}
