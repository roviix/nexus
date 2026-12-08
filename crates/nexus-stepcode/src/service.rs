//! StepCode 账号服务：浏览器远程登录、本地客户端导入、套餐窗口与活动赠送额度同步。

use crate::protocol::{
    default_stepcode_dir, oasis_headers, parse_grants_total, parse_plan_usage, scan_local_stepcode,
    StepcodeBackend, StepcodeLocalFound, StepcodeQuotaWindow, StepcodeUsage, STATIC_MODELS,
    STEPCODE_VERSION,
};
use nexus_core::{now_iso, AppError, ErrorCode, Result, Secret, StepcodeAccountId};
use nexus_store::{stepcode_secret, Db, SecretStore, StepcodeSecret};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepcodeStatus {
    Active,
    NeedsLogin,
    Dead,
}

impl StepcodeStatus {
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
pub struct StepcodeAccount {
    pub id: StepcodeAccountId,
    pub account_ref: String,
    pub label: String,
    pub backend: StepcodeBackend,
    pub uid: Option<String>,
    pub device_id: String,
    pub plan: Option<String>,
    pub status: StepcodeStatus,
    pub enabled: bool,
    pub note: Option<String>,
    pub has_api_key: bool,
    pub has_oasis: bool,
    pub usage: Option<StepcodeUsage>,
    pub models: Vec<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl StepcodeAccount {
    pub fn usable(&self) -> bool {
        self.enabled && self.status == StepcodeStatus::Active && self.has_api_key
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepcodeProbe {
    pub present: bool,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepcodeImportReport {
    pub accounts: Vec<StepcodeAccount>,
    pub created: usize,
    pub updated: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepcodeLoginSession {
    pub session_id: String,
    pub backend: StepcodeBackend,
    pub authorize_url: String,
    pub interval_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepcodeLoginPollStatus {
    Pending {
        #[serde(rename = "intervalMs")]
        interval_ms: u64,
    },
    Authorized {
        account: Box<StepcodeAccount>,
    },
    Failed {
        message: String,
    },
}

struct PendingCliLogin {
    backend: StepcodeBackend,
    flow_id: String,
    poll_token: String,
    interval_ms: u64,
    created_at: Instant,
}

pub struct StepcodeService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    pending_logins: Mutex<HashMap<String, PendingCliLogin>>,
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

impl StepcodeService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            pending_logins: Mutex::new(HashMap::new()),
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

    pub fn probe_local(&self) -> StepcodeProbe {
        let Some(dir) = default_stepcode_dir() else {
            return StepcodeProbe {
                present: false,
                path: "~/.stepcode/auth.json".into(),
            };
        };
        let p = dir.join("auth.json");
        StepcodeProbe {
            present: p.is_file(),
            path: p.display().to_string(),
        }
    }

    pub fn list(&self) -> Result<Vec<StepcodeAccount>> {
        let rows = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, backend, uid, display_name, device_id, plan, status,
                        enabled, note, has_oasis, usage_json, models_json,
                        last_checked_at, last_error, created_at, updated_at
                 FROM stepcode_accounts ORDER BY created_at ASC",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)? != 0,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, i64>(10)? != 0,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, String>(15)?,
                    r.get::<_, String>(16)?,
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
            backend_s,
            uid,
            display_name,
            device_id,
            plan,
            status_s,
            enabled,
            note,
            has_oasis_col,
            usage_json,
            models_json,
            last_checked_at,
            last_error,
            created_at,
            updated_at,
        ) in rows
        {
            let id = StepcodeAccountId::from_raw(raw_id);
            let backend = StepcodeBackend::parse(&backend_s);
            let has_api_key = self
                .secrets
                .get(&stepcode_secret(&id, StepcodeSecret::ApiKey))
                .ok()
                .flatten()
                .is_some();
            let has_oasis = has_oasis_col
                || self
                    .secrets
                    .get(&stepcode_secret(&id, StepcodeSecret::OasisAccess))
                    .ok()
                    .flatten()
                    .is_some();
            let label = display_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "StepCode {} · {}",
                        backend.display_label(),
                        &account_ref[account_ref.len().saturating_sub(6)..]
                    )
                });
            let usage = usage_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<StepcodeUsage>(s).ok());
            let models = models_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();

            list.push(StepcodeAccount {
                id,
                account_ref,
                label,
                backend,
                uid,
                device_id,
                plan,
                status: StepcodeStatus::parse(&status_s),
                enabled,
                note,
                has_api_key,
                has_oasis,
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

    pub fn get(&self, id: &StepcodeAccountId) -> Result<StepcodeAccount> {
        self.list()?
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "找不到这个 StepCode 账号"))
    }

    pub fn find_by_label_or_id(&self, key: &str) -> Option<StepcodeAccount> {
        let k = key.trim();
        self.list()
            .ok()?
            .into_iter()
            .find(|a| a.id.as_str().eq_ignore_ascii_case(k) || a.label.eq_ignore_ascii_case(k))
    }

    pub fn mark_auth_failed(&self, label_or_id: &str, reason: &str) {
        if let Some(acct) = self.find_by_label_or_id(label_or_id) {
            let now = now_iso();
            let _ = self.db.with(|conn| {
                conn.execute(
                    "UPDATE stepcode_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![reason, now, acct.id.as_str()],
                )
            });
        }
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

    pub fn api_key(&self, id: &StepcodeAccountId) -> Result<Secret> {
        self.secrets
            .get(&stepcode_secret(id, StepcodeSecret::ApiKey))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "这个 StepCode 账号的密钥不在本机了，请重新登录或导入。",
                )
            })
    }

