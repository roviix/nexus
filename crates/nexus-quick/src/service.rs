//! Amazon Quick 账号存储、纯 Rust 浏览器两跳 OAuth 登录、令牌自动续期、本机会话扫描与额度查询。

use crate::protocol::{
    all_static_model_ids, parse_entitlement_usage, parse_profile_usage, QuickStoredSession,
    QuickUsageSnapshot, APP_VERSION, SOCIAL_DATA_PLANE_PROD, SOCIAL_DISCOVERY_PROD,
    SOCIAL_SCOPE_PROD,
};
use base64::Engine;
use nexus_core::{now_iso, AppError, ErrorCode, QuickAccountId, Result, Secret};
use nexus_store::{quick_secret, Db, QuickSecret, SecretStore, SqlExt};
use rand::Rng;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickStatus {
    Active,
    AuthFailed,
    Disabled,
}

impl QuickStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            QuickStatus::Active => "active",
            QuickStatus::AuthFailed => "auth_failed",
            QuickStatus::Disabled => "disabled",
        }
    }

    pub fn from_db(s: &str, enabled: bool) -> Self {
        if !enabled {
            return QuickStatus::Disabled;
        }
        match s {
            "auth_failed" => QuickStatus::AuthFailed,
            "disabled" => QuickStatus::Disabled,
            _ => QuickStatus::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickAccount {
    pub id: QuickAccountId,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_arn: Option<String>,
    pub tenant_url: String,
    pub ws_host: String,
    pub region: String,
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub status: QuickStatus,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub has_refresh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<QuickUsageSnapshot>,
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickLoginSession {
    pub session_id: String,
    pub auth_url: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum QuickLoginPollStatus {
    Pending,
    Complete { account: Box<QuickAccount> },
    Failed { message: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickImportReport {
    pub scanned_paths: Vec<String>,
    pub imported: Vec<QuickAccount>,
}

#[derive(Clone)]
struct PendingQuickLogin {
    nonce: String,
    state: String,
    verifier: String,
    challenge: String,
    redirect_uri: String,
    issuer_url: String,
    tenant_url: String,
    idc_region: String,
    client_id: String,
    client_secret: String,
    outcome: Option<std::result::Result<QuickStoredSession, String>>,
    created_at_epoch: i64,
}

fn build_quick_http_client(proxy_url: Option<&str>) -> reqwest::Client {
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

pub struct QuickService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    logins: Arc<Mutex<HashMap<String, PendingQuickLogin>>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    host_override: Option<String>,
}

impl QuickService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_quick_http_client(None)),
            proxy_url: RwLock::new(None),
            logins: Arc::new(Mutex::new(HashMap::new())),
            refresh_locks: Mutex::new(HashMap::new()),
            host_override: None,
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
            build_quick_http_client(clean.as_deref());
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[cfg(test)]
    pub fn with_test_host(db: Arc<Db>, secrets: Arc<dyn SecretStore>, host: String) -> Self {
        let mut s = Self::new(db, secrets);
        s.host_override = Some(host);
        s
    }

    fn account_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.refresh_locks.lock().unwrap();
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn list(&self) -> Result<Vec<QuickAccount>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, email, display_name, aws_account_id, actor_arn,
                        tenant_url, ws_host, region, device_id, plan, status, enabled, note,
                        has_refresh, access_expires_at, usage_json, last_checked_at, last_error,
                        created_at, updated_at
                 FROM quick_accounts
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], row_to_account)?;
            rows.collect()
        })
    }

    pub fn get(&self, id: &str) -> Result<QuickAccount> {
        self.db
            .read(|conn| {
                conn.query_row(
                    "SELECT id, account_ref, email, display_name, aws_account_id, actor_arn,
                            tenant_url, ws_host, region, device_id, plan, status, enabled, note,
                            has_refresh, access_expires_at, usage_json, last_checked_at, last_error,
                            created_at, updated_at
                     FROM quick_accounts WHERE id = ?1",
                    [id],
                    row_to_account,
                )
                .optional()
            })?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::AccountNotFound,
                    format!("找不到 Amazon Quick 账号：{id}"),
                )
            })
    }

    pub fn find_by_label_or_id(&self, needle: &str) -> Option<QuickAccount> {
        let needle = needle.trim();
        if needle.is_empty() {
            return None;
        }
        self.list().ok()?.into_iter().find(|a| {
            a.id.as_str().eq_ignore_ascii_case(needle)
                || a.label.eq_ignore_ascii_case(needle)
                || a.email
                    .as_deref()
                    .map(|e| e.eq_ignore_ascii_case(needle))
                    .unwrap_or(false)
        })
    }

    /// 启动 Amazon Quick 浏览器 OIDC+PKCE 两跳回环授权。
    pub async fn start_browser_login(&self) -> Result<QuickLoginSession> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| AppError::internal(format!("绑定 Amazon Quick 授权回调端口失败：{e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| AppError::internal(format!("读取回调端口失败：{e}")))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}");

        let nonce = random_b64url(32);
        let state = random_b64url(32);
        let verifier = random_b64url(32);
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let session_id = uuid::Uuid::new_v4().to_string();

        let surface_param = url_encode(&format!("desktop:{nonce}:{port}:{APP_VERSION}"));
        let auth_url = format!("{SOCIAL_DISCOVERY_PROD}?qwSurface={surface_param}");

        {
            let now_epoch = OffsetDateTime::now_utc().unix_timestamp();
            let mut map = self.logins.lock().unwrap();
            map.retain(|_, v| now_epoch - v.created_at_epoch < 660);
            map.insert(
                session_id.clone(),
                PendingQuickLogin {
                    nonce: nonce.clone(),
                    state: state.clone(),
                    verifier: verifier.clone(),
                    challenge: challenge.clone(),
                    redirect_uri: redirect_uri.clone(),
                    issuer_url: String::new(),
                    tenant_url: String::new(),
                    idc_region: "us-east-1".to_string(),
                    client_id: String::new(),
                    client_secret: String::new(),
                    outcome: None,
                    created_at_epoch: now_epoch,
                },
            );
        }

        let logins_ref = self.logins.clone();
        let http = self.http_client();
        let sid_clone = session_id.clone();

        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
            loop {
                let Ok(Ok((mut stream, _))) =
                    tokio::time::timeout_at(deadline, listener.accept()).await
                else {
                    break;
                };
                let mut buf = vec![0u8; 16 * 1024];
                let Ok(n) = stream.read(&mut buf).await else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                if target.starts_with("/favicon") {
                    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
                    continue;
                }

                // Hop 1: /callback?nonce=...&issuerUrl=...&tenantUrl=...&idcRegion=...
                if target.starts_with("/callback") {
                    let q = parse_query_map(target);
                    let hop1_res = handle_quick_hop1(&http, &logins_ref, &sid_clone, &q).await;
                    match hop1_res {
                        Ok(authorize_url) => {
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {authorize_url}\r\nCache-Control: no-store\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        Err(msg) => {
                            if let Some(entry) = logins_ref.lock().unwrap().get_mut(&sid_clone) {
                                entry.outcome = Some(Err(msg.clone()));
                            }
                            let html = quick_page(false, "Amazon Quick 登录未完成", &msg);
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                                html.len(),
                                html
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            break;
                        }
                    }
                    continue;
                }

                // Hop 2: /?code=...&state=...
                let q = parse_query_map(target);
                if q.contains_key("code") || q.contains_key("error") {
                    match handle_quick_hop2(&http, &logins_ref, &sid_clone, &q).await {
                        Ok(sess) => {
                            let who = if !sess.email.is_empty() {
                                sess.email.clone()
                            } else {
                                sess.display_name.clone()
                            };
                            if let Some(entry) = logins_ref.lock().unwrap().get_mut(&sid_clone) {
                                entry.outcome = Some(Ok(sess));
                            }
                            let html = quick_page(
                                true,
                                "Amazon Quick 授权成功",
                                &format!("账号 {who} 已连接，请切回应用查看，当前窗口可以关闭。"),
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{}",
                                html.len(),
                                html
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            break;
                        }
                        Err(msg) => {
                            if let Some(entry) = logins_ref.lock().unwrap().get_mut(&sid_clone) {
                                entry.outcome = Some(Err(msg.clone()));
                            }
                            let html = quick_page(false, "Amazon Quick 授权失败", &msg);
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                                html.len(),
                                html
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            break;
                        }
                    }
                } else {
                    let html = quick_page(
                        true,
                        "正在等待浏览器完成登录",
                        "请在刚打开的 Amazon Quick 页面完成授权。",
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });

        Ok(QuickLoginSession {
            session_id,
            auth_url,
            redirect_uri,
        })
    }

    pub async fn poll_browser_login(
        &self,
        session_id: &str,
        note: Option<String>,
    ) -> Result<QuickLoginPollStatus> {
        let outcome = {
            let map = self.logins.lock().unwrap();
            let Some(p) = map.get(session_id) else {
                return Err(AppError::invalid(
                    "登录会话不存在或已过期，请重新点击浏览器登录。",
                ));
            };
            p.outcome.clone()
        };
        match outcome {
            None => Ok(QuickLoginPollStatus::Pending),
            Some(Err(msg)) => {
                self.logins.lock().unwrap().remove(session_id);
                Ok(QuickLoginPollStatus::Failed { message: msg })
            }
            Some(Ok(sess)) => {
                self.logins.lock().unwrap().remove(session_id);
                let acct = self.save_stored_session(sess, None, note)?;
                let _ = self.refresh_quota(acct.id.as_str()).await;
                Ok(QuickLoginPollStatus::Complete {
                    account: Box::new(self.get(acct.id.as_str())?),
                })
            }
        }
    }

    /// 扫描本机已有的 `oauth-sessions.json`（兼容 Magpie `aws-quick` 配置目录）一键导入。
    pub async fn scan_local_sessions(&self) -> Result<QuickImportReport> {
        let paths = local_quick_session_files();
        let mut scanned_paths = Vec::new();
        let mut imported = Vec::new();

        for p in paths {
            if !p.is_file() {
                continue;
            }
            scanned_paths.push(p.display().to_string());
            let Ok(raw) = std::fs::read_to_string(&p) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if let Some(accounts_obj) = v.get("accounts").and_then(Value::as_object) {
                for (_, entry) in accounts_obj {
                    if let Ok(sess) = parse_flexible_session_json(entry) {
                        let dev_id = entry
                            .get("device_id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        if let Ok(acct) = self.save_stored_session(sess, dev_id, None) {
                            let _ = self.refresh_quota(acct.id.as_str()).await;
                            imported.push(self.get(acct.id.as_str()).unwrap_or(acct));
                        }
                    }
                }
            } else if let Ok(sess) = parse_flexible_session_json(&v) {
                if let Ok(acct) = self.save_stored_session(sess, None, None) {
                    let _ = self.refresh_quota(acct.id.as_str()).await;
                    imported.push(self.get(acct.id.as_str()).unwrap_or(acct));
                }
            }
        }

        Ok(QuickImportReport {
            scanned_paths,
            imported,
        })
    }

    pub async fn import_json(&self, raw: &str, note: Option<String>) -> Result<QuickAccount> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::invalid(
                "请粘贴 Amazon Quick 会话 JSON（包含 jwt / id_token 与 ws_host 或 tenant_url）。",
            ));
        }
        let v: Value = serde_json::from_str(trimmed)
            .map_err(|e| AppError::invalid(format!("JSON 解析失败：{e}")))?;

        if let Some(accounts_obj) = v.get("accounts").and_then(Value::as_object) {
            let mut last_acct: Option<QuickAccount> = None;
            let mut last_err: Option<AppError> = None;
            for (_, entry) in accounts_obj {
                match parse_flexible_session_json(entry) {
                    Ok(sess) => {
                        let dev_id = entry
                            .get("deviceId")
                            .or_else(|| entry.get("device_id"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        match self.save_stored_session(sess, dev_id, note.clone()) {
                            Ok(acct) => {
                                let _ = self.refresh_quota(acct.id.as_str()).await;
                                last_acct = Some(self.get(acct.id.as_str()).unwrap_or(acct));
                            }
                            Err(e) => last_err = Some(e),
                        }
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if let Some(acct) = last_acct {
                return Ok(acct);
            }
            if let Some(err) = last_err {
                return Err(err);
            }
        }

        let sess = parse_flexible_session_json(&v)?;
        let dev_id = v
            .get("deviceId")
            .or_else(|| v.get("device_id"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let acct = self.save_stored_session(sess, dev_id, note)?;
        let _ = self.refresh_quota(acct.id.as_str()).await;
        self.get(acct.id.as_str())
    }

    pub fn export_json(&self, id: &str) -> Result<String> {
        let acct = self.get(id)?;
        let raw_sess = self
            .secrets
            .get(&quick_secret(&acct.id, QuickSecret::SessionJson))?
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "未找到该账号的会话凭证。"))?;
        let sess: QuickStoredSession = serde_json::from_str(raw_sess.expose())
            .map_err(|e| AppError::internal(format!("解析会话凭证失败：{e}")))?;
        let payload = serde_json::json!({
            "platform": "quick",
            "email": acct.email,
            "displayName": acct.display_name,
            "awsAccountId": acct.aws_account_id,
            "actorArn": acct.actor_arn,
            "tenantUrl": acct.tenant_url,
            "wsHost": acct.ws_host,
            "region": acct.region,
            "deviceId": acct.device_id,
            "jwt": sess.jwt,
            "tokens": {
                "access_token": sess.access_token,
                "refresh_token": sess.refresh_token,
                "id_token": sess.jwt,
            },
            "client": {
                "client_id": sess.client_id,
                "client_secret": sess.client_secret,
                "issuer_url": sess.issuer_url,
                "idc_region": sess.idc_region,
            },
            "usable_until": sess.usable_until,
            "note": acct.note,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|e| AppError::internal(format!("序列化 Quick 导出数据失败：{e}")))
    }

    pub fn save_stored_session(
        &self,
        mut sess: QuickStoredSession,
        device_id_opt: Option<String>,
        note: Option<String>,
    ) -> Result<QuickAccount> {
        if sess.tenant_url.trim().is_empty() {
            sess.tenant_url = SOCIAL_DATA_PLANE_PROD.to_string();
        }
        if sess.ws_host.trim().is_empty() {
            sess.ws_host = extract_host(&sess.tenant_url);
        }
        if sess.idc_region.trim().is_empty() {
            sess.idc_region = "us-east-1".to_string();
        }
        if sess.usable_until <= 0 {
            if let Some(exp) = jwt_exp(&sess.jwt) {
                sess.usable_until = exp;
            }
        }

        let who = if !sess.email.trim().is_empty() {
            sess.email.trim().to_ascii_lowercase()
        } else if !sess.actor_arn.trim().is_empty() {
            sess.actor_arn.trim().to_ascii_lowercase()
        } else {
            let tail: String = sess
                .jwt
                .chars()
                .rev()
                .take(10)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            format!("quick-{tail}")
        };
        let account_ref = format!("quick:{who}");

        let existing: Option<(String, String)> = self.db.read(|conn| {
            conn.query_row(
                "SELECT id, device_id FROM quick_accounts WHERE account_ref = ?1",
                [&account_ref],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })?;

        let (id, device_id) = match existing {
            Some((raw_id, dev)) => (QuickAccountId::from_raw(raw_id), dev),
            None => (
                QuickAccountId::new(),
                device_id_opt
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
        };

        let exp_iso = (sess.usable_until > 0)
            .then(|| {
                OffsetDateTime::from_unix_timestamp(sess.usable_until)
                    .ok()
                    .and_then(|t| t.format(&Rfc3339).ok())
            })
            .flatten();
        let has_refresh = !sess.refresh_token.trim().is_empty();
        let email_opt = (!sess.email.trim().is_empty()).then(|| sess.email.clone());
        let name_opt = (!sess.display_name.trim().is_empty()).then(|| sess.display_name.clone());
        let aws_id_opt =
            (!sess.aws_account_id.trim().is_empty()).then(|| sess.aws_account_id.clone());
        let arn_opt = (!sess.actor_arn.trim().is_empty()).then(|| sess.actor_arn.clone());
        let now = now_iso();

        self.db.tx(|tx| {
            tx.execute(
                "INSERT INTO quick_accounts (
                    id, account_ref, email, display_name, aws_account_id, actor_arn,
                    tenant_url, ws_host, region, device_id, status, enabled, note,
                    has_refresh, access_expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'active', 1, ?11, ?12, ?13, ?14, ?14)
                 ON CONFLICT(account_ref) DO UPDATE SET
                    email = COALESCE(excluded.email, quick_accounts.email),
                    display_name = COALESCE(excluded.display_name, quick_accounts.display_name),
                    aws_account_id = COALESCE(excluded.aws_account_id, quick_accounts.aws_account_id),
                    actor_arn = COALESCE(excluded.actor_arn, quick_accounts.actor_arn),
                    tenant_url = excluded.tenant_url,
                    ws_host = excluded.ws_host,
                    region = excluded.region,
                    status = 'active',
                    note = COALESCE(excluded.note, quick_accounts.note),
                    has_refresh = excluded.has_refresh,
                    access_expires_at = COALESCE(excluded.access_expires_at, quick_accounts.access_expires_at),
                    last_error = NULL,
                    updated_at = excluded.updated_at",
                params![
                    id.as_str(),
                    account_ref,
                    email_opt,
                    name_opt,
                    aws_id_opt,
                    arn_opt,
                    sess.tenant_url,
                    sess.ws_host,
                    sess.idc_region,
                    device_id,
                    note,
                    i32::from(has_refresh),
                    exp_iso,
                    now,
                ],
            )
            .sql()?;
            Ok(())
        })?;

        let sess_json = serde_json::to_string(&sess)
            .map_err(|e| AppError::internal(format!("序列化 Quick 会话失败：{e}")))?;
        self.secrets.set(
            &quick_secret(&id, QuickSecret::SessionJson),
            &Secret::new(sess_json),
        )?;
        self.get(id.as_str())
    }

    /// 获取可用的 Quick 会话（距离过期不足 120 秒时自动走 OIDC `refresh_token` 轮换并落盘）。
    pub async fn fresh_session(&self, id: &str) -> Result<(QuickAccount, QuickStoredSession)> {
        let lock = self.account_lock(id);
        let _guard = lock.lock().await;

        let acct = self.get(id)?;
        let raw_sec = self
            .secrets
            .get(&quick_secret(&acct.id, QuickSecret::SessionJson))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "缺少 Amazon Quick 会话凭证，请重新登录。",
                )
            })?;
        let mut sess: QuickStoredSession = serde_json::from_str(raw_sec.expose())
            .map_err(|e| AppError::internal(format!("解析 Quick 会话凭证失败：{e}")))?;

        let now_secs = OffsetDateTime::now_utc().unix_timestamp();
        if sess.usable_until > 0 && sess.usable_until - now_secs > 120 && !sess.jwt.is_empty() {
            return Ok((acct, sess));
        }
        if sess.refresh_token.trim().is_empty() {
            if !sess.jwt.is_empty() {
                return Ok((acct, sess));
            }
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "Amazon Quick 令牌已过期且缺少 refresh_token，请重新登录。",
            ));
        }

        let token_ep = if let Some(ref ov) = self.host_override {
            format!("{}/token", ov.trim_end_matches('/'))
        } else {
            let reg = sanitize_aws_region(&sess.idc_region).unwrap_or("us-east-1");
            format!("https://oidc.{reg}.amazonaws.com/token")
        };

        let resp = self
            .http_client()
            .post(&token_ep)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&serde_json::json!({
                "clientId": sess.client_id,
                "clientSecret": sess.client_secret,
                "grantType": "refresh_token",
                "refreshToken": sess.refresh_token,
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("刷新 Amazon Quick 令牌失败：{e}")))?;

        let status = resp.status();
        if matches!(status.as_u16(), 400 | 401 | 403) {
            let msg = "Amazon Quick 登录已过期或刷新凭证已失效，请重新登录。";
            let _ = self.mark_auth_failed(acct.id.as_str(), msg);
            return Err(AppError::new(ErrorCode::Unauthorized, msg));
        }
        let tok: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Quick 续期响应失败：{e}")))?;
        let access = tok
            .get("accessToken")
            .or_else(|| tok.get("access_token"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id_tok = tok
            .get("idToken")
            .or_else(|| tok.get("id_token"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if access.is_empty() && id_tok.is_empty() {
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "Quick 续期未返回有效令牌。",
            ));
        }
        if let Some(new_rt) = tok
            .get("refreshToken")
            .or_else(|| tok.get("refresh_token"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            sess.refresh_token = new_rt.to_string();
        }
        let expires_in = tok
            .get("expiresIn")
            .or_else(|| tok.get("expires_in"))
            .and_then(Value::as_i64)
            .unwrap_or(3600);
        sess.access_token = access;
        sess.jwt = if !id_tok.is_empty() {
            id_tok
        } else {
            sess.access_token.clone()
        };
        sess.usable_until = now_secs + expires_in;

        let sess_json = serde_json::to_string(&sess)
            .map_err(|e| AppError::internal(format!("保存 Quick 续期会话失败：{e}")))?;
        self.secrets.set(
            &quick_secret(&acct.id, QuickSecret::SessionJson),
            &Secret::new(sess_json),
        )?;
        let exp_iso = OffsetDateTime::from_unix_timestamp(sess.usable_until)
            .ok()
            .and_then(|t| t.format(&Rfc3339).ok());
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE quick_accounts
                 SET access_expires_at = COALESCE(?1, access_expires_at),
                     status = CASE WHEN enabled = 1 THEN 'active' ELSE 'disabled' END,
                     last_error = NULL,
                     updated_at = ?2
                 WHERE id = ?3",
                params![exp_iso, now, acct.id.as_str()],
            )
        })?;

        Ok((self.get(acct.id.as_str())?, sess))
    }

    pub async fn refresh_quota(&self, id: &str) -> Result<QuickAccount> {
        let (acct, sess) = self.fresh_session(id).await?;
        let tenant = self
            .host_override
            .as_deref()
            .unwrap_or(&acct.tenant_url)
            .trim_end_matches('/');
        let qbs_url = format!("{tenant}/integration/quick-work/qbs-event");

        let ent_resp = self
            .http_client()
            .post(&qbs_url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", sess.jwt))
            .header(
                "x-amzn-qs-internal-trace-id",
                uuid::Uuid::new_v4().to_string(),
            )
            .json(&serde_json::json!({
                "eventType": "getAvailableEntitlementUnits",
                "eventBody": {
                    "getAvailableEntitlementUnits": {
                        "awsAccountId": acct.aws_account_id.as_deref().unwrap_or("")
                    }
                }
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Amazon Quick 额度失败：{e}")))?;

        let status = ent_resp.status();
        if matches!(status.as_u16(), 401 | 403) {
            let msg = "Amazon Quick 登录已失效，请重新登录。";
            let _ = self.mark_auth_failed(acct.id.as_str(), msg);
            return Err(AppError::new(ErrorCode::Unauthorized, msg));
        }
        let ent_json: Value = ent_resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Quick 额度响应失败：{e}")))?;
        let inner = ent_json
            .get("eventResponse")
            .and_then(|r| r.get("getAvailableEntitlementUnitsResponse"))
            .unwrap_or(&ent_json);
        let mut snap = parse_entitlement_usage(inner);

        // 补充查询 5 小时滚动窗口（best effort）
        if let Ok(prof_resp) = self
            .http_client()
            .post(&qbs_url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", sess.jwt))
            .header(
                "x-amzn-qs-internal-trace-id",
                uuid::Uuid::new_v4().to_string(),
            )
            .json(&serde_json::json!({
                "eventType": "invokeAgent",
                "eventBody": {
                    "invokeAgent": {
                        "path": "profile/usage",
                        "queryParams": { "_method": "GET" },
                        "body": {}
                    }
                }
            }))
            .send()
            .await
        {
            if let Ok(pj) = prof_resp.json::<Value>().await {
                if let Some(ia) = pj
                    .get("eventResponse")
                    .and_then(|e| e.get("invokeAgentResponse"))
                {
                    let body_val = match ia.get("body") {
                        Some(Value::String(s)) => {
                            serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
                        }
                        Some(v) => v.clone(),
                        None => Value::Null,
                    };
                    if body_val.is_object() {
                        parse_profile_usage(&body_val, &mut snap);
                    }
                }
            }
        }

        let usage_json = serde_json::to_string(&snap).ok();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE quick_accounts
                 SET plan = COALESCE(?1, plan),
                     usage_json = ?2,
                     status = CASE WHEN enabled = 1 THEN 'active' ELSE 'disabled' END,
                     last_checked_at = ?3,
                     last_error = NULL,
                     updated_at = ?3
                 WHERE id = ?4",
                params![snap.plan, usage_json, now, acct.id.as_str()],
            )
        })?;
        self.get(acct.id.as_str())
    }

    pub async fn refresh_all_quotas(&self) -> Vec<Result<QuickAccount>> {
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

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<QuickAccount> {
        let now = now_iso();
        let status = if enabled { "active" } else { "disabled" };
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE quick_accounts SET enabled = ?1, status = ?2, updated_at = ?3 WHERE id = ?4",
                params![i32::from(enabled), status, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 Amazon Quick 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn update_note(&self, id: &str, note: Option<String>) -> Result<QuickAccount> {
        let clean = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE quick_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 Amazon Quick 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn mark_auth_failed(&self, id: &str, reason: &str) -> Result<()> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE quick_accounts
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
            .delete(&quick_secret(&acct.id, QuickSecret::SessionJson));
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM quick_accounts WHERE id = ?1",
                [acct.id.as_str()],
            )
        })?;
        Ok(())
    }
}

fn sanitize_aws_region(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        Some(trimmed)
    } else {
        None
    }
}

async fn handle_quick_hop1(
    http: &reqwest::Client,
    logins: &Mutex<HashMap<String, PendingQuickLogin>>,
    sid: &str,
    q: &HashMap<String, String>,
) -> std::result::Result<String, String> {
    let (expected_nonce, state, challenge, redirect_uri) = {
        let map = logins.lock().unwrap();
        let p = map.get(sid).ok_or_else(|| "登录会话已结束".to_string())?;
        (
            p.nonce.clone(),
            p.state.clone(),
            p.challenge.clone(),
            p.redirect_uri.clone(),
        )
    };
    if q.get("nonce").map(String::as_str) != Some(expected_nonce.as_str()) {
        return Err("授权回调 nonce 不匹配，请重新发起登录。".to_string());
    }
    if let Some(err) = q.get("error").filter(|s| !s.is_empty()) {
        return Err(format!("Amazon 登录返回错误：{err}"));
    }
    let issuer_url = q
        .get("issuerUrl")
        .or_else(|| q.get("issuer_url"))
        .cloned()
        .unwrap_or_default();
    if issuer_url.is_empty() {
        return Err("授权回调未返回 issuerUrl。".to_string());
    }
    let tenant_url = q
        .get("tenantUrl")
        .or_else(|| q.get("tenant_url"))
        .cloned()
        .unwrap_or_else(|| SOCIAL_DATA_PLANE_PROD.to_string());
    let raw_region = q
        .get("idcRegion")
        .or_else(|| q.get("idc_region"))
        .map(String::as_str)
        .unwrap_or("");
    if !raw_region.trim().is_empty() && sanitize_aws_region(raw_region).is_none() {
        return Err("授权回调返回的 idcRegion 格式非法。".to_string());
    }
    let idc_region = sanitize_aws_region(raw_region)
        .unwrap_or("us-east-1")
        .to_string();

    let reg_resp: Value = http
        .post(format!(
            "https://oidc.{idc_region}.amazonaws.com/client/register"
        ))
        .json(&serde_json::json!({
            "clientName": "AmazonQuick-Desktop",
            "clientType": "public",
            "scopes": [SOCIAL_SCOPE_PROD],
            "grantTypes": ["authorization_code", "refresh_token"],
            "redirectUris": [redirect_uri],
            "issuerUrl": issuer_url,
        }))
        .send()
        .await
        .map_err(|e| format!("动态客户端注册失败：{e}"))?
        .json()
        .await
        .map_err(|e| format!("解析客户端注册结果失败：{e}"))?;

    let client_id = reg_resp
        .get("clientId")
        .or_else(|| reg_resp.get("client_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let client_secret = reg_resp
        .get("clientSecret")
        .or_else(|| reg_resp.get("client_secret"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if client_id.is_empty() {
        return Err("Amazon OIDC 未返回 clientId。".to_string());
    }

    {
        let mut map = logins.lock().unwrap();
        if let Some(p) = map.get_mut(sid) {
            p.issuer_url = issuer_url;
            p.tenant_url = tenant_url;
            p.idc_region = idc_region.clone();
            p.client_id = client_id.clone();
            p.client_secret = client_secret;
        }
    }

    let auth_url = format!(
        "https://oidc.{idc_region}.amazonaws.com/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(SOCIAL_SCOPE_PROD),
        url_encode(&state),
        url_encode(&challenge),
    );
    Ok(auth_url)
}

async fn handle_quick_hop2(
    http: &reqwest::Client,
    logins: &Mutex<HashMap<String, PendingQuickLogin>>,
    sid: &str,
    q: &HashMap<String, String>,
) -> std::result::Result<QuickStoredSession, String> {
    let p = {
        let map = logins.lock().unwrap();
        map.get(sid)
            .cloned()
            .ok_or_else(|| "登录会话已结束".to_string())?
    };
    if q.get("state").map(String::as_str) != Some(p.state.as_str()) {
        return Err("授权回调 state 不匹配。".to_string());
    }
    if let Some(err) = q.get("error").filter(|s| !s.is_empty()) {
        return Err(format!("授权未完成：{err}"));
    }
    let code = q
        .get("code")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "授权回调缺少 code 参数。".to_string())?;

    let tok: Value = http
        .post(format!("https://oidc.{}.amazonaws.com/token", p.idc_region))
        .json(&serde_json::json!({
            "clientId": p.client_id,
            "clientSecret": p.client_secret,
            "grantType": "authorization_code",
            "code": code,
            "redirectUri": p.redirect_uri,
            "codeVerifier": p.verifier,
        }))
        .send()
        .await
        .map_err(|e| format!("换取令牌失败：{e}"))?
        .json()
        .await
        .map_err(|e| format!("解析令牌响应失败：{e}"))?;

    let access_token = tok
        .get("accessToken")
        .or_else(|| tok.get("access_token"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let refresh_token = tok
        .get("refreshToken")
        .or_else(|| tok.get("refresh_token"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id_token = tok
        .get("idToken")
        .or_else(|| tok.get("id_token"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if id_token.is_empty() && access_token.is_empty() {
        return Err("令牌接口未返回 idToken 或 accessToken。".to_string());
    }
    let expires_in = tok
        .get("expiresIn")
        .or_else(|| tok.get("expires_in"))
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let now_secs = OffsetDateTime::now_utc().unix_timestamp();

    let tenant = if p.tenant_url.trim().is_empty() {
        SOCIAL_DATA_PLANE_PROD.to_string()
    } else {
        let t = p.tenant_url.trim().trim_end_matches('/');
        if t.starts_with("http://") || t.starts_with("https://") {
            t.to_string()
        } else {
            format!("https://{t}")
        }
    };
    let info_base = if tenant.contains("dp.appintegrations") {
        tenant.as_str()
    } else {
        SOCIAL_DATA_PLANE_PROD
    };

    let mut email = String::new();
    let mut display_name = String::new();
    let mut actor_arn = String::new();
    let mut aws_account_id = String::new();
    if !access_token.is_empty() {
        if let Ok(resp) = http
            .post(format!("{info_base}/integration/quick-work/user-info"))
            .header("Authorization", format!("Bearer {access_token}"))
            .json(&serde_json::json!({}))
            .send()
            .await
        {
            if let Ok(u_raw) = resp.json::<Value>().await {
                let u = u_raw.get("userInfo").unwrap_or(&u_raw);
                email = str_field(u, &["email", "emailAddress"]);
                display_name = str_field(u, &["displayName", "display_name", "userName"]);
                actor_arn = str_field(u, &["userArn", "user_arn"]);
                aws_account_id = str_field(u, &["awsAccountId", "aws_account_id", "accountId"]);
            }
        }
    }

    let jwt = if !id_token.is_empty() {
        id_token
    } else {
        access_token.clone()
    };
    Ok(QuickStoredSession {
        jwt,
        access_token,
        refresh_token,
        client_id: p.client_id,
        client_secret: p.client_secret,
        issuer_url: p.issuer_url,
        idc_region: p.idc_region,
        ws_host: extract_host(&tenant),
        tenant_url: tenant,
        actor_arn,
        aws_account_id,
        email,
        display_name,
        usable_until: now_secs + expires_in,
    })
}

fn parse_flexible_session_json(v: &Value) -> Result<QuickStoredSession> {
    let tokens = v.get("tokens").unwrap_or(v);
    let client = v.get("client").unwrap_or(v);
    let jwt = str_field(v, &["jwt", "id_token", "idToken"])
        .chars()
        .collect::<String>();
    let id_tok = str_field(tokens, &["id_token", "idToken"]);
    let access_tok = str_field(tokens, &["access_token", "accessToken"]);
    let final_jwt = if !jwt.is_empty() {
        jwt
    } else if !id_tok.is_empty() {
        id_tok
    } else {
        access_tok.clone()
    };
    if final_jwt.is_empty() {
        return Err(AppError::invalid(
            "会话 JSON 中缺少 jwt / id_token / access_token。",
        ));
    }

    let mut tenant_url = str_field(v, &["tenant_url", "tenantUrl"]);
    let mut ws_host = str_field(v, &["ws_host", "wsHost"]);
    if tenant_url.is_empty() && !ws_host.is_empty() && !ws_host.starts_with("ws://") {
        tenant_url = format!("https://{}", ws_host.trim_start_matches("wss://"));
    }
    if tenant_url.is_empty() {
        tenant_url = SOCIAL_DATA_PLANE_PROD.to_string();
    }
    if ws_host.is_empty() {
        ws_host = extract_host(&tenant_url);
    }

    Ok(QuickStoredSession {
        jwt: final_jwt,
        access_token: access_tok,
        refresh_token: str_field(tokens, &["refresh_token", "refreshToken"]),
        client_id: str_field(client, &["client_id", "clientId"]),
        client_secret: str_field(client, &["client_secret", "clientSecret"]),
        issuer_url: str_field(client, &["issuer_url", "issuerUrl"]),
        idc_region: {
            let r = str_field(client, &["idc_region", "idcRegion"]);
            if r.is_empty() {
                let r2 = str_field(v, &["region"]);
                if r2.is_empty() {
                    "us-east-1".into()
                } else {
                    r2
                }
            } else {
                r
            }
        },
        tenant_url,
        ws_host,
        actor_arn: str_field(v, &["actor_arn", "actorArn"]),
        aws_account_id: str_field(v, &["aws_account_id", "awsAccountId"]),
        email: str_field(v, &["email"]),
        display_name: str_field(v, &["display_name", "displayName"]),
        usable_until: v.get("usable_until").and_then(Value::as_i64).unwrap_or(0),
    })
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(s) = v
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    String::new()
}

fn extract_host(url: &str) -> String {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.split('/').next().unwrap_or("").to_string()
}

fn jwt_exp(token: &str) -> Option<i64> {
    let part = token.split('.').nth(1)?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
        .ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    v.get("exp").and_then(Value::as_i64)
}

fn random_b64url(len: usize) -> String {
    let mut rng = rand::rng();
    let mut bytes = vec![0u8; len];
    rng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes)
}

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<QuickAccount> {
    let raw_id: String = row.get(0)?;
    let account_ref: String = row.get(1)?;
    let email: Option<String> = row.get(2)?;
    let display_name: Option<String> = row.get(3)?;
    let aws_account_id: Option<String> = row.get(4)?;
    let actor_arn: Option<String> = row.get(5)?;
    let tenant_url: String = row.get(6)?;
    let ws_host: String = row.get(7)?;
    let region: String = row.get(8)?;
    let device_id: String = row.get(9)?;
    let plan: Option<String> = row.get(10)?;
    let raw_status: String = row.get(11)?;
    let enabled_int: i32 = row.get(12)?;
    let note: Option<String> = row.get(13)?;
    let has_refresh_int: i32 = row.get(14)?;
    let access_expires_at: Option<String> = row.get(15)?;
    let usage_json: Option<String> = row.get(16)?;
    let last_checked_at: Option<String> = row.get(17)?;
    let last_error: Option<String> = row.get(18)?;
    let created_at: String = row.get(19)?;
    let updated_at: String = row.get(20)?;

    let enabled = enabled_int != 0;
    let status = QuickStatus::from_db(&raw_status, enabled);
    let usage = usage_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<QuickUsageSnapshot>(s).ok());
    let label = email
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| display_name.as_deref().filter(|s| !s.is_empty()))
        .or_else(|| aws_account_id.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&account_ref)
        .to_string();

    Ok(QuickAccount {
        id: QuickAccountId::from_raw(raw_id),
        label,
        email,
        display_name,
        aws_account_id,
        actor_arn,
        tenant_url,
        ws_host,
        region,
        device_id,
        plan,
        status,
        enabled,
        note,
        has_refresh: has_refresh_int != 0,
        access_expires_at,
        usage,
        models: all_static_model_ids(),
        last_checked_at,
        last_error,
        created_at,
        updated_at,
    })
}

fn local_quick_session_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let home = PathBuf::from(home);
        files.push(home.join("Library/Application Support/magpie-aws-quick/oauth-sessions.json"));
        files.push(home.join(".config/magpie-aws-quick/oauth-sessions.json"));
        files.push(home.join("AppData/Roaming/magpie-aws-quick/oauth-sessions.json"));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            let p = PathBuf::from(appdata).join("magpie-aws-quick/oauth-sessions.json");
            if !files.contains(&p) {
                files.push(p);
            }
        }
    }
    files
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query_map(url_or_query: &str) -> HashMap<String, String> {
    let no_hash = url_or_query.split('#').next().unwrap_or("");
    let query = no_hash.split_once('?').map(|(_, q)| q).unwrap_or(no_hash);
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn quick_page(ok: bool, title: &str, msg: &str) -> String {
    let dot = if ok { "#10b981" } else { "#ef4444" };
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title><style>body{{font:15px/1.6 -apple-system,system-ui,sans-serif;margin:0;display:grid;place-items:center;min-height:100vh;background:#0b1120;color:#e2e8f0}}main{{max-width:420px;padding:28px;border-radius:16px;background:#111827;border:1px solid #1f2937}}h1{{font-size:18px;margin:0 0 8px;display:flex;align-items:center;gap:8px}}.dot{{width:10px;height:10px;border-radius:50%;background:{dot}}}p{{margin:0;color:#94a3b8}}</style><main><h1><span class=\"dot\"></span>{title}</h1><p>{msg}</p></main>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;
    use serde_json::json;

    #[tokio::test]
    async fn quick_import_refresh_and_quota_work_offline() {
        let app = axum::Router::new()
            .route(
                "/token",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "accessToken": "aoa_fresh",
                        "idToken": "eyJ_fresh_id_tok",
                        "refreshToken": "rt_rotated",
                        "expiresIn": 3600
                    }))
                }),
            )
            .route(
                "/integration/quick-work/qbs-event",
                axum::routing::post(|body: axum::Json<Value>| async move {
                    if body.0["eventType"] == "getAvailableEntitlementUnits" {
                        axum::Json(json!({
                            "eventResponse": {
                                "getAvailableEntitlementUnitsResponse": {
                                    "entitlements": [{
                                        "unitType": "AUTOMATION_AGENT_HOUR_UNIT",
                                        "numMinsProvisioned": 600,
                                        "numMinsAvailable": 450
                                    }],
                                    "subscriptionMetadata": {
                                        "subscriptionType": "QUICK_LITE_FREE_TRIAL"
                                    }
                                }
                            }
                        }))
                    } else {
                        axum::Json(json!({
                            "eventResponse": {
                                "invokeAgentResponse": {
                                    "status": 200,
                                    "body": {
                                        "session": { "used": 15, "limit": 60 }
                                    }
                                }
                            }
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = QuickService::with_test_host(db, secrets, format!("http://{addr}"));

        let acct = svc
            .import_json(
                &json!({
                    "email": "dev@aws.example",
                    "tenant_url": format!("http://{addr}"),
                    "ws_host": format!("ws://{addr}"),
                    "jwt": "expired_jwt",
                    "usable_until": 100,
                    "tokens": { "refresh_token": "rt_init" },
                    "client": { "client_id": "cid", "client_secret": "csec" }
                })
                .to_string(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(acct.email.as_deref(), Some("dev@aws.example"));
        assert_eq!(acct.plan.as_deref(), Some("Quick Lite (试用版)"));
        let usage = acct.usage.unwrap();
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].label, "5 小时窗口");
        assert_eq!(usage.windows[1].used, 2.5);
        assert_eq!(usage.windows[1].limit, 10.0);
    }
}
