//! 美团妙手 CatPaw 账号服务：网页 `poll-token` 登录、桌面端文件导入、积分余额与模型列表同步。

use crate::protocol::{
    catpaw_gateway_headers, default_catpaw_auth_path, parse_balance_response,
    parse_model_types_response, scan_local_catpaw, CatpawLocalFound, CatpawModelEntry, CatpawUsage,
    AGENT_BASE_URL, PASSPORT_BASE_URL, STATIC_MODELS,
};
use nexus_core::{now_iso, AppError, CatpawAccountId, ErrorCode, Result, Secret};
use nexus_store::{catpaw_secret, CatpawSecret, Db, SecretStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatpawStatus {
    Active,
    NeedsLogin,
    Dead,
}

impl CatpawStatus {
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
pub struct CatpawAccount {
    pub id: CatpawAccountId,
    pub account_ref: String,
    pub label: String,
    pub uid: Option<String>,
    pub display_name: Option<String>,
    pub plan: Option<String>,
    pub status: CatpawStatus,
    pub enabled: bool,
    pub note: Option<String>,
    pub has_token: bool,
    pub usage: Option<CatpawUsage>,
    pub model_entries: Vec<CatpawModelEntry>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl CatpawAccount {
    pub fn usable(&self) -> bool {
        self.enabled && self.status == CatpawStatus::Active && self.has_token
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatpawProbe {
    pub present: bool,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatpawImportReport {
    pub accounts: Vec<CatpawAccount>,
    pub created: usize,
    pub updated: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatpawLoginSession {
    pub session_id: String,
    pub authorize_url: String,
    pub interval_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CatpawLoginPollStatus {
    Pending {
        #[serde(rename = "intervalMs")]
        interval_ms: u64,
    },
    Authorized {
        account: Box<CatpawAccount>,
    },
    Failed {
        message: String,
    },
}

struct PendingPollLogin {
    sid: String,
    created_at: Instant,
}

pub struct CatpawService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    pending_logins: Mutex<HashMap<String, PendingPollLogin>>,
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

impl CatpawService {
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

    pub fn probe_local(&self) -> CatpawProbe {
        let Some(p) = default_catpaw_auth_path() else {
            return CatpawProbe {
                present: false,
                path: "~/.meituan-catpaw/auth.json".into(),
            };
        };
        CatpawProbe {
            present: p.is_file(),
            path: p.display().to_string(),
        }
    }

    pub fn list(&self) -> Result<Vec<CatpawAccount>> {
        let rows = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, uid, display_name, plan, status, enabled, note,
                        usage_json, models_json, last_checked_at, last_error, created_at, updated_at
                 FROM catpaw_accounts ORDER BY created_at ASC",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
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
            uid,
            display_name,
            plan,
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
            let id = CatpawAccountId::from_raw(raw_id);
            let has_token = self
                .secrets
                .get(&catpaw_secret(&id, CatpawSecret::AccessToken))
                .ok()
                .flatten()
                .is_some();
            let label = display_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|n| format!("妙手 · {n}"))
                .unwrap_or_else(|| {
                    format!(
                        "妙手 · {}",
                        &account_ref[account_ref.len().saturating_sub(6)..]
                    )
                });
            let usage = usage_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<CatpawUsage>(s).ok());
            let model_entries = models_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<CatpawModelEntry>>(s).ok())
                .unwrap_or_default();

            list.push(CatpawAccount {
                id,
                account_ref,
                label,
                uid,
                display_name,
                plan,
                status: CatpawStatus::parse(&status_s),
                enabled,
                note,
                has_token,
                usage,
                model_entries,
                last_checked_at,
                last_error,
                created_at,
                updated_at,
            });
        }
        Ok(list)
    }

    pub fn get(&self, id: &CatpawAccountId) -> Result<CatpawAccount> {
        self.list()?
            .into_iter()
            .find(|a| &a.id == id)
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, "找不到这个美团妙手账号"))
    }

    pub fn find_by_label_or_id(&self, key: &str) -> Option<CatpawAccount> {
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
                for m in a.model_entries {
                    if !out.iter().any(|x| x.eq_ignore_ascii_case(&m.slug)) {
                        out.push(m.slug);
                    }
                }
            }
        }
        for &(slug, _) in STATIC_MODELS {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(slug)) {
                out.push(slug.to_string());
            }
        }
        out
    }

    pub fn access_token(&self, id: &CatpawAccountId) -> Result<Secret> {
        self.secrets
            .get(&catpaw_secret(id, CatpawSecret::AccessToken))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "这个妙手账号的凭证不在本机了，请重新登录或导入。",
                )
            })
    }

    pub fn mark_auth_failed(&self, label_or_id: &str, reason: &str) {
        if let Some(acct) = self.find_by_label_or_id(label_or_id) {
            let now = now_iso();
            let _ = self.db.with(|conn| {
                conn.execute(
                    "UPDATE catpaw_accounts SET status = 'needs_login', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                    rusqlite::params![reason, now, acct.id.as_str()],
                )
            });
        }
    }

    pub async fn start_login(&self) -> Result<CatpawLoginSession> {
        let resp = self
            .http_client()
            .get(format!(
                "{PASSPORT_BASE_URL}/api/gateway/passport/login-config"
            ))
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("获取妙手网页登录地址失败：{e}")))?;

        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::upstream(format!("解析妙手登录配置失败：{e}")))?;
        let entry_url = body
            .pointer("/data/loginEntryUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::upstream("妙手未返回有效的登录页面地址"))?;

        let state = uuid::Uuid::new_v4().simple().to_string();
        let sid = uuid::Uuid::new_v4().simple().to_string();
        let sep = if entry_url.contains('?') { '&' } else { '?' };
        let authorize_url = format!(
            "{entry_url}{sep}state={state}&sid={sid}&redirect=http%3A%2F%2F127.0.0.1%3A9%2Fcatpaw-callback"
        );

        let session_id = uuid::Uuid::new_v4().to_string();
        {
            let mut map = self
                .pending_logins
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|_, f| f.created_at.elapsed() < Duration::from_secs(300));
            map.insert(
                session_id.clone(),
                PendingPollLogin {
                    sid,
                    created_at: Instant::now(),
                },
            );
        }

        Ok(CatpawLoginSession {
            session_id,
            authorize_url,
            interval_ms: 1500,
        })
    }

    pub async fn poll_login(
        &self,
        session_id: &str,
        note: Option<&str>,
    ) -> Result<CatpawLoginPollStatus> {
        let sid = {
            let mut map = self
                .pending_logins
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(f) = map.get(session_id) else {
                return Ok(CatpawLoginPollStatus::Failed {
                    message: "本次登录会话已结束，请重新打开网页登录".into(),
                });
            };
            if f.created_at.elapsed() > Duration::from_secs(180) {
                map.remove(session_id);
                return Ok(CatpawLoginPollStatus::Failed {
                    message: "网页登录超时，请重试".into(),
                });
            }
            f.sid.clone()
        };

        let resp = self
            .http_client()
            .get(format!(
                "{PASSPORT_BASE_URL}/api/gateway/passport/poll-token?sid={sid}"
            ))
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("查询妙手登录状态失败：{e}")))?;

        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let Some(token) = body
            .get("data")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(CatpawLoginPollStatus::Pending { interval_ms: 1500 });
        };

        self.pending_logins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);

        let (uid, name) = self.fetch_current_user(token).await;
        let (acct, _) = self.upsert_found(
            CatpawLocalFound {
                access_token: token.to_string(),
                uid,
                display_name: name,
            },
            note,
        )?;
        let refreshed = self.refresh_quota(&acct.id).await.unwrap_or(acct);
        Ok(CatpawLoginPollStatus::Authorized {
            account: Box::new(refreshed),
        })
    }

    async fn fetch_current_user(&self, token: &str) -> (Option<String>, Option<String>) {
        let Ok(resp) = self
            .http_client()
            .get(format!(
                "{PASSPORT_BASE_URL}/api/gateway/passport/current-user"
            ))
            .header("Accept", "application/json")
            .header("X-Auth-Token", token.trim())
            .send()
            .await
        else {
            return (None, None);
        };
        let Ok(v) = resp.json::<Value>().await else {
            return (None, None);
        };
        let data = v.get("data").unwrap_or(&Value::Null);
        let uid = data
            .get("userId")
            .or_else(|| data.get("uid"))
            .and_then(|x| {
                x.as_str()
                    .map(str::to_string)
                    .or_else(|| x.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.trim().is_empty());
        let name = data
            .get("userName")
            .or_else(|| data.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (uid, name)
    }

    pub fn upsert_found(
        &self,
        found: CatpawLocalFound,
        note: Option<&str>,
    ) -> Result<(CatpawAccount, bool)> {
        let seed = found.uid.as_deref().unwrap_or(&found.access_token);
        let hash = sha256_hex(seed);
        let account_ref = format!("catpaw:{}", &hash[..16]);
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
                let next_name = found.display_name.or(ex.display_name);
                self.db.with(|conn| {
                    conn.execute(
                        "UPDATE catpaw_accounts
                         SET uid = ?1, display_name = ?2, status = 'active',
                             note = ?3, last_error = NULL, updated_at = ?4
                         WHERE id = ?5",
                        rusqlite::params![next_uid, next_name, next_note, now, ex.id.as_str()],
                    )
                })?;
                (ex.id, false)
            }
            None => {
                let id = CatpawAccountId::new();
                let clean_note = note
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                self.db.with(|conn| {
                    conn.execute(
                        "INSERT INTO catpaw_accounts
                         (id, account_ref, uid, display_name, status, enabled, note, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, 'active', 1, ?5, ?6, ?6)",
                        rusqlite::params![
                            id.as_str(),
                            account_ref,
                            found.uid,
                            found.display_name,
                            clean_note,
                            now
                        ],
                    )
                })?;
                (id, true)
            }
        };

        self.secrets.set(
            &catpaw_secret(&id, CatpawSecret::AccessToken),
            &Secret::new(found.access_token),
        )?;

        Ok((self.get(&id)?, created))
    }

    pub async fn import_local(&self, note: Option<&str>) -> Result<CatpawImportReport> {
        let found = scan_local_catpaw(None)?;
        let (acct, is_new) = self.upsert_found(found, note)?;
        let refreshed = self.refresh_quota(&acct.id).await.unwrap_or(acct);
        Ok(CatpawImportReport {
            accounts: vec![refreshed],
            created: usize::from(is_new),
            updated: usize::from(!is_new),
        })
    }

    pub async fn import_text(&self, text: &str, note: Option<&str>) -> Result<CatpawImportReport> {
        let trimmed = text.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            return Err(AppError::invalid("粘贴内容不能为空"));
        }

        let found = if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 格式无法解析：{e}")))?;
            let token = v
                .pointer("/auth/accessToken")
                .or_else(|| v.pointer("/credentials/accessToken"))
                .or_else(|| v.get("accessToken"))
                .or_else(|| v.get("access_token"))
                .or_else(|| v.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::invalid("JSON 里没有找到妙手 accessToken"))?
                .to_string();
            let uid = v
                .pointer("/account/uid")
                .or_else(|| v.get("uid"))
                .and_then(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .or_else(|| x.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty());
            let name = v
                .pointer("/account/name")
                .or_else(|| v.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            CatpawLocalFound {
                access_token: token,
                uid,
                display_name: name,
            }
        } else {
            let line = trimmed.lines().next().unwrap_or("").trim();
            let cleaned = line
                .strip_prefix("X-Passport-Token=")
                .unwrap_or(line)
                .trim_end_matches(';')
                .trim();
            if cleaned.len() < 12 || cleaned.chars().any(char::is_whitespace) {
                return Err(AppError::invalid(
                    "没认出这段妙手凭证，请粘贴 auth.json 或有效的通行令牌。",
                ));
            }
            CatpawLocalFound {
                access_token: cleaned.to_string(),
                uid: None,
                display_name: None,
            }
        };

        let (acct, is_new) = self.upsert_found(found, note)?;
        Ok(CatpawImportReport {
            accounts: vec![acct],
            created: usize::from(is_new),
            updated: usize::from(!is_new),
        })
    }

    pub fn export_json(&self, id_str: &str) -> Result<String> {
        let id = CatpawAccountId::from_raw(id_str.to_string());
        let acct = self.get(&id)?;
        let tok = self.access_token(&id)?;
        Ok(json!({
            "platform": "catpaw",
            "type": "cookie",
            "name": acct.display_name.clone().unwrap_or(acct.label),
            "uid": acct.uid,
            "note": acct.note,
            "credentials": {
                "accessToken": tok.expose(),
            }
        })
        .to_string())
    }

    pub async fn refresh_quota(&self, id: &CatpawAccountId) -> Result<CatpawAccount> {
        let acct = self.get(id)?;
        let tok = self.access_token(id)?;
        let http = self.http_client();

        // 1. 补全当前用户信息（若尚未拿到 uid / 昵称）
        let (fetched_uid, fetched_name) = if acct.uid.is_none() || acct.display_name.is_none() {
            self.fetch_current_user(tok.expose()).await
        } else {
            (None, None)
        };

        // 2. 积分余额查询（注意：走 catx.nocode.cn，必须用 X-Auth-Token 而非 Cookie）
        let bal_resp = http
            .get(format!("{PASSPORT_BASE_URL}/api/gateway/credit/balance"))
            .header("Accept", "application/json")
            .header("X-Auth-Token", tok.expose())
            .header("gray-set", "new-agent-sdk")
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("查询妙手积分余额失败：{e}")))?;

        let status = bal_resp.status().as_u16();
        let bal_json: Value = bal_resp
            .json()
            .await
            .map_err(|e| AppError::upstream(format!("解析妙手余额响应失败：{e}")))?;
        let biz_code = bal_json.get("code").and_then(Value::as_i64).unwrap_or(0);
        if status == 401 || biz_code == 4010 || biz_code == 4011 {
            self.mark_auth_failed(acct.id.as_str(), "登录态已过期，请重新登录或导入桌面端文件");
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "美团妙手登录态已过期，请重新打开网页登录或从桌面端导入。",
            ));
        }
        let usage = parse_balance_response(&bal_json);
        let plan_name = usage.as_ref().and_then(|u| u.plan_name.clone());

        // 3. 模型列表查询（走 ai.catpaw.meituan.com，用 Cookie: X-Passport-Token）
        let mut model_entries = acct.model_entries;
        let mut mreq = http
            .post(format!("{AGENT_BASE_URL}/api/agent/maas/model-types"))
            .json(&json!({
                "tenant": "CatDesk",
                "scene": "CATX_APP",
                "env": "EXTERNAL"
            }));
        for (k, v) in catpaw_gateway_headers(tok.expose(), None, None, false) {
            mreq = mreq.header(k, v);
        }
        if let Ok(mresp) = mreq.send().await {
            if mresp.status().is_success() {
                if let Ok(mv) = mresp.json::<Value>().await {
                    let parsed = parse_model_types_response(&mv);
                    if !parsed.is_empty() {
                        model_entries = parsed;
                    }
                }
            }
        }

        let now = now_iso();
        let usage_str = usage.as_ref().and_then(|u| serde_json::to_string(u).ok());
        let models_str = if model_entries.is_empty() {
            None
        } else {
            serde_json::to_string(&model_entries).ok()
        };

        self.db.with(|conn| {
            conn.execute(
                "UPDATE catpaw_accounts
                 SET uid = COALESCE(?1, uid),
                     display_name = COALESCE(?2, display_name),
                     plan = COALESCE(?3, plan),
                     status = 'active',
                     usage_json = COALESCE(?4, usage_json),
                     models_json = COALESCE(?5, models_json),
                     last_checked_at = ?6,
                     last_error = NULL,
                     updated_at = ?6
                 WHERE id = ?7",
                rusqlite::params![
                    fetched_uid,
                    fetched_name,
                    plan_name,
                    usage_str,
                    models_str,
                    now,
                    id.as_str()
                ],
            )
        })?;

        self.get(id)
    }

    pub fn remove(&self, id: &CatpawAccountId) -> Result<()> {
        let _ = self
            .secrets
            .delete(&catpaw_secret(id, CatpawSecret::AccessToken));
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM catpaw_accounts WHERE id = ?1",
                rusqlite::params![id.as_str()],
            )
        })?;
        Ok(())
    }

    pub fn set_enabled(&self, id: &CatpawAccountId, enabled: bool) -> Result<CatpawAccount> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE catpaw_accounts SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![i64::from(enabled), now, id.as_str()],
            )
        })?;
        self.get(id)
    }

    pub fn set_note(&self, id: &CatpawAccountId, note: Option<&str>) -> Result<CatpawAccount> {
        let now = now_iso();
        let clean = note.map(str::trim).filter(|s| !s.is_empty());
        self.db.with(|conn| {
            conn.execute(
                "UPDATE catpaw_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![clean, now, id.as_str()],
            )
        })?;
        self.get(id)
    }
}

fn sha256_hex(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(64);
    for b in d {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    #[tokio::test]
    async fn imports_catpaw_json_and_roundtrips() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = CatpawService::new(db, secrets);

        let rep = svc
            .import_text(
                r#"{"auth":{"accessToken":"cp-secret-88"},"account":{"uid":"101","name":"李四"}}"#,
                Some("日常开发"),
            )
            .await
            .unwrap();
        assert_eq!(rep.created, 1);
        let acct = &rep.accounts[0];
        assert!(acct.usable());
        assert_eq!(acct.label, "妙手 · 李四");
        assert_eq!(svc.access_token(&acct.id).unwrap().expose(), "cp-secret-88");
    }
}