    pub async fn start_login(&self, backend: StepcodeBackend) -> Result<StepcodeLoginSession> {
        let mut rand_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut rand_bytes);
        let poll_token = hex_encode(&rand_bytes);
        let auth_base = backend.auth_base();
        let platform_str = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);

        let resp = self
            .http_client()
            .post(format!("{auth_base}/api/stdhttp/v1/cli-login/init"))
            .header("Authorization", format!("Bearer {poll_token}"))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&json!({
                "profile": backend.as_str(),
                "origin": auth_base,
                "client": {
                    "name": "stepcode",
                    "version": STEPCODE_VERSION,
                    "platform": platform_str,
                }
            }))
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("发起 StepCode 网页登录失败：{e}")))?;

        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::upstream(format!("解析 StepCode 登录响应失败：{e}")))?;
        let flow_id = body
            .get("flow_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::upstream("StepCode 未返回登录会话编号"))?
            .to_string();
        let interval_sec = body
            .get("poll_interval_sec")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .clamp(1, 10);
        let interval_ms = interval_sec * 1000;
        let authorize_url = format!("{auth_base}/cli-login-remote?flow_id={flow_id}");

        let session_id = uuid::Uuid::new_v4().to_string();
        {
            let mut map = self
                .pending_logins
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|_, f| f.created_at.elapsed() < Duration::from_secs(900));
            map.insert(
                session_id.clone(),
                PendingCliLogin {
                    backend,
                    flow_id,
                    poll_token,
                    interval_ms,
                    created_at: Instant::now(),
                },
            );
        }

        Ok(StepcodeLoginSession {
            session_id,
            backend,
            authorize_url,
            interval_ms,
        })
    }

    pub async fn poll_login(
        &self,
        session_id: &str,
        note: Option<&str>,
    ) -> Result<StepcodeLoginPollStatus> {
        let (backend, flow_id, poll_token, interval_ms) = {
            let map = self
                .pending_logins
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(f) = map.get(session_id) else {
                return Ok(StepcodeLoginPollStatus::Failed {
                    message: "本次登录会话已结束，请重新打开网页登录".into(),
                });
            };
            (
                f.backend,
                f.flow_id.clone(),
                f.poll_token.clone(),
                f.interval_ms,
            )
        };

        let url = format!(
            "{}/api/stdhttp/v1/cli-login/poll/{flow_id}",
            backend.auth_base()
        );
        let resp = self
            .http_client()
            .get(&url)
            .header("Authorization", format!("Bearer {poll_token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("查询 StepCode 登录状态失败：{e}")))?;

        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let state = body
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("pending");
        if state == "pending" {
            return Ok(StepcodeLoginPollStatus::Pending { interval_ms });
        }
        if state == "failed" || state == "expired" {
            self.pending_logins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(session_id);
            return Ok(StepcodeLoginPollStatus::Failed {
                message: "网页端取消了授权或登录已超时，请重试".into(),
            });
        }
        if state != "ready" {
            return Ok(StepcodeLoginPollStatus::Pending { interval_ms });
        }

        let api_key = body
            .pointer("/credential/api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::upstream("登录已完成但未返回 StepCode 密钥"))?
            .to_string();
        let uid = body
            .get("uid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let oasis_access = body
            .pointer("/credential/login/access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let oasis_refresh = body
            .pointer("/credential/login/refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let device_id = body
            .pointer("/credential/login/device_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let app_id = body
            .pointer("/credential/login/app_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        self.pending_logins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);

        let (acct, _) = self.upsert_found(
            StepcodeLocalFound {
                api_key,
                backend,
                uid,
                oasis_access,
                oasis_refresh,
                device_id,
                app_id,
            },
            note,
        )?;
        let refreshed = self.refresh_quota(&acct.id).await.unwrap_or(acct);
        Ok(StepcodeLoginPollStatus::Authorized {
            account: Box::new(refreshed),
        })
    }

    pub fn upsert_found(
        &self,
        found: StepcodeLocalFound,
        note: Option<&str>,
    ) -> Result<(StepcodeAccount, bool)> {
        let seed = found.uid.as_deref().unwrap_or(&found.api_key);
        let hash = sha256_hex(seed);
        let account_ref = format!("{}:{}", found.backend.as_str(), &hash[..16]);
        let short = &hash[..6];
        let label = format!("StepCode {} · {short}", found.backend.display_label());
        let dev_id = found
            .device_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let has_oasis = i64::from(
            found.oasis_access.as_deref().is_some_and(|s| !s.is_empty())
                && found
                    .oasis_refresh
                    .as_deref()
                    .is_some_and(|s| !s.is_empty()),
        );
        let now = now_iso();

        let existing = self
            .list()?
            .into_iter()
            .find(|a| a.account_ref == account_ref);

        let (id, created) = match existing {
            Some(ex) => {
                let next_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or(ex.note);
                let next_uid = found.uid.or(ex.uid);
                self.db.with(|conn| {
                    conn.execute(
                        "UPDATE stepcode_accounts
                         SET display_name = ?1, backend = ?2, uid = ?3, device_id = ?4,
                             status = 'active', note = ?5, has_oasis = ?6, last_error = NULL, updated_at = ?7
                         WHERE id = ?8",
                        rusqlite::params![
                            label,
                            found.backend.as_str(),
                            next_uid,
                            dev_id,
                            next_note,
                            has_oasis,
                            now,
                            ex.id.as_str()
                        ],
                    )
                })?;
                (ex.id, false)
            }
            None => {
                let id = StepcodeAccountId::new();
                let clean_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                self.db.with(|conn| {
                    conn.execute(
                        "INSERT INTO stepcode_accounts
                         (id, account_ref, display_name, backend, uid, device_id, status, enabled, note, has_oasis, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', 1, ?7, ?8, ?9, ?9)",
                        rusqlite::params![
                            id.as_str(),
                            account_ref,
                            label,
                            found.backend.as_str(),
                            found.uid,
                            dev_id,
                            clean_note,
                            has_oasis,
                            now
                        ],
                    )
                })?;
                (id, true)
            }
        };

        self.secrets.set(
            &stepcode_secret(&id, StepcodeSecret::ApiKey),
            &Secret::new(found.api_key),
        )?;
        if let Some(oa) = found.oasis_access.filter(|s| !s.trim().is_empty()) {
            self.secrets.set(
                &stepcode_secret(&id, StepcodeSecret::OasisAccess),
                &Secret::new(oa),
            )?;
        }
        if let Some(or) = found.oasis_refresh.filter(|s| !s.trim().is_empty()) {
            self.secrets.set(
                &stepcode_secret(&id, StepcodeSecret::OasisRefresh),
                &Secret::new(or),
            )?;
        }

        Ok((self.get(&id)?, created))
    }

    pub async fn import_local(&self, note: Option<&str>) -> Result<StepcodeImportReport> {
        let found = scan_local_stepcode(None)?;
        let (acct, is_new) = self.upsert_found(found, note)?;
        let refreshed = if acct.has_oasis {
            self.refresh_quota(&acct.id).await.unwrap_or(acct)
        } else {
            acct
        };
        Ok(StepcodeImportReport {
            accounts: vec![refreshed],
            created: usize::from(is_new),
            updated: usize::from(!is_new),
        })
    }

    pub async fn import_text(
        &self,
        text: &str,
        backend: Option<StepcodeBackend>,
        note: Option<&str>,
    ) -> Result<StepcodeImportReport> {
        let trimmed = text.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            return Err(AppError::invalid("粘贴内容不能为空"));
        }

        let found = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 格式无法解析：{e}")))?;
            let step = v.get("step").or_else(|| v.get("credentials")).unwrap_or(&v);
            let api_key = step
                .get("access")
                .or_else(|| step.get("api_key"))
                .or_else(|| step.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::invalid("JSON 里没有找到 StepCode 的 access 或 api_key"))?
                .to_string();
            let resolved_backend = backend.unwrap_or_else(|| {
                step.get("profile")
                    .or_else(|| v.get("backend"))
                    .and_then(Value::as_str)
                    .map(StepcodeBackend::parse)
                    .unwrap_or(StepcodeBackend::StepPlan)
            });
            let uid = step
                .get("uid")
                .or_else(|| v.get("uid"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let oasis_access = step
                .get("oasisAccess")
                .or_else(|| step.get("oasis_access"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let oasis_refresh = step
                .get("oasisRefresh")
                .or_else(|| step.get("oasis_refresh"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let device_id = v
                .get("deviceId")
                .or_else(|| v.get("device_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            StepcodeLocalFound {
                api_key,
                backend: resolved_backend,
                uid,
                oasis_access,
                oasis_refresh,
                device_id,
                app_id: None,
            }
        } else {
            let line = trimmed.lines().next().unwrap_or("").trim();
            if line.len() < 12 || line.chars().any(char::is_whitespace) {
                return Err(AppError::invalid(
                    "没认出这段 StepCode 凭证，请粘贴 auth.json 或有效的 StepCode 密钥。",
                ));
            }
            StepcodeLocalFound {
                api_key: line.to_string(),
                backend: backend.unwrap_or(StepcodeBackend::StepPlan),
                uid: None,
                oasis_access: None,
                oasis_refresh: None,
                device_id: None,
                app_id: None,
            }
        };

        let (acct, is_new) = self.upsert_found(found, note)?;
        Ok(StepcodeImportReport {
            accounts: vec![acct],
            created: usize::from(is_new),
            updated: usize::from(!is_new),
        })
    }

    pub fn export_json(&self, id_str: &str) -> Result<String> {
        let id = StepcodeAccountId::from_raw(id_str.to_string());
        let acct = self.get(&id)?;
        let key = self.api_key(&id)?;
        let oa = self
            .secrets
            .get(&stepcode_secret(&id, StepcodeSecret::OasisAccess))?
            .map(|s| s.expose().to_string());
        let or = self
            .secrets
            .get(&stepcode_secret(&id, StepcodeSecret::OasisRefresh))?
            .map(|s| s.expose().to_string());
        Ok(json!({
            "platform": "stepcode",
            "type": "apikey",
            "backend": acct.backend.as_str(),
            "name": acct.label,
            "uid": acct.uid,
            "deviceId": acct.device_id,
            "note": acct.note,
            "credentials": {
                "apiKey": key.expose(),
                "profile": acct.backend.as_str(),
                "oasisAccess": oa,
                "oasisRefresh": or,
            }
        })
        .to_string())
    }

    pub async fn refresh_quota(&self, id: &StepcodeAccountId) -> Result<StepcodeAccount> {
        let acct = self.get(id)?;
        let key = self.api_key(id)?;
        let http = self.http_client();

        let mut plan_name: Option<String> = acct.plan.clone();
        let mut windows: Vec<StepcodeQuotaWindow> = Vec::new();
        let mut grant_remaining: Option<f64> = None;
        let mut grant_total: Option<f64> = None;
        let mut grant_expires_at_ms: Option<i64> = None;
        let mut payg_balance: Option<f64> = None;

        // 1. Step Plan 5h / 7d 窗口
        if let Ok(resp) = http
            .get(acct.backend.plan_usage_url())
            .header("Authorization", format!("Bearer {}", key.expose()))
            .header("Accept", "application/json")
            .send()
            .await
        {
            if resp.status().as_u16() == 401 {
                let now = now_iso();
                let _ = self.db.with(|conn| {
                    conn.execute(
                        "UPDATE stepcode_accounts SET status = 'needs_login', last_error = '密钥已失效，请重新登录', updated_at = ?1 WHERE id = ?2",
                        rusqlite::params![now, id.as_str()],
                    )
                });
                return Err(AppError::new(
                    ErrorCode::Unauthorized,
                    "StepCode 密钥已失效，请重新登录或导入。",
                ));
            }
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    let (p, w) = parse_plan_usage(&v);
                    if p.is_some() {
                        plan_name = p;
                    }
                    windows = w;
                }
            }
        }

        // 2. StepCode 赠送活动额度（若有 Oasis 会话）
        let oa_opt = self
            .secrets
            .get(&stepcode_secret(id, StepcodeSecret::OasisAccess))?
            .map(|s| s.expose().to_string());
        let or_opt = self
            .secrets
            .get(&stepcode_secret(id, StepcodeSecret::OasisRefresh))?
            .map(|s| s.expose().to_string());

        if let (Some(mut oa), Some(mut or)) = (oa_opt, or_opt) {
            let app_id = if acct.backend.is_oversea() {
                "20700"
            } else {
                "10300"
            };
            let grants_url = format!(
                "{}/api/step.openapi.devcenter.Dashboard/ListMyCreditGrants",
                acct.backend.auth_base()
            );
            let mut resp_opt = http
                .post(&grants_url)
                .headers_from_pairs(&oasis_headers(&oa, &or, &acct.device_id, app_id))
                .body("{}")
                .send()
                .await
                .ok();

            if resp_opt
                .as_ref()
                .is_some_and(|r| r.status().as_u16() == 401)
            {
                // 单次轮换续期 Oasis Token（拒绝未激活的匿名回退票据）
                let refresh_url = format!(
                    "{}/passport/proto.api.passport.v1.PassportService/RefreshToken",
                    acct.backend.auth_base()
                );
                if let Ok(r_resp) = http
                    .post(&refresh_url)
                    .headers_from_pairs(&oasis_headers(&oa, &or, &acct.device_id, app_id))
                    .body("{}")
                    .send()
                    .await
                {
                    if let Ok(rv) = r_resp.json::<Value>().await {
                        let activated = rv.get("activated").and_then(Value::as_bool);
                        let new_a = rv.pointer("/accessToken/raw").and_then(Value::as_str);
                        let new_r = rv.pointer("/refreshToken/raw").and_then(Value::as_str);
                        if activated != Some(false) {
                            if let (Some(na), Some(nr)) = (new_a, new_r) {
                                oa = na.to_string();
                                or = nr.to_string();
                                let _ = self.secrets.set(
                                    &stepcode_secret(id, StepcodeSecret::OasisAccess),
                                    &Secret::new(oa.clone()),
                                );
                                let _ = self.secrets.set(
                                    &stepcode_secret(id, StepcodeSecret::OasisRefresh),
                                    &Secret::new(or.clone()),
                                );
                                resp_opt = http
                                    .post(&grants_url)
                                    .headers_from_pairs(&oasis_headers(
                                        &oa,
                                        &or,
                                        &acct.device_id,
                                        app_id,
                                    ))
                                    .body("{}")
                                    .send()
                                    .await
                                    .ok();
                            }
                        }
                    }
                }
            }

            if let Some(resp) = resp_opt {
                if resp.status().is_success() {
                    if let Ok(gv) = resp.json::<Value>().await {
                        if let Some((rem, tot, exp)) = parse_grants_total(&gv) {
                            grant_remaining = Some(rem);
                            grant_total = Some(tot);
                            grant_expires_at_ms = exp;
                            if plan_name.is_none() {
                                plan_name = Some("StepCode 活动额度".into());
                            }
                            let used_pct = ((tot - rem) / tot * 100.0).clamp(0.0, 100.0);
                            windows.insert(
                                0,
                                StepcodeQuotaWindow {
                                    id: "grant".into(),
                                    label: "活动赠送".into(),
                                    used_percent: used_pct,
                                    reset_at_ms: exp,
                                },
                            );
                        }
                    }
                }
            }
        }

        // 3. 按量账户余额（兜底）
        if !acct.backend.is_plan() || windows.is_empty() {
            if let Ok(resp) = http
                .get(acct.backend.payg_accounts_url())
                .header("Authorization", format!("Bearer {}", key.expose()))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        payg_balance = v.get("balance").and_then(Value::as_f64);
                    }
                }
            }
        }

        // 4. 模型目录
        let mut models: Vec<String> = Vec::new();
        if let Ok(resp) = http
            .get(format!("{}/models", acct.backend.api_base()))
            .header("Authorization", format!("Bearer {}", key.expose()))
            .header("x-step-client", "stepcode-desktop")
            .header("User-Agent", format!("StepCode/{STEPCODE_VERSION}"))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(arr) = v.get("data").and_then(Value::as_array) {
                        for item in arr {
                            let mtype =
                                item.get("model_type").and_then(Value::as_str).unwrap_or("");
                            if !mtype.is_empty() && mtype != "大语言模型" && mtype != "路由模型"
                            {
                                continue;
                            }
                            if let Some(mid) = item.get("id").and_then(Value::as_str).map(str::trim)
                            {
                                if !mid.is_empty()
                                    && !models.iter().any(|x| x.eq_ignore_ascii_case(mid))
                                {
                                    models.push(mid.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        for &m in STATIC_MODELS {
            if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
                models.push(m.to_string());
            }
        }

        let now = now_iso();
        let effective_plan = plan_name.or_else(|| Some(acct.backend.display_label().to_string()));
        let usage = StepcodeUsage {
            plan_name: effective_plan.clone(),
            windows,
            grant_remaining,
            grant_total,
            grant_expires_at_ms,
            payg_balance,
            checked_at: now.clone(),
        };
        let usage_str = serde_json::to_string(&usage).ok();
        let models_str = serde_json::to_string(&models).ok();

        self.db.with(|conn| {
            conn.execute(
                "UPDATE stepcode_accounts
                 SET plan = COALESCE(?1, plan), status = 'active',
                     usage_json = ?2, models_json = ?3,
                     last_checked_at = ?4, last_error = NULL, updated_at = ?4
                 WHERE id = ?5",
                rusqlite::params![effective_plan, usage_str, models_str, now, id.as_str()],
            )
        })?;

        self.get(id)
    }

    pub fn remove(&self, id: &StepcodeAccountId) -> Result<()> {
        for k in StepcodeSecret::ALL {
            let _ = self.secrets.delete(&stepcode_secret(id, k));
        }
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM stepcode_accounts WHERE id = ?1",
                rusqlite::params![id.as_str()],
            )
        })?;
        Ok(())
    }

    pub fn set_enabled(&self, id: &StepcodeAccountId, enabled: bool) -> Result<StepcodeAccount> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE stepcode_accounts SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![i64::from(enabled), now, id.as_str()],
            )
        })?;
        self.get(id)
    }

    pub fn set_note(&self, id: &StepcodeAccountId, note: Option<&str>) -> Result<StepcodeAccount> {
        let now = now_iso();
        let clean = note.map(str::trim).filter(|s| !s.is_empty());
        self.db.with(|conn| {
            conn.execute(
                "UPDATE stepcode_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![clean, now, id.as_str()],
            )
        })?;
        self.get(id)
    }
}

trait RequestBuilderPairs {
    fn headers_from_pairs(self, pairs: &[(&'static str, String)]) -> Self;
}

impl RequestBuilderPairs for reqwest::RequestBuilder {
    fn headers_from_pairs(mut self, pairs: &[(&'static str, String)]) -> Self {
        for (k, v) in pairs {
            self = self.header(*k, v);
        }
        self
    }
}

fn sha256_hex(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    hex_encode(&d)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    #[tokio::test]
    async fn imports_stepcode_auth_json_and_exports_roundtrip() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = StepcodeService::new(db, secrets);

        let rep = svc
            .import_text(
                r#"{"step":{"access":"sk-step-99","profile":"step_plan","uid":"u-step"}}"#,
                None,
                Some("测试号"),
            )
            .await
            .unwrap();
        assert_eq!(rep.created, 1);
        let acct = &rep.accounts[0];
        assert!(acct.usable());
        assert_eq!(svc.api_key(&acct.id).unwrap().expose(), "sk-step-99");
        let exported = svc.export_json(acct.id.as_str()).unwrap();
        assert!(exported.contains("sk-step-99"));
    }
}
