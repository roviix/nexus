//! MiniMax Code 账号服务：设备码登录、一次性刷新令牌单飞续期、套餐额度与积分同步。

use crate::protocol::{
    mcode_query_string, mcode_sign_headers, parse_remains_windows, same_host_redirect_policy,
    MinimaxRegion, MinimaxUsage, CLIENT_ID, OAUTH_AUDIENCE, OAUTH_SCOPE, STATIC_MODELS,
};
use base64::Engine;
use nexus_core::{now_iso, AppError, ErrorCode, MinimaxAccountId, Result, Secret};
use nexus_store::{minimax_secret, Db, MinimaxSecret, SecretStore};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MinimaxStatus {
    Active,
    NeedsLogin,
    Dead,
}

impl MinimaxStatus {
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
pub struct MinimaxAccount {
    pub id: MinimaxAccountId,
    pub account_ref: String,
    pub label: String,
    pub region: MinimaxRegion,
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub workspace_id: Option<String>,
    pub group_id: Option<String>,
    pub plan_type: Option<String>,
    pub status: MinimaxStatus,
    pub enabled: bool,
    pub note: Option<String>,
    pub has_access: bool,
    pub has_refresh: bool,
    pub access_expires_at: Option<i64>,
    pub usage: Option<MinimaxUsage>,
    pub models: Vec<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl MinimaxAccount {
    pub fn usable(&self) -> bool {
        self.enabled
            && self.status == MinimaxStatus::Active
            && (self.has_access || self.has_refresh)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimaxDeviceSession {
    pub session_id: String,
    pub region: MinimaxRegion,
    pub user_code: String,
    pub authorize_url: String,
    pub interval_ms: u64,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MinimaxPollStatus {
    Pending {
        #[serde(rename = "intervalMs")]
        interval_ms: u64,
    },
    Authorized {
        account: Box<MinimaxAccount>,
    },
    Failed {
        message: String,
    },
}

struct PendingDeviceFlow {
    region: MinimaxRegion,
    user_code: String,
    device_code: Option<String>,
    code_verifier: String,
    interval_ms: u64,
    created_at: Instant,
}

pub struct MinimaxService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    pending_flows: Mutex<HashMap<String, PendingDeviceFlow>>,
    refresh_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

fn build_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .redirect(same_host_redirect_policy())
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

impl MinimaxService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            pending_flows: Mutex::new(HashMap::new()),
            refresh_locks: Mutex::new(HashMap::new()),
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
        let mut map = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn list(&self) -> Result<Vec<MinimaxAccount>> {
        let rows = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, display_name, backend, email, uid, group_id,
                        plan, status, enabled, note, access_expires_at, usage_json, models_json,
                        last_checked_at, last_error, created_at, updated_at
                 FROM minimax_accounts ORDER BY created_at ASC",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)? != 0,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, String>(16)?,
                    r.get::<_, String>(17)?,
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
            region_s,
            email,
            user_id,
            group_id,
            plan_type,
            status_s,
            enabled,
            note,
            access_expires_at_s,
            usage_json,
            models_json,
            last_checked_at,
            last_error,
            created_at,
            updated_at,
        ) in rows
        {
            let id = MinimaxAccountId::from_raw(raw_id);
            let region = MinimaxRegion::parse(&region_s);
            let label = display_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    email
                        .as_deref()
                        .map(|e| format!("{e} · {}", region.display_label()))
                        .unwrap_or_else(|| {
                            format!(
                                "MiniMax {} · {}",
                                region.display_label(),
                                &account_ref[account_ref.len().saturating_sub(6)..]
                            )
                        })
                });
            let access_expires_at = access_expires_at_s
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok());
            let workspace_id: Option<String> = None;
            let has_access = self
                .secrets
                .get(&minimax_secret(&id, MinimaxSecret::Access))
                .ok()
                .flatten()
                .is_some();
            let has_refresh = self
                .secrets
                .get(&minimax_secret(&id, MinimaxSecret::Refresh))
                .ok()
                .flatten()
                .is_some();
            let usage = usage_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<MinimaxUsage>(s).ok());
            let models = models_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();
            list.push(MinimaxAccount {
                id,
                account_ref,
                label,
                region,
                email,
                user_id,
                workspace_id,
                group_id,
                plan_type,
                status: MinimaxStatus::parse(&status_s),
                enabled,
                note,
                has_access,
                has_refresh,
                access_expires_at,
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

    pub fn get(&self, id: &MinimaxAccountId) -> Result<MinimaxAccount> {
        self.list()?
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "找不到这个 MiniMax 账号"))
    }

