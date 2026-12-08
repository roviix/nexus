//! WorkBuddy / CodeBuddy 账号管理：浏览器登录、本机文件扫描导入、JSON 导入、令牌自动续期与套餐余量查询。

use crate::protocol::{
    anonymous_uid_for_key, is_personal_api_key, parse_catalog_response, WorkbuddyBackend,
    WorkbuddyIdentity, PLUGIN_UA,
};
use nexus_core::{
    iso_from_system_time, now_iso, AppError, ErrorCode, Result, Secret, WorkbuddyAccountId,
};
use nexus_store::keys::{workbuddy_secret, WorkbuddySecret};
use nexus_store::{Db, SecretStore, SqlExt};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkbuddyStatus {
    Active,
    NeedsLogin,
    Dead,
}

impl WorkbuddyStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "active" => Self::Active,
            "dead" => Self::Dead,
            _ => Self::NeedsLogin,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbuddyPackageQuota {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub remaining: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbuddyUsageSnapshot {
    pub remaining: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default)]
    pub packages: Vec<WorkbuddyPackageQuota>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbuddyAccount {
    pub id: WorkbuddyAccountId,
    pub account_ref: String,
    pub backend: WorkbuddyBackend,
    pub endpoint: String,
    pub uid: Option<String>,
    pub nickname: Option<String>,
    pub email: Option<String>,
    pub enterprise_id: Option<String>,
    pub domain: Option<String>,
    pub machine_id: String,
    pub status: WorkbuddyStatus,
    pub enabled: bool,
    pub note: Option<String>,
    pub label: String,
    pub has_refresh: bool,
    pub access_expires_at: Option<String>,
    pub usage: Option<WorkbuddyUsageSnapshot>,
    #[serde(default)]
    pub models: Vec<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl WorkbuddyAccount {
    pub fn usable(&self) -> bool {
        self.enabled && self.status == WorkbuddyStatus::Active
    }

    pub fn identity(&self) -> WorkbuddyIdentity {
        let is_anon_key = self
            .uid
            .as_deref()
            .is_some_and(|u| u.starts_with("anonymous_"));
        let default_domain = if is_anon_key {
            None
        } else {
            reqwest::Url::parse(&self.endpoint)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
        };
        WorkbuddyIdentity {
            backend: self.backend,
            endpoint: self.endpoint.clone(),
            uid: self.uid.clone(),
            enterprise_id: self.enterprise_id.clone(),
            domain: self.domain.clone().or(default_domain),
            machine_id: self.machine_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbuddyLoginSession {
    pub id: String,
    pub backend: WorkbuddyBackend,
    pub auth_url: String,
    /// `waiting` | `confirmed` | `expired` | `error`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<WorkbuddyAccount>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbuddyImportReport {
    pub accounts: Vec<WorkbuddyAccount>,
    pub imported: usize,
    pub skipped: Vec<String>,
}

struct PendingLogin {
    backend: WorkbuddyBackend,
    endpoint: String,
    state: String,
    auth_url: String,
    created_at: Instant,
}

fn normalize_proxy(proxy_url: Option<String>) -> Option<String> {
    proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30));
    if let Some(url) = proxy_url {
        if let Ok(proxy) = reqwest::Proxy::all(url) {
            let proxy = proxy.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
            builder = builder.no_proxy().proxy(proxy);
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

fn unwrap_codebuddy_data(payload: &Value) -> &Value {
    if let Some(d1) = payload.get("data") {
        if let Some(d2) = d1.get("data") {
            return d2;
        }
        return d1;
    }
    payload
}

fn endpoint_domain(endpoint: &str) -> String {
    reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

fn normalize_endpoint(raw: Option<&str>, backend: WorkbuddyBackend) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| backend.default_endpoint().to_string())
}

fn expires_ms_to_iso(raw: Option<&Value>) -> Option<String> {
    let ms = raw.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })?;
    if ms <= 0 {
        return None;
    }
    let secs = if ms >= 10_000_000_000 {
        (ms / 1000) as u64
    } else {
        ms as u64
    };
    iso_from_system_time(UNIX_EPOCH + Duration::from_secs(secs))
}

fn expires_in_to_iso(raw: Option<&Value>) -> Option<String> {
    let secs = raw.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })?;
    if secs <= 0 {
        return None;
    }
    let dur_secs = if secs >= 100_000_000 {
        (secs / 1000) as u64
    } else {
        secs as u64
    };
    iso_from_system_time(SystemTime::now() + Duration::from_secs(dur_secs))
}

fn is_wb_encrypted(raw: Option<&Value>) -> bool {
    raw.and_then(Value::as_object)
        .is_some_and(|o| o.get("$wbEncrypted").is_some())
}

fn is_still_fresh(iso: Option<&str>) -> bool {
    let Some(raw) = iso else {
        return true;
    };
    let Ok(parsed) =
        time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
    else {
        return true;
    };
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    parsed.unix_timestamp() > now_secs + 60
}

pub struct WorkbuddyService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    login_sessions: Mutex<HashMap<String, PendingLogin>>,
}

impl WorkbuddyService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            refresh_locks: Mutex::new(HashMap::new()),
            login_sessions: Mutex::new(HashMap::new()),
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
        *self.http.write().unwrap_or_else(|e| e.into_inner()) = build_http_client(clean.as_deref());
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    pub fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn lock_for(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn list(&self) -> Result<Vec<WorkbuddyAccount>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, backend, endpoint, uid, nickname, email, enterprise_id,
                        domain, machine_id, status, enabled, note, has_refresh, access_expires_at,
                        usage_json, models_json, last_checked_at, last_error, created_at, updated_at
                 FROM workbuddy_accounts ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                let id = WorkbuddyAccountId::from_raw(row.get::<_, String>(0)?);
                let account_ref: String = row.get(1)?;
                let backend = WorkbuddyBackend::parse(&row.get::<_, String>(2)?);
                let endpoint: String = row.get(3)?;
                let uid: Option<String> = row.get(4)?;
                let nickname: Option<String> = row.get(5)?;
                let email: Option<String> = row.get(6)?;
                let enterprise_id: Option<String> = row.get(7)?;
                let domain: Option<String> = row.get(8)?;
                let machine_id: String = row.get(9)?;
                let status = WorkbuddyStatus::parse(&row.get::<_, String>(10)?);
                let enabled = row.get::<_, i64>(11)? != 0;
                let note: Option<String> = row.get(12)?;
                let has_refresh = row.get::<_, i64>(13)? != 0;
                let access_expires_at: Option<String> = row.get(14)?;
                let usage_raw: Option<String> = row.get(15)?;
                let models_raw: Option<String> = row.get(16)?;
                let usage = usage_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<WorkbuddyUsageSnapshot>(s).ok());
                let models = models_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                    .unwrap_or_default();
                let base_name = nickname
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| email.clone().filter(|s| !s.trim().is_empty()))
                    .or_else(|| uid.clone().filter(|s| !s.trim().is_empty()))
                    .unwrap_or_else(|| account_ref.clone());
                let label = format!("{}（{}）", base_name, backend.label());
                Ok(WorkbuddyAccount {
                    id,
                    account_ref,
                    backend,
                    endpoint,
                    uid,
                    nickname,
                    email,
                    enterprise_id,
                    domain,
                    machine_id,
                    status,
                    enabled,
                    note,
                    label,
                    has_refresh,
                    access_expires_at,
                    usage,
                    models,
                    last_checked_at: row.get(17)?,
                    last_error: row.get(18)?,
                    created_at: row.get(19)?,
                    updated_at: row.get(20)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn get(&self, id: &WorkbuddyAccountId) -> Result<WorkbuddyAccount> {
        self.list()?
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "找不到这个 WorkBuddy 账号。"))
    }

    pub fn find_by_label_or_id(&self, key: &str) -> Option<WorkbuddyAccount> {
        let clean = key.trim();
        self.list().ok()?.into_iter().find(|a| {
            a.id.as_str() == clean
                || a.label.eq_ignore_ascii_case(clean)
                || a.account_ref.eq_ignore_ascii_case(clean)
        })
    }

    pub fn all_known_models(&self) -> Vec<String> {
        let mut out = crate::protocol::all_static_model_ids();
        if let Ok(list) = self.list() {
            for acct in list {
                for m in acct.models {
                    if !out.iter().any(|x| x.eq_ignore_ascii_case(&m)) {
                        out.push(m);
                    }
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn save_credentials(
        &self,
        backend: WorkbuddyBackend,
        endpoint: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        expires_at_iso: Option<String>,
        uid: Option<String>,
        nickname: Option<String>,
        email: Option<String>,
        enterprise_id: Option<String>,
        domain: Option<String>,
        machine_id: Option<String>,
        note: Option<String>,
    ) -> Result<WorkbuddyAccount> {
        let access = access_token.trim();
        if access.is_empty() {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                "WorkBuddy 访问令牌不能为空。",
            ));
        }
        let refresh = refresh_token.map(str::trim).filter(|s| !s.is_empty());
        let uid_clean = uid.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let id_suffix = uid_clean.clone().unwrap_or_else(|| {
            let h = format!("{:x}", Sha256::digest(access.as_bytes()));
            h[..12].to_string()
        });
        let account_ref = format!("{}:{id_suffix}", backend.as_str());
        let existing: Option<(String, String)> = self.db.with(|conn| {
            conn.query_row(
                "SELECT id, machine_id FROM workbuddy_accounts WHERE account_ref = ?1",
                [&account_ref],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })?;
        let (id, final_machine_id) = match existing {
            Some((raw_id, existing_mid)) => (
                WorkbuddyAccountId::from_raw(raw_id),
                machine_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(existing_mid),
            ),
            None => (
                WorkbuddyAccountId::new(),
                machine_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
        };
        let is_anon_key = is_personal_api_key(access)
            || uid_clean
                .as_deref()
                .is_some_and(|u| u.starts_with("anonymous_"));
        let domain_clean = if is_anon_key {
            None
        } else {
            domain
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let d = endpoint_domain(endpoint);
                    (!d.is_empty()).then_some(d)
                })
        };
        let now = now_iso();
        let has_refresh = refresh.is_some();

        self.db.tx(|tx| {
            tx.execute(
                "INSERT INTO workbuddy_accounts
                   (id, account_ref, backend, endpoint, uid, nickname, email, enterprise_id,
                    domain, machine_id, status, enabled, note, has_refresh, access_expires_at,
                    created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'active', 1, ?11, ?12, ?13, ?14, ?14)
                 ON CONFLICT(account_ref) DO UPDATE SET
                   endpoint = excluded.endpoint,
                   uid = COALESCE(excluded.uid, workbuddy_accounts.uid),
                   nickname = COALESCE(excluded.nickname, workbuddy_accounts.nickname),
                   email = COALESCE(excluded.email, workbuddy_accounts.email),
                   enterprise_id = COALESCE(excluded.enterprise_id, workbuddy_accounts.enterprise_id),
                   domain = COALESCE(excluded.domain, workbuddy_accounts.domain),
                   status = 'active',
                   note = COALESCE(excluded.note, workbuddy_accounts.note),
                   has_refresh = CASE WHEN excluded.has_refresh = 1 THEN 1 ELSE workbuddy_accounts.has_refresh END,
                   access_expires_at = excluded.access_expires_at,
                   last_error = NULL,
                   updated_at = excluded.updated_at",
                params![
                    id.as_str(),
                    account_ref,
                    backend.as_str(),
                    endpoint,
                    uid_clean,
                    nickname,
                    email,
                    enterprise_id,
                    domain_clean,
                    final_machine_id,
                    note,
                    has_refresh as i64,
                    expires_at_iso,
                    now
                ],
            )
            .sql()?;
            Ok(())
        })?;

        self.secrets.set(
            &workbuddy_secret(&id, WorkbuddySecret::Access),
            &Secret::new(access),
        )?;
        if let Some(rt) = refresh {
            self.secrets.set(
                &workbuddy_secret(&id, WorkbuddySecret::Refresh),
                &Secret::new(rt),
            )?;
        }
        self.get(&id)
    }

    /// 导入 WorkBuddy / CodeBuddy 会话 JSON 或 Bearer Token。
    pub fn import_json(
        &self,
        raw: &str,
        backend_hint: Option<WorkbuddyBackend>,
        note: Option<String>,
    ) -> Result<WorkbuddyAccount> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                "粘贴的凭证内容不能为空。",
            ));
        }

        if !trimmed.starts_with('{') {
            let tok = trimmed
                .strip_prefix("Bearer ")
                .or_else(|| trimmed.strip_prefix("bearer "))
                .unwrap_or(trimmed)
                .trim();
            let backend = backend_hint.unwrap_or(WorkbuddyBackend::Domestic);
            let (uid, nickname) = if is_personal_api_key(tok) {
                let tail: String = tok
                    .chars()
                    .skip(tok.chars().count().saturating_sub(4))
                    .collect();
                (
                    Some(anonymous_uid_for_key(tok)),
                    Some(format!("个人密钥 · {tail}")),
                )
            } else {
                (None, None)
            };
            return self.save_credentials(
                backend,
                backend.default_endpoint(),
                tok,
                None,
                None,
                uid,
                nickname,
                None,
                None,
                None,
                None,
                note,
            );
        }

        let v: Value = serde_json::from_str(trimmed).map_err(|e| {
            AppError::new(ErrorCode::InvalidInput, format!("不是合法的 JSON：{e}")).with_hint(
                "可粘贴个人密钥（ck_ / pt_ 开头）、会话 JSON，或直接使用「浏览器登录」。",
            )
        })?;

        let auth = v
            .get("auth")
            .or_else(|| v.get("credentials"))
            .or_else(|| v.get("tokens"))
            .filter(|x| x.is_object())
            .unwrap_or(&v);
        let acct = v.get("account").filter(|x| x.is_object()).unwrap_or(&v);

        if is_wb_encrypted(auth.get("accessToken"))
            || is_wb_encrypted(auth.get("refreshToken"))
            || is_wb_encrypted(v.get("accessToken"))
        {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                "检测到新版 WorkBuddy 桌面端已加密本机登录文件，无法直接读取。",
            )
            .with_hint("请改点「浏览器登录」，或粘贴 WorkBuddy 个人密钥（ck_ / pt_ 开头）。"));
        }

        let backend = v
            .get("backend")
            .and_then(Value::as_str)
            .map(WorkbuddyBackend::parse)
            .or(backend_hint)
            .unwrap_or_else(|| {
                if v.get("endpoint")
                    .or_else(|| auth.get("domain"))
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.contains("workbuddy.ai") || e.contains("codebuddy.ai"))
                {
                    WorkbuddyBackend::Global
                } else {
                    WorkbuddyBackend::Domestic
                }
            });
        let endpoint = normalize_endpoint(
            v.get("endpoint")
                .or_else(|| auth.get("endpoint"))
                .and_then(Value::as_str),
            backend,
        );

        if let Some(raw_key) = v
            .get("apiKey")
            .or_else(|| v.get("api_key"))
            .or_else(|| v.get("key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let tail: String = raw_key
                .chars()
                .skip(raw_key.chars().count().saturating_sub(4))
                .collect();
            return self.save_credentials(
                backend,
                &endpoint,
                raw_key,
                None,
                None,
                Some(anonymous_uid_for_key(raw_key)),
                Some(format!("个人密钥 · {tail}")),
                None,
                None,
                None,
                None,
                note,
            );
        }

        let access = auth
            .get("accessToken")
            .or_else(|| auth.get("access_token"))
            .or_else(|| v.get("accessToken"))
            .or_else(|| v.get("access_token"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::new(ErrorCode::InvalidInput, "JSON 里缺少 accessToken 字段。")
            })?;
        let refresh = auth
            .get("refreshToken")
            .or_else(|| auth.get("refresh_token"))
            .or_else(|| v.get("refreshToken"))
            .or_else(|| v.get("refresh_token"))
            .and_then(Value::as_str);
        let expires_iso = expires_ms_to_iso(
            auth.get("expiresAt").or_else(|| auth.get("expires_at")),
        )
        .or_else(|| expires_in_to_iso(auth.get("expiresIn").or_else(|| auth.get("expires_in"))));

        let str_of = |obj: &Value, keys: &[&str]| -> Option<String> {
            for k in keys {
                if let Some(val) = obj.get(*k) {
                    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return Some(s.to_string());
                    }
                    if let Some(n) = val.as_i64() {
                        return Some(n.to_string());
                    }
                }
            }
            None
        };

        let uid = str_of(acct, &["uid", "userId", "user_id"]);
        let nickname = str_of(acct, &["nickname", "name", "displayName"]);
        let email = str_of(acct, &["email"]);
        let enterprise_id = str_of(acct, &["enterpriseId", "enterprise_id", "tenantId"]);
        let domain = str_of(auth, &["domain"]).or_else(|| str_of(&v, &["domain"]));
        let machine_id = str_of(&v, &["machineId", "machine_id"]);

        self.save_credentials(
            backend,
            &endpoint,
            access,
            refresh,
            expires_iso,
            uid,
            nickname,
            email,
            enterprise_id,
            domain,
            machine_id,
            note,
        )
    }

    /// 扫描本机已有的 WorkBuddy / CodeBuddy 桌面端与 CLI 会话文件并一键导入。
    pub fn import_local(&self, home_dir: &Path) -> Result<WorkbuddyImportReport> {
        let mut candidates: Vec<(PathBuf, Option<WorkbuddyBackend>)> = vec![
            (
                home_dir.join(".codebuddy-session.json"),
                Some(WorkbuddyBackend::Domestic),
            ),
            (
                home_dir.join(".codebuddy-global-session.json"),
                Some(WorkbuddyBackend::Global),
            ),
        ];
        // 官方 WorkBuddy 桌面客户端（三端 CodeBuddyExtension/Data/Public/auth/*.info）
        for auth_root in [
            home_dir.join("Library/Application Support/CodeBuddyExtension/Data/Public/auth"),
            home_dir.join("AppData/Local/CodeBuddyExtension/Data/Public/auth"),
            home_dir.join(".local/share/CodeBuddyExtension/Data/Public/auth"),
        ] {
            candidates.push((
                auth_root.join("workbuddy-desktop.info"),
                Some(WorkbuddyBackend::Domestic),
            ));
            candidates.push((
                auth_root.join("workbuddy-desktop-ai.info"),
                Some(WorkbuddyBackend::Global),
            ));
        }
        for sub in [
            ".workbuddy2api/accounts",
            ".buddy-switch/accounts",
            ".codebuddy",
            ".workbuddy",
        ] {
            let dir = home_dir.join(sub);
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("json") {
                        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        if fname == "models.json" || fname == "settings.json" {
                            continue;
                        }
                        candidates.push((p, None));
                    }
                }
            }
        }

        let mut report = WorkbuddyImportReport::default();
        for (path, hint) in candidates {
            if !path.is_file() {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            if !raw.contains("accessToken") && !raw.contains("access_token") {
                continue;
            }
            match self.import_json(&raw, hint, None) {
                Ok(acct) => {
                    report.imported += 1;
                    report.accounts.push(acct);
                }
                Err(err) => {
                    report
                        .skipped
                        .push(format!("{}: {}", path.display(), err.message));
                }
            }
        }
        Ok(report)
    }

    /// 发起 WorkBuddy 浏览器授权登录，返回授权链接（前端自动拉起系统浏览器并轮询）。
    pub async fn begin_login(&self, backend: WorkbuddyBackend) -> Result<WorkbuddyLoginSession> {
        let endpoint = backend.default_endpoint().to_string();
        let domain = endpoint_domain(&endpoint);
        let url = format!("{endpoint}/v2/plugin/auth/state?platform=VSCode");
        let mut req = self
            .http_client()
            .post(&url)
            .header(reqwest::header::USER_AGENT, PLUGIN_UA)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Product-Code", "codebuddy")
            .header("X-No-Authorization", "true")
            .header("X-No-User-Id", "true")
            .header("X-No-Enterprise-Id", "true")
            .header("X-No-Department-Info", "true");
        if !domain.is_empty() {
            req = req.header("X-Domain", domain);
        }
        let resp = req
            .body("{}")
            .send()
            .await
            .map_err(|e| AppError::network(format!("请求 WorkBuddy 登录链接失败：{e}")))?;
        let status = resp.status().as_u16();
        let raw = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(AppError::network(format!(
                "WorkBuddy 登录接口返回 HTTP {status}"
            )));
        }
        let payload: Value = serde_json::from_str(&raw)
            .map_err(|e| AppError::network(format!("解析 WorkBuddy 登录响应失败：{e}")))?;
        let data = unwrap_codebuddy_data(&payload);
        let auth_url = data
            .get("authUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::network("WorkBuddy 登录响应缺少 authUrl。"))?
            .to_string();
        let state = data
            .get("state")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::network("WorkBuddy 登录响应缺少 state。"))?
            .to_string();

        let id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        {
            let mut map = self
                .login_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|_, v| v.created_at.elapsed() < Duration::from_secs(600));
            map.insert(
                id.clone(),
                PendingLogin {
                    backend,
                    endpoint,
                    state,
                    auth_url: auth_url.clone(),
                    created_at: Instant::now(),
                },
            );
        }
        Ok(WorkbuddyLoginSession {
            id,
            backend,
            auth_url,
            status: "waiting".into(),
            message: None,
            account: None,
        })
    }

    /// 轮询浏览器授权进度；授权完成后自动拉取用户信息、套餐余量与模型目录。
    pub async fn poll_login(
        &self,
        session_id: &str,
        note: Option<String>,
    ) -> Result<WorkbuddyLoginSession> {
        let (backend, endpoint, state, auth_url) = {
            let map = self
                .login_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(s) = map.get(session_id) else {
                return Err(AppError::new(
                    ErrorCode::InvalidInput,
                    "登录会话已过期，请重新点击登录。",
                ));
            };
            (
                s.backend,
                s.endpoint.clone(),
                s.state.clone(),
                s.auth_url.clone(),
            )
        };

        let domain = endpoint_domain(&endpoint);
        let mut token_url =
            reqwest::Url::parse(&format!("{endpoint}/v2/plugin/auth/token")).expect("valid url");
        token_url.query_pairs_mut().append_pair("state", &state);

        let mut req = self
            .http_client()
            .get(token_url)
            .header(reqwest::header::USER_AGENT, PLUGIN_UA)
            .header("X-Product-Code", "codebuddy")
            .header("X-No-Authorization", "true")
            .header("X-No-User-Id", "true")
            .header("X-No-Enterprise-Id", "true")
            .header("X-No-Department-Info", "true");
        if !domain.is_empty() {
            req = req.header("X-Domain", &domain);
        }

        let Ok(resp) = req.send().await else {
            return Ok(WorkbuddyLoginSession {
                id: session_id.to_string(),
                backend,
                auth_url,
                status: "waiting".into(),
                message: None,
                account: None,
            });
        };
        if !resp.status().is_success() {
            return Ok(WorkbuddyLoginSession {
                id: session_id.to_string(),
                backend,
                auth_url,
                status: "waiting".into(),
                message: None,
                account: None,
            });
        }
        let raw = resp.text().await.unwrap_or_default();
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            return Ok(WorkbuddyLoginSession {
                id: session_id.to_string(),
                backend,
                auth_url,
                status: "waiting".into(),
                message: None,
                account: None,
            });
        };
        let tok = unwrap_codebuddy_data(&payload);
        let Some(access_token) = tok
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Ok(WorkbuddyLoginSession {
                id: session_id.to_string(),
                backend,
                auth_url,
                status: "waiting".into(),
                message: None,
                account: None,
            });
        };

        // 拿到令牌后继续取账号 uid / 昵称
        let tok_domain = tok
            .get("domain")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(domain);
        let mut acct_url =
            reqwest::Url::parse(&format!("{endpoint}/v2/plugin/login/account")).expect("valid url");
        acct_url.query_pairs_mut().append_pair("state", &state);

        let mut acct_req = self
            .http_client()
            .get(acct_url)
            .header(reqwest::header::USER_AGENT, PLUGIN_UA)
            .header("X-Product-Code", "codebuddy")
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {access_token}"),
            )
            .header("X-No-User-Id", "true")
            .header("X-No-Enterprise-Id", "true")
            .header("X-No-Department-Info", "true");
        if !tok_domain.is_empty() {
            acct_req = acct_req.header("X-Domain", &tok_domain);
        }

        let acct_val = if let Ok(aresp) = acct_req.send().await {
            let araw = aresp.text().await.unwrap_or_default();
            serde_json::from_str::<Value>(&araw)
                .ok()
                .map(|v| unwrap_codebuddy_data(&v).clone())
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };

        let combined = json!({
            "backend": backend.as_str(),
            "endpoint": endpoint,
            "auth": tok,
            "account": acct_val,
        });
        let imported = self.import_json(&combined.to_string(), Some(backend), note)?;
        let _ = self.refresh_account(imported.id.as_str()).await;
        let final_acct = self.get(&imported.id).unwrap_or(imported);

        {
            let mut map = self
                .login_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(session_id);
        }

        Ok(WorkbuddyLoginSession {
            id: session_id.to_string(),
            backend,
            auth_url,
            status: "confirmed".into(),
            message: Some("登录成功".into()),
            account: Some(final_acct),
        })
    }

    /// 获取可用的 `access_token`（临近过期时自动用 `refresh_token` 续期）。
    pub async fn access_token(&self, id: &str) -> Result<Secret> {
        let aid = WorkbuddyAccountId::from_raw(id);
        let acct = self.get(&aid)?;
        if is_still_fresh(acct.access_expires_at.as_deref()) {
            if let Ok(tok) = self
                .secrets
                .require(&workbuddy_secret(&aid, WorkbuddySecret::Access))
            {
                return Ok(tok);
            }
        }

        let guard = self.lock_for(id);
        let _lock = guard.lock().await;
        let acct = self.get(&aid)?;
        if is_still_fresh(acct.access_expires_at.as_deref()) {
            if let Ok(tok) = self
                .secrets
                .require(&workbuddy_secret(&aid, WorkbuddySecret::Access))
            {
                return Ok(tok);
            }
        }

        let Some(refresh_tok) = self
            .secrets
            .get(&workbuddy_secret(&aid, WorkbuddySecret::Refresh))?
        else {
            return self
                .secrets
                .require(&workbuddy_secret(&aid, WorkbuddySecret::Access));
        };

        let url = format!("{}/v2/plugin/auth/token/refresh", acct.endpoint);
        let id_meta = acct.identity();
        let mut req = self
            .http_client()
            .post(&url)
            .header(reqwest::header::USER_AGENT, PLUGIN_UA)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Product-Code", "codebuddy")
            .header("X-IDE-Type", "vscode")
            .header("X-IDE-Name", "Visual Studio Code")
            .header("X-IDE-Version", "1.70.2")
            .header("X-Product-Version", "4.10.33259736")
            .header("X-Machine-Id", &id_meta.machine_id)
            .header("X-Refresh-Token", refresh_tok.expose())
            .header("X-Auth-Refresh-Source", "plugin");
        if let Some(uid) = id_meta.uid.as_deref() {
            req = req.header("X-User-Id", uid);
        }
        if let Some(ent) = id_meta.enterprise_id.as_deref() {
            req = req
                .header("X-Enterprise-Id", ent)
                .header("X-Tenant-Id", ent);
        }
        if let Some(dom) = id_meta.domain.as_deref() {
            req = req.header("X-Domain", dom);
        }

        let resp = req
            .body("{}")
            .send()
            .await
            .map_err(|e| AppError::network(format!("续期 WorkBuddy 令牌失败：{e}")))?;
        let status = resp.status().as_u16();
        let raw = resp.text().await.unwrap_or_default();
        if status == 401 || status == 403 {
            let _ = self.mark_auth_failed(id, "刷新令牌已失效，请重新登录");
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "WorkBuddy 登录已过期，请重新登录。",
            ));
        }
        let payload: Value = serde_json::from_str(&raw)
            .map_err(|e| AppError::network(format!("解析令牌续期响应失败：{e}")))?;
        if let Some(code) = payload.get("code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = payload
                    .get("msg")
                    .or_else(|| payload.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("刷新令牌失败");
                if matches!(code, 401 | 403 | 10001 | 10002 | 10003)
                    || msg.contains("登录")
                    || msg.to_ascii_lowercase().contains("expired")
                    || msg.to_ascii_lowercase().contains("invalid")
                {
                    let _ = self.mark_auth_failed(id, msg);
                    return Err(AppError::new(
                        ErrorCode::Unauthorized,
                        format!("WorkBuddy 登录已过期：{msg}"),
                    ));
                }
                return Err(AppError::upstream(format!(
                    "续期 WorkBuddy 令牌失败（{code}）：{msg}"
                )));
            }
        }
        let tok = unwrap_codebuddy_data(&payload);
        let new_access = tok
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::network("WorkBuddy 续期响应缺少 accessToken。"))?;
        let new_refresh = tok
            .get("refreshToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let new_exp = expires_ms_to_iso(tok.get("expiresAt"));
        let now = now_iso();

        self.secrets.set(
            &workbuddy_secret(&aid, WorkbuddySecret::Access),
            &Secret::new(new_access),
        )?;
        if let Some(rt) = new_refresh {
            self.secrets.set(
                &workbuddy_secret(&aid, WorkbuddySecret::Refresh),
                &Secret::new(rt),
            )?;
        }
        self.db.with(|conn| {
            conn.execute(
                "UPDATE workbuddy_accounts
                 SET status = 'active', last_error = NULL, access_expires_at = ?1, updated_at = ?2
                 WHERE id = ?3",
                params![new_exp, now, aid.as_str()],
            )
        })?;
        Ok(Secret::new(new_access))
    }

    pub fn refresh_secret(&self, id: &str) -> Option<Secret> {
        let aid = WorkbuddyAccountId::from_raw(id);
        self.secrets
            .get(&workbuddy_secret(&aid, WorkbuddySecret::Refresh))
            .ok()
            .flatten()
    }

    pub fn access_secret(&self, id: &str) -> Option<Secret> {
        let aid = WorkbuddyAccountId::from_raw(id);
        self.secrets
            .get(&workbuddy_secret(&aid, WorkbuddySecret::Access))
            .ok()
            .flatten()
    }

    /// 刷新指定账号的模型目录与套餐余量。
    pub async fn refresh_account(&self, id: &str) -> Result<WorkbuddyAccount> {
        let aid = WorkbuddyAccountId::from_raw(id);
        let acct = self.get(&aid)?;
        let token = self.access_token(id).await?;

        let fetched_models = self.fetch_remote_catalog(&acct, token.expose()).await;
        let fetched_usage = self.fetch_remote_credits(&acct, token.expose()).await;

        let now = now_iso();
        let models_json = fetched_models
            .as_ref()
            .and_then(|m| serde_json::to_string(m).ok());
        let usage_json = fetched_usage
            .as_ref()
            .and_then(|u| serde_json::to_string(u).ok());

        self.db.with(|conn| {
            conn.execute(
                "UPDATE workbuddy_accounts
                 SET status = 'active',
                     last_error = NULL,
                     models_json = COALESCE(?1, models_json),
                     usage_json = COALESCE(?2, usage_json),
                     last_checked_at = ?3,
                     updated_at = ?3
                 WHERE id = ?4",
                params![models_json, usage_json, now, aid.as_str()],
            )
        })?;
        self.get(&aid)
    }

    async fn fetch_remote_catalog(
        &self,
        acct: &WorkbuddyAccount,
        token: &str,
    ) -> Option<Vec<String>> {
        let key_mode = is_personal_api_key(token);
        let (path, origin, ua) = match (acct.backend, key_mode) {
            (WorkbuddyBackend::Global, _) => (
                "/v3/config",
                "https://www.workbuddy.ai",
                "WorkBuddy/5.9.3 workbuddy-ai/5.9.3 CLI/2.165.0",
            ),
            (WorkbuddyBackend::Domestic, true) => (
                "/v3/config",
                "https://www.workbuddy.cn",
                "WorkBuddy/5.9.3 WorkBuddy/5.9.3 CLI/2.165.0",
            ),
            (WorkbuddyBackend::Domestic, false) => (
                "/console/enterprises/personal/models",
                "https://www.codebuddy.cn",
                "CLI/2.165.0 CodeBuddy/5.9.3",
            ),
        };
        let url = format!("{}{path}", acct.endpoint);
        let mut req = self
            .http_client()
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::ORIGIN, origin)
            .header(reqwest::header::REFERER, format!("{origin}/"))
            .header(reqwest::header::USER_AGENT, ua)
            .header("X-Requested-With", "XMLHttpRequest")
            .header("X-Product", "SaaS");
        if key_mode {
            req = req
                .header("X-API-Key", token.trim())
                .header("X-User-Id", anonymous_uid_for_key(token));
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let doc: Value = resp.json().await.ok()?;
        parse_catalog_response(&doc)
    }

    async fn fetch_remote_credits(
        &self,
        acct: &WorkbuddyAccount,
        token: &str,
    ) -> Option<WorkbuddyUsageSnapshot> {
        let id_meta = acct.identity();
        let billing_base = if acct.backend == WorkbuddyBackend::Domestic
            && acct.endpoint.contains("copilot.tencent.com")
        {
            if id_meta
                .domain
                .as_deref()
                .is_some_and(|d| d.contains("workbuddy.cn"))
            {
                "https://www.workbuddy.cn".to_string()
            } else {
                "https://www.codebuddy.cn".to_string()
            }
        } else {
            acct.endpoint.clone()
        };

        let build_req = |url: String, body: Value| {
            let mut r = self
                .http_client()
                .post(url)
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("X-Client-Platform", "web")
                .header(reqwest::header::ORIGIN, &billing_base)
                .header(
                    reqwest::header::REFERER,
                    format!("{billing_base}/profile/plans-usage"),
                )
                .header(
                    reqwest::header::USER_AGENT,
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36",
                );
            if let Some(uid) = id_meta.uid.as_deref() {
                r = r.header("X-User-Id", uid);
            }
            if let Some(ent) = id_meta.enterprise_id.as_deref() {
                r = r.header("X-Enterprise-Id", ent).header("X-Tenant-Id", ent);
            }
            if let Some(dom) = id_meta.domain.as_deref() {
                r = r.header("X-Domain", dom);
            }
            r.json(&body)
        };

        // 优先查询新版套餐汇总接口，失败再回退 v2 get-user-resource
        if let Ok(resp) = build_req(
            format!("{billing_base}/billing/meter/get-user-resource-summary"),
            json!({}),
        )
        .send()
        .await
        {
            if let Ok(doc) = resp.json::<Value>().await {
                if let Some(snap) = parse_credit_packages(&doc, "Packages") {
                    return Some(snap);
                }
            }
        }

        if let Ok(resp) = build_req(
            format!("{billing_base}/v2/billing/meter/get-user-resource"),
            json!({ "PageNumber": 1, "PageSize": 100, "ProductCode": "p_tcaca", "Status": [0, 3] }),
        )
        .send()
        .await
        {
            if let Ok(doc) = resp.json::<Value>().await {
                if let Some(snap) = parse_credit_packages(&doc, "Accounts") {
                    return Some(snap);
                }
            }
        }

        None
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<WorkbuddyAccount> {
        let aid = WorkbuddyAccountId::from_raw(id);
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE workbuddy_accounts SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                params![enabled as i64, now, aid.as_str()],
            )
        })?;
        self.get(&aid)
    }

    pub fn set_note(&self, id: &str, note: Option<String>) -> Result<WorkbuddyAccount> {
        let aid = WorkbuddyAccountId::from_raw(id);
        let clean = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE workbuddy_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean, now, aid.as_str()],
            )
        })?;
        self.get(&aid)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        let aid = WorkbuddyAccountId::from_raw(id);
        for kind in WorkbuddySecret::ALL {
            let _ = self.secrets.delete(&workbuddy_secret(&aid, kind));
        }
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM workbuddy_accounts WHERE id = ?1",
                [aid.as_str()],
            )?;
            Ok(())
        })
    }

    pub fn mark_auth_failed(&self, id: &str, message: &str) -> Result<()> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE workbuddy_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                params![message, now, id],
            )?;
            Ok(())
        })
    }
}