    pub fn find_by_label_or_id(&self, key: &str) -> Option<MinimaxAccount> {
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
                    "UPDATE minimax_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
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

    pub async fn start_device_login(&self, region: MinimaxRegion) -> Result<MinimaxDeviceSession> {
        let mut raw_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut raw_bytes);
        let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw_bytes);
        let challenge_hash = Sha256::digest(verifier.as_bytes());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(challenge_hash);

        let url = format!("{}/oauth2/device/code", region.account_base());
        let form = [
            ("client_id", CLIENT_ID),
            ("scope", OAUTH_SCOPE),
            ("audience", OAUTH_AUDIENCE),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
        ];
        let resp = self
            .http_client()
            .post(&url)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("发起 MiniMax 设备码授权失败：{e}")))?;

        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::upstream(format!("解析 MiniMax 设备码响应失败：{e}")))?;
        if !status.is_success() {
            let msg = body
                .get("error_description")
                .or_else(|| body.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("MiniMax 拒绝了设备码请求");
            return Err(AppError::upstream(format!("MiniMax 授权启动失败：{msg}")));
        }

        let user_code = body
            .get("user_code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::upstream("MiniMax 未返回设备验证码"))?
            .to_string();
        let device_code = body
            .get("device_code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let authorize_url = body
            .get("verification_uri_complete")
            .or_else(|| body.get("verification_uri"))
            .or_else(|| body.get("verification_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| region.account_base())
            .to_string();

        let raw_exp = body
            .get("expires_in")
            .or_else(|| body.get("expired_in"))
            .and_then(Value::as_i64)
            .unwrap_or(600);
        let now_ms = now_epoch_ms();
        let expires_in_secs = if raw_exp > 1_000_000_000_000 {
            ((raw_exp - now_ms) / 1000).max(60) as u64
        } else {
            raw_exp.max(60) as u64
        };

        let raw_interval = body.get("interval").and_then(Value::as_u64).unwrap_or(3);
        let interval_ms = if device_code.is_some() {
            raw_interval.clamp(2, 15) * 1000
        } else if raw_interval >= 500 {
            raw_interval.clamp(1500, 15000)
        } else {
            raw_interval.clamp(2, 15) * 1000
        };

        let session_id = uuid::Uuid::new_v4().to_string();
        {
            let mut map = self.pending_flows.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, f| f.created_at.elapsed() < Duration::from_secs(900));
            map.insert(
                session_id.clone(),
                PendingDeviceFlow {
                    region,
                    user_code: user_code.clone(),
                    device_code,
                    code_verifier: verifier,
                    interval_ms,
                    created_at: Instant::now(),
                },
            );
        }

        Ok(MinimaxDeviceSession {
            session_id,
            region,
            user_code,
            authorize_url,
            interval_ms,
            expires_in_secs,
        })
    }

    pub async fn poll_device_login(
        &self,
        session_id: &str,
        note: Option<&str>,
    ) -> Result<MinimaxPollStatus> {
        let (region, user_code, device_code, verifier, mut interval_ms) = {
            let map = self.pending_flows.lock().unwrap_or_else(|e| e.into_inner());
            let Some(f) = map.get(session_id) else {
                return Ok(MinimaxPollStatus::Failed {
                    message: "本次登录会话已结束，请重新发起授权".into(),
                });
            };
            (
                f.region,
                f.user_code.clone(),
                f.device_code.clone(),
                f.code_verifier.clone(),
                f.interval_ms,
            )
        };

        let url = format!("{}/oauth2/token", region.account_base());
        let mut form = vec![
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier.as_str()),
        ];
        if let Some(dc) = &device_code {
            form.push(("device_code", dc.as_str()));
        } else {
            form.push(("user_code", user_code.as_str()));
        }

        let resp = self
            .http_client()
            .post(&url)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("轮询 MiniMax 授权结果失败：{e}")))?;

        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let err_code = body
            .get("error")
            .or_else(|| body.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");

        if err_code == "authorization_pending" || err_code == "pending" {
            return Ok(MinimaxPollStatus::Pending { interval_ms });
        }
        if err_code == "slow_down" {
            interval_ms = (interval_ms + 5000).min(20000);
            if let Some(f) = self
                .pending_flows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(session_id)
            {
                f.interval_ms = interval_ms;
            }
            return Ok(MinimaxPollStatus::Pending { interval_ms });
        }
        if matches!(
            err_code,
            "denied" | "access_denied" | "expired" | "expired_token"
        ) {
            self.pending_flows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(session_id);
            return Ok(MinimaxPollStatus::Failed {
                message: "网页端已拒绝授权或验证码已过期，请重新打开登录".into(),
            });
        }

        let Some(access) = body
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(MinimaxPollStatus::Pending { interval_ms });
        };
        let refresh = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600);

        self.pending_flows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);

        let acct = self
            .save_tokens(region, access, refresh.as_deref(), Some(expires_in), note)
            .await?;
        let refreshed = self.refresh_quota(&acct.id).await.unwrap_or(acct);
        Ok(MinimaxPollStatus::Authorized {
            account: Box::new(refreshed),
        })
    }

    pub async fn import_text(
        &self,
        text: &str,
        region: MinimaxRegion,
        note: Option<&str>,
    ) -> Result<MinimaxAccount> {
        let trimmed = text.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            return Err(AppError::invalid("粘贴内容不能为空"));
        }

        let mut effective_region = region;
        let mut effective_note = note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (access, refresh) = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 格式无法解析：{e}")))?;
            let creds = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
            if let Some(reg_raw) = v
                .get("region")
                .or_else(|| creds.get("region"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                effective_region = MinimaxRegion::parse(reg_raw);
            }
            if effective_note.is_none() {
                effective_note = v
                    .get("note")
                    .or_else(|| v.get("notes"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            let acc = creds
                .get("access_token")
                .or_else(|| creds.get("accessToken"))
                .or_else(|| creds.get("token"))
                .or_else(|| v.get("access_token"))
                .or_else(|| v.get("accessToken"))
                .or_else(|| v.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::invalid("JSON 里缺少 access_token"))?
                .to_string();
            let refr = creds
                .get("refresh_token")
                .or_else(|| creds.get("refreshToken"))
                .or_else(|| v.get("refresh_token"))
                .or_else(|| v.get("refreshToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            (acc, refr)
        } else if let Some((a, r)) = trimmed.split_once("----") {
            (
                a.trim().to_string(),
                Some(r.trim().to_string()).filter(|s| !s.is_empty()),
            )
        } else {
            let line = trimmed.lines().next().unwrap_or("").trim();
            if line.len() < 16 || line.chars().any(char::is_whitespace) {
                return Err(AppError::invalid(
                    "没认出这段 MiniMax 凭证，请粘贴包含 access_token 的 JSON 或有效令牌。",
                ));
            }
            (line.to_string(), None)
        };

        self.save_tokens(
            effective_region,
            &access,
            refresh.as_deref(),
            None,
            effective_note.as_deref(),
        )
        .await
    }

    pub fn export_json(&self, id_str: &str) -> Result<String> {
        let id = MinimaxAccountId::from_raw(id_str.to_string());
        let acct = self.get(&id)?;
        let access = self
            .secrets
            .get(&minimax_secret(&id, MinimaxSecret::Access))?
            .map(|s| s.expose().to_string());
        let refresh = self
            .secrets
            .get(&minimax_secret(&id, MinimaxSecret::Refresh))?
            .map(|s| s.expose().to_string());
        if access.is_none() && refresh.is_none() {
            return Err(AppError::new(
                ErrorCode::SecretMissing,
                "这个 MiniMax 账号没有可导出的令牌",
            ));
        }
        Ok(json!({
            "platform": "minimax-code",
            "type": "oauth",
            "region": acct.region.as_str(),
            "name": acct.label,
            "email": acct.email,
            "note": acct.note,
            "credentials": {
                "access_token": access,
                "refresh_token": refresh,
            }
        })
        .to_string())
    }

    pub async fn save_tokens(
        &self,
        region: MinimaxRegion,
        access: &str,
        refresh: Option<&str>,
        expires_in_secs: Option<i64>,
        note: Option<&str>,
    ) -> Result<MinimaxAccount> {
        let (jwt_sub, jwt_exp_ms) = parse_jwt_claims(access);
        let exp_ms = expires_in_secs
            .map(|s| now_epoch_ms() + s * 1000)
            .or(jwt_exp_ms);
        let uid = jwt_sub.clone();
        let ref_seed = uid.as_deref().unwrap_or(access);
        let account_ref = format!("{}:{}", region.as_str(), short_sha256(ref_seed));
        let default_label = format!(
            "MiniMax {} · {}",
            region.display_label(),
            &short_sha256(ref_seed)[..6]
        );
        let now = now_iso();

        let existing = self
            .list()?
            .into_iter()
            .find(|a| a.account_ref == account_ref);

        let exp_str = exp_ms.map(|n| n.to_string());
        let has_ref_flag = i64::from(refresh.is_some_and(|s| !s.trim().is_empty()));
        let id = match existing {
            Some(ex) => {
                let next_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or(ex.note);
                let next_uid = uid.or(ex.user_id);
                self.db.with(|conn| {
                    conn.execute(
                        "UPDATE minimax_accounts
                         SET status = 'active', uid = ?1, access_expires_at = ?2,
                             note = ?3, has_refresh = ?4, last_error = NULL, updated_at = ?5
                         WHERE id = ?6",
                        rusqlite::params![
                            next_uid,
                            exp_str,
                            next_note,
                            has_ref_flag,
                            now,
                            ex.id.as_str()
                        ],
                    )
                })?;
                ex.id
            }
            None => {
                let id = MinimaxAccountId::new();
                let clean_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                self.db.with(|conn| {
                    conn.execute(
                        "INSERT INTO minimax_accounts
                         (id, account_ref, display_name, backend, uid, status, enabled, note, has_refresh, access_expires_at, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'active', 1, ?6, ?7, ?8, ?9, ?9)",
                        rusqlite::params![
                            id.as_str(),
                            account_ref,
                            default_label,
                            region.as_str(),
                            uid,
                            clean_note,
                            has_ref_flag,
                            exp_str,
                            now
                        ],
                    )
                })?;
                id
            }
        };

        self.secrets.set(
            &minimax_secret(&id, MinimaxSecret::Access),
            &Secret::new(access.to_string()),
        )?;
        if let Some(r) = refresh.filter(|s| !s.trim().is_empty()) {
            self.secrets.set(
                &minimax_secret(&id, MinimaxSecret::Refresh),
                &Secret::new(r.to_string()),
            )?;
        }
        self.get(&id)
    }

    /// 获取可用的 `access_token`。由于 MiniMax 的 `refresh_token` 严格一次性消费，
    /// 必须加单账号异步互斥锁并在锁内二次检查过期时间（提前 2 分钟续期）。
    pub async fn access_token(&self, id: &MinimaxAccountId) -> Result<Secret> {
        let _guard = self.lock_for(id.as_str()).lock_owned().await;
        let acct = self.get(id)?;
        let current = self
            .secrets
            .get(&minimax_secret(id, MinimaxSecret::Access))?;
        let now_ms = now_epoch_ms();

        if let Some(tok) = &current {
            let exp = acct
                .access_expires_at
                .or_else(|| parse_jwt_claims(tok.expose()).1);
            if exp.is_none_or(|e| e - now_ms > 120_000) {
                return Ok(tok.clone());
            }
        }

        let Some(refresh) = self
            .secrets
            .get(&minimax_secret(id, MinimaxSecret::Refresh))?
        else {
            if let Some(tok) = current {
                return Ok(tok);
            }
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "这个 MiniMax 账号没有可用的登录令牌，请重新授权登录。",
            ));
        };

        let url = format!("{}/oauth2/token", acct.region.account_base());
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.expose()),
            ("client_id", CLIENT_ID),
            ("scope", OAUTH_SCOPE),
            ("audience", OAUTH_AUDIENCE),
        ];
        let resp = self
            .http_client()
            .post(&url)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("续期 MiniMax 登录态失败：{e}")))?;

        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let err_code = body.get("error").and_then(Value::as_str).unwrap_or("");
            if status == 400 && err_code == "invalid_grant" {
                let now = now_iso();
                let _ = self.db.with(|conn| {
                    conn.execute(
                        "UPDATE minimax_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                        rusqlite::params!["刷新令牌已失效，请重新登录", now, id.as_str()],
                    )?;
                    Ok(())
                });
                return Err(AppError::new(
                    ErrorCode::Unauthorized,
                    "MiniMax 登录已失效，请重新授权登录。",
                ));
            }
            if let Some(tok) = current {
                return Ok(tok);
            }
            return Err(AppError::upstream(format!(
                "续期 MiniMax 登录态返回 {status}"
            )));
        }

        let new_access = body
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::upstream("续期响应缺少 access_token"))?;
        let new_refresh = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600);
        let exp_ms = now_epoch_ms() + expires_in * 1000;
        let now = now_iso();

        self.secrets.set(
            &minimax_secret(id, MinimaxSecret::Access),
            &Secret::new(new_access.to_string()),
        )?;
        if let Some(nr) = new_refresh {
            self.secrets.set(
                &minimax_secret(id, MinimaxSecret::Refresh),
                &Secret::new(nr.to_string()),
            )?;
        }
        let exp_str = exp_ms.to_string();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE minimax_accounts SET status = 'active', access_expires_at = ?1, last_error = NULL, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![exp_str, now, id.as_str()],
            )
        })?;

        Ok(Secret::new(new_access.to_string()))
    }

    pub async fn refresh_quota(&self, id: &MinimaxAccountId) -> Result<MinimaxAccount> {
        let acct = self.get(id)?;
        let token = self.access_token(id).await?;
        let http = self.http_client();

        let mut user_id = acct.user_id.clone().unwrap_or_default();
        let mut email = acct.email.clone();
        let mut display_name: Option<String> = None;
        let mut workspace_id = acct.workspace_id.clone();
        let mut group_id = acct.group_id.clone();
        let mut has_token_plan = false;
        let mut plan_title: Option<String> = acct.plan_type.clone();
        let mut credit_balance: Option<f64> = None;
        let mut checkin_balance: Option<f64> = None;
        let mut windows = Vec::new();

        // 1. 用户信息（签名 GET）
        for &agent_base in acct.region.agent_bases() {
            let now_ms = now_epoch_ms();
            let q = mcode_query_string(acct.region, &user_id, now_ms, false);
            let path_q = format!("/v1/api/user/info?{q}");
            let mut req = http
                .get(format!("{agent_base}{path_q}"))
                .header("Authorization", format!("Bearer {}", token.expose()))
                .header("User-Agent", "MiniMaxCode")
                .header("Accept", "application/json");
            for (k, v) in mcode_sign_headers(&path_q, None, now_ms) {
                req = req.header(k, v);
            }
            if let Ok(resp) = req.send().await {
                if let Ok(v) = resp.json::<Value>().await {
                    if v.pointer("/statusInfo/code").and_then(Value::as_i64) == Some(1000048) {
                        let now = now_iso();
                        let _ = self.db.with(|conn| {
                            conn.execute(
                                "UPDATE minimax_accounts SET status = 'needs_login', last_error = '登录态已被拒绝', updated_at = ?1 WHERE id = ?2",
                                rusqlite::params![now, id.as_str()],
                            )?;
                            Ok(())
                        });
                        return Err(AppError::new(
                            ErrorCode::Unauthorized,
                            "MiniMax 拒绝了当前登录态，请重新授权登录。",
                        ));
                    }
                    if let Some(info) = v.pointer("/data/userInfo") {
                        if let Some(uid) = info.get("realUserID").and_then(|x| {
                            x.as_str()
                                .map(str::to_string)
                                .or_else(|| x.as_i64().map(|n| n.to_string()))
                        }) {
                            if !uid.trim().is_empty() {
                                user_id = uid;
                            }
                        }
                        if let Some(em) = info
                            .get("userEmail")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            email = Some(em.to_string());
                        }
                        if let Some(nm) = info
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            display_name = Some(nm.to_string());
                        }
                    }
                    break;
                }
            }
        }

        // 2. 国内站工作区与会员套餐（国际站无此组接口）
        if acct.region == MinimaxRegion::Cn {
            if let Some(&agent_base) = acct.region.agent_bases().first() {
                let now_ms = now_epoch_ms();
                let q = mcode_query_string(acct.region, &user_id, now_ms, false);
                let path_q = format!("/matrix/api/v1/user/get_user_extra_info?{q}");
                let body_s = "{}";
                let mut req = http
                    .post(format!("{agent_base}{path_q}"))
                    .header("Authorization", format!("Bearer {}", token.expose()))
                    .header("User-Agent", "MiniMaxCode")
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .body(body_s);
                for (k, v) in mcode_sign_headers(&path_q, Some(body_s), now_ms) {
                    req = req.header(k, v);
                }
                if let Ok(resp) = req.send().await {
                    if let Ok(v) = resp.json::<Value>().await {
                        if let Some(ws_arr) =
                            v.pointer("/data/workspaces").and_then(Value::as_array)
                        {
                            let ws = ws_arr
                                .iter()
                                .find(|w| {
                                    w.get("workspace_type").and_then(Value::as_i64) == Some(0)
                                })
                                .or_else(|| ws_arr.first());
                            if let Some(ws) = ws {
                                workspace_id = ws.get("workspace_id").and_then(|x| {
                                    x.as_str()
                                        .map(str::to_string)
                                        .or_else(|| x.as_i64().map(|n| n.to_string()))
                                });
                                group_id = ws
                                    .get("op_group_id")
                                    .and_then(|x| {
                                        x.as_str()
                                            .map(str::to_string)
                                            .or_else(|| x.as_i64().map(|n| n.to_string()))
                                    })
                                    .or(group_id);
                                credit_balance = ws.get("opcredit_balance").and_then(Value::as_f64);
                            }
                        }
                    }
                }

                if let Some(ws_id) = &workspace_id {
                    let now_ms = now_epoch_ms();
                    let q = mcode_query_string(acct.region, &user_id, now_ms, false);
                    let path_q = format!("/matrix/api/v1/commerce/get_membership_info?{q}");
                    let body_val = match ws_id.parse::<i64>() {
                        Ok(n) => json!({ "workspace_id": n }),
                        Err(_) => json!({ "workspace_id": ws_id }),
                    };
                    let body_s = body_val.to_string();
                    let mut req = http
                        .post(format!("{agent_base}{path_q}"))
                        .header("Authorization", format!("Bearer {}", token.expose()))
                        .header("User-Agent", "MiniMaxCode")
                        .header("Content-Type", "application/json")
                        .header("Accept", "application/json")
                        .body(body_s.clone());
                    for (k, v) in mcode_sign_headers(&path_q, Some(&body_s), now_ms) {
                        req = req.header(k, v);
                    }
                    if let Ok(resp) = req.send().await {
                        if let Ok(v) = resp.json::<Value>().await {
                            if let Some(d) = v.get("data") {
                                has_token_plan = d
                                    .get("has_token_plan")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if let Some(gid) = d.get("op_group_id").and_then(|x| {
                                    x.as_str()
                                        .map(str::to_string)
                                        .or_else(|| x.as_i64().map(|n| n.to_string()))
                                }) {
                                    if !gid.is_empty() {
                                        group_id = Some(gid);
                                    }
                                }
                                if let Some(tier) = d
                                    .get("token_plan_tier")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    plan_title = Some(tier.to_string());
                                }
                                if let Some(rem) = d
                                    .pointer("/op_credit_summary/total_remaining_amount")
                                    .and_then(Value::as_f64)
                                {
                                    credit_balance = Some(rem);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 3. M Plan / Token Plan 5h & 7d 窗口
        let platform = acct.region.platform_base();
        for ep in [
            format!("{platform}/backend/account/token_plan/remains_percent"),
            format!("{platform}/v1/api/openplatform/coding_plan/remains"),
        ] {
            let mut req = http
                .get(&ep)
                .header("Authorization", format!("Bearer {}", token.expose()))
                .header("Accept", "application/json");
            if let Some(gid) = &group_id {
                req = req.header("X-Group-Id", gid);
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        let parsed = parse_remains_windows(&v);
                        if !parsed.is_empty() {
                            has_token_plan = true;
                            windows = parsed;
                            break;
                        }
                    }
                }
            }
        }

        // 4. 购买与签到积分批次明细
        if let Some(&agent_base) = acct.region.agent_bases().first() {
            let now_ms = now_epoch_ms();
            let q = mcode_query_string(acct.region, &user_id, now_ms, true);
            let path_q = format!(
                "/minimax-cloud/api/v1/credit/details?page_number=1&page_size=20&include_expired=true&{q}"
            );
            let mut req = http
                .get(format!("{agent_base}{path_q}"))
                .header("Authorization", format!("Bearer {}", token.expose()))
                .header("User-Agent", "MiniMaxCode")
                .header("Accept", "application/json");
            for (k, v) in mcode_sign_headers(&path_q, None, now_ms) {
                req = req.header(k, v);
            }
            if let Ok(resp) = req.send().await {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(details) = v.pointer("/data/details").and_then(Value::as_array) {
                        let mut paid = 0.0;
                        let mut checkin = 0.0;
                        let mut saw_any = false;
                        for item in details {
                            let rem = item
                                .get("remaining_amount")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0);
                            if rem <= 0.0 {
                                continue;
                            }
                            let exp = item
                                .get("expire_at_ms")
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            if exp > 0 && exp < now_ms {
                                continue;
                            }
                            saw_any = true;
                            match item.get("credit_type").and_then(Value::as_i64) {
                                Some(2) => checkin += rem,
                                _ => paid += rem,
                            }
                        }
                        if saw_any {
                            if credit_balance.is_none() {
                                credit_balance = Some(paid + checkin);
                            }
                            if checkin > 0.0 {
                                checkin_balance = Some(checkin);
                            }
                        }
                    }
                }
            }
        }

        // 5. 模型列表
        let mut models: Vec<String> = Vec::new();
        let models_url = format!(
            "{}/mavis/api/v1/models?region={}&buildEnv=prod",
            acct.region.llm_base(),
            acct.region.region_param()
        );
        if let Ok(resp) = http
            .get(&models_url)
            .header("Authorization", format!("Bearer {}", token.expose()))
            .send()
            .await
        {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(provs) = v.get("providers").and_then(Value::as_array) {
                    for p in provs {
                        if p.get("providerId").and_then(Value::as_str) == Some("minimax") {
                            if let Some(order) =
                                p.pointer("/config/model_order").and_then(Value::as_array)
                            {
                                for m in order {
                                    if let Some(s) =
                                        m.as_str().map(str::trim).filter(|s| !s.is_empty())
                                    {
                                        if !models.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                                            models.push(s.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let now = now_iso();
        let effective_plan = plan_title.or_else(|| {
            if has_token_plan {
                Some("M Plan".to_string())
            } else {
                Some("积分版".to_string())
            }
        });
        let usage = MinimaxUsage {
            plan_title: effective_plan.clone(),
            has_token_plan,
            windows,
            credit_balance,
            checkin_balance,
            checked_at: now.clone(),
        };
        let next_label = email
            .as_deref()
            .or(display_name.as_deref())
            .map(|who| format!("{who} · {}", acct.region.display_label()))
            .unwrap_or_else(|| acct.label.clone());

        let usage_str = serde_json::to_string(&usage).ok();
        let models_str = if models.is_empty() {
            None
        } else {
            serde_json::to_string(&models).ok()
        };
        let uid_opt = (!user_id.is_empty()).then_some(user_id);

        let _ = workspace_id;
        self.db.with(|conn| {
            conn.execute(
                "UPDATE minimax_accounts
                 SET display_name = ?1, email = COALESCE(?2, email), uid = COALESCE(?3, uid),
                     group_id = COALESCE(?4, group_id),
                     plan = COALESCE(?5, plan), status = 'active',
                     usage_json = ?6, models_json = COALESCE(?7, models_json),
                     last_checked_at = ?8, last_error = NULL, updated_at = ?8
                 WHERE id = ?9",
                rusqlite::params![
                    next_label,
                    email,
                    uid_opt,
                    group_id,
                    effective_plan,
                    usage_str,
                    models_str,
                    now,
                    id.as_str()
                ],
            )
        })?;

        self.get(id)
    }

    pub fn remove(&self, id: &MinimaxAccountId) -> Result<()> {
        for k in [MinimaxSecret::Access, MinimaxSecret::Refresh] {
            let _ = self.secrets.delete(&minimax_secret(id, k));
        }
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM minimax_accounts WHERE id = ?1",
                rusqlite::params![id.as_str()],
            )?;
            Ok(())
        })
    }

    pub fn set_enabled(&self, id: &MinimaxAccountId, enabled: bool) -> Result<MinimaxAccount> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE minimax_accounts SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![i64::from(enabled), now, id.as_str()],
            )?;
            Ok(())
        })?;
        self.get(id)
    }

    pub fn set_note(&self, id: &MinimaxAccountId, note: Option<&str>) -> Result<MinimaxAccount> {
        let now = now_iso();
        let clean = note.map(str::trim).filter(|s| !s.is_empty());
        self.db.with(|conn| {
            conn.execute(
                "UPDATE minimax_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![clean, now, id.as_str()],
            )?;
            Ok(())
        })?;
        self.get(id)
    }
}

fn now_epoch_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn short_sha256(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn parse_jwt_claims(token: &str) -> (Option<String>, Option<i64>) {
    let mut parts = token.trim().split('.');
    let _ = parts.next();
    let Some(body) = parts.next() else {
        return (None, None);
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(body))
    else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    let sub = v
        .get("sub")
        .or_else(|| v.get("account_id"))
        .and_then(|x| {
            x.as_str()
                .map(str::to_string)
                .or_else(|| x.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.trim().is_empty());
    let exp_ms = v.get("exp").and_then(Value::as_i64).map(|s| s * 1000);
    (sub, exp_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    #[tokio::test]
    async fn imports_tokens_and_distinguishes_cn_from_global() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = MinimaxService::new(db, secrets);

        let cn = svc
            .import_text(
                r#"{"access_token":"eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1LTg4IiwiZXhwIjoyOTk5OTk5OTk5fQ.sig","refresh_token":"r-cn"}"#,
                MinimaxRegion::Cn,
                Some("国内号"),
            )
            .await
            .unwrap();
        let gl = svc
            .import_text(
                r#"{"access_token":"eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1LTg4IiwiZXhwIjoyOTk5OTk5OTk5fQ.sig","refresh_token":"r-gl"}"#,
                MinimaxRegion::Global,
                Some("国际号"),
            )
            .await
            .unwrap();

        assert_ne!(cn.id, gl.id);
        assert_eq!(svc.list().unwrap().len(), 2);
        assert!(svc
            .access_token(&cn.id)
            .await
            .unwrap()
            .expose()
            .starts_with("eyJ"));
    }
}