fn num_field(obj: &Value, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if let Some(n) = v.as_f64().filter(|x| x.is_finite()) {
                return Some(n);
            }
            if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<f64>().ok()) {
                if s.is_finite() {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn parse_credit_packages(doc: &Value, list_key: &str) -> Option<WorkbuddyUsageSnapshot> {
    let code = doc
        .get("code")
        .or_else(|| doc.pointer("/data/code"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    if code != 0 && code != 200 {
        return None;
    }

    let candidates = [
        doc.pointer(&format!("/data/{list_key}")),
        doc.pointer(&format!("/data/{}", list_key.to_ascii_lowercase())),
        doc.pointer(&format!("/data/data/{list_key}")),
        doc.pointer(&format!("/data/Response/Data/{list_key}")),
        doc.pointer(&format!("/data/data/Response/Data/{list_key}")),
    ];
    let items = candidates.into_iter().flatten().find_map(Value::as_array)?;

    let mut packages = Vec::new();
    let mut total_sum = 0.0f64;
    let mut has_total = false;
    let mut rem_sum = 0.0f64;

    for item in items {
        let total = num_field(
            item,
            &[
                "CycleCapacitySizePrecise",
                "CycleCapacitySize",
                "CapacitySizePrecise",
                "CapacitySize",
            ],
        );
        let rem = num_field(
            item,
            &[
                "CycleCapacityRemainPrecise",
                "CycleCapacityRemain",
                "CapacityRemainPrecise",
                "CapacityRemain",
            ],
        )
        .or_else(|| {
            let used = num_field(
                item,
                &[
                    "CycleCapacityUsedPrecise",
                    "CycleCapacityUsed",
                    "CapacityUsedPrecise",
                    "CapacityUsed",
                ],
            )?;
            Some((total? - used).max(0.0))
        });
        let Some(remaining) = rem else { continue };
        let name = item
            .get("PackageName")
            .or_else(|| item.get("packageName"))
            .and_then(Value::as_str)
            .map(str::to_string);
        rem_sum += remaining.max(0.0);
        if let Some(t) = total {
            total_sum += t.max(0.0);
            has_total = true;
        }
        packages.push(WorkbuddyPackageQuota {
            name,
            remaining: (remaining.max(0.0) * 100.0).round() / 100.0,
            total: total.map(|t| (t * 100.0).round() / 100.0),
            expire_at: None,
        });
    }

    Some(WorkbuddyUsageSnapshot {
        remaining: (rem_sum * 100.0).round() / 100.0,
        total: has_total.then_some((total_sum * 100.0).round() / 100.0),
        packages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    #[test]
    fn imports_codebuddy_session_json_without_leaking_tokens_to_db() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = WorkbuddyService::new(db.clone(), secrets);

        let raw = r#"{
            "backend": "domestic",
            "endpoint": "https://copilot.tencent.com",
            "machineId": "mach-99",
            "auth": {
                "accessToken": "wb_secret_access_123",
                "refreshToken": "wb_secret_refresh_456",
                "domain": "copilot.tencent.com",
                "expiresAt": 4102444800000
            },
            "account": {
                "uid": "1000888",
                "nickname": "小伍"
            }
        }"#;
        let acct = svc.import_json(raw, None, Some("主力".into())).unwrap();
        assert_eq!(acct.backend, WorkbuddyBackend::Domestic);
        assert_eq!(acct.label, "小伍（国内版）");
        assert!(acct.has_refresh);
        assert_eq!(
            svc.access_secret(acct.id.as_str()).unwrap().expose(),
            "wb_secret_access_123"
        );
        assert_eq!(
            svc.refresh_secret(acct.id.as_str()).unwrap().expose(),
            "wb_secret_refresh_456"
        );

        let row_dump: String = db
            .with(|c| {
                c.query_row(
                    "SELECT account_ref || '|' || COALESCE(nickname, '') || '|' || endpoint FROM workbuddy_accounts WHERE id = ?1",
                    [acct.id.as_str()],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert!(!row_dump.contains("wb_secret_access_123"));
        assert!(!row_dump.contains("wb_secret_refresh_456"));
    }

    #[test]
    fn imports_personal_api_key_and_detects_encrypted_desktop_info() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = WorkbuddyService::new(db, secrets);

        let key_acct = svc
            .import_json(
                "ck_9988776655443322",
                Some(WorkbuddyBackend::Domestic),
                None,
            )
            .unwrap();
        assert_eq!(key_acct.uid.as_deref(), Some("anonymous_55443322"));
        assert!(key_acct.identity().domain.is_none());

        let encrypted_info = r#"{
            "auth": {
                "accessToken": { "$wbEncrypted": 1, "envelope": "cipher" },
                "refreshToken": { "$wbEncrypted": 1, "envelope": "cipher" }
            },
            "account": { "uid": "u_enc" }
        }"#;
        let err = svc.import_json(encrypted_info, None, None).unwrap_err();
        assert!(err.message.contains("加密"), "{}", err.message);
    }
}
