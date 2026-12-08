//! ZCode 账号用例：导入、启停、取凭证。
//!
//! 这里没有「刷新」：编码套餐的 API key 是永久的，体验套餐的 JWT 连 `exp` 都没有
//! （官方客户端不按时效拒绝，八天前签发的照样能用）。凭证失效只会以上游 401 的形式
//! 出现，那时候要做的是让用户在官方客户端重登一次再导入，而不是在这里续期。

use crate::import::{self, ImportedAccount};
use crate::model::{
    ZcodeAccount, ZcodeGiftBalance, ZcodePlan, ZcodeProvider, ZcodeStatus, ZcodeUsage,
    ZcodeUsageWindow,
};
use crate::protocol;
use crate::repo::{Upserted, ZcodeAccounts};
use nexus_core::{now_iso, AppError, ErrorCode, Result, Secret, ZcodeAccountId};
use nexus_store::{Db, SecretStore, ZcodeSecret};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const ZCODE_LOGIN_APP_VER: &str = "4.0.0";

struct PendingZcodeLogin {
    login_kind: String,
    flow_id: String,
    poll_bearer: String,
    device_id: String,
    note: Option<String>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pat4Ref {
    origin: String,
    org: String,
    project: String,
    #[serde(rename = "apiKeyId")]
    api_key_id: String,
    auth: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginStart {
    pub login_id: String,
    pub authorize_url: String,
    pub callback_listening: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LoginState {
    Waiting {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "elapsedSecs")]
        elapsed_secs: u64,
    },
    Succeeded {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    Failed {
        #[serde(rename = "sessionId")]
        session_id: String,
        message: String,
        hint: Option<String>,
    },
    Cancelled {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimReport {
    pub claimed: usize,
    pub already: usize,
    pub message: String,
}

pub struct ZcodeService {
    pub repo: ZcodeAccounts,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    pat4_cache: Mutex<HashMap<String, (String, Instant)>>,
    pending_login: Mutex<Option<(String, PendingZcodeLogin)>>,
    zcode_origin_override: Option<String>,
}

/// 一次导入的结果。逐条报，因为一份凭证文件里常常同时有个人版、团队版和体验套餐。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub accounts: Vec<ZcodeAccount>,
    pub created: usize,
    pub updated: usize,
    /// 跳过的条目（解不开、形状不对），给用户一个能看懂的交代。
    pub skipped: Vec<String>,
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

impl ZcodeService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        let svc = Self {
            repo: ZcodeAccounts::new(db, secrets),
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            pat4_cache: Mutex::new(HashMap::new()),
            pending_login: Mutex::new(None),
            zcode_origin_override: None,
        };
        let _ = svc.cleanup_duplicates();
        svc
    }

    #[cfg(test)]
    pub fn with_test_origin(db: Arc<Db>, secrets: Arc<dyn SecretStore>, origin: String) -> Self {
        let mut s = Self::new(db, secrets);
        s.zcode_origin_override = Some(origin);
        s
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

    fn zcode_origin(&self) -> &str {
        self.zcode_origin_override
            .as_deref()
            .unwrap_or(protocol::ZCODE_ORIGIN)
    }

    pub fn models(&self) -> Vec<String> {
        protocol::catalog()
    }

    pub fn cleanup_duplicates(&self) -> Result<usize> {
        let accounts = self.repo.list()?;
        let mut seen_keys = std::collections::HashSet::new();
        let mut to_remove = Vec::new();
        let mut has_coding_plan = false;

        for acct in &accounts {
            if acct.plan == ZcodePlan::CodingPlan {
                has_coding_plan = true;
                if let Ok(Some(secret)) = self.repo.secret(&acct.id, ZcodeSecret::ApiKey) {
                    let key = secret.expose().to_string();
                    if !seen_keys.insert(key) {
                        // 相同 API Key 的重复账号，修剪掉
                        to_remove.push(acct.id.clone());
                    }
                }
            }
        }

        // 若已有 coding-plan 账号，修剪掉冗余的同一邮箱或匿名 start-plan 账号
        if has_coding_plan {
            for acct in &accounts {
                if acct.plan == ZcodePlan::StartPlan {
                    let same_email_coding = accounts.iter().any(|other| {
                        other.id != acct.id
                            && other.plan == ZcodePlan::CodingPlan
                            && (other.email == acct.email || acct.email.is_none())
                    });
                    if same_email_coding {
                        to_remove.push(acct.id.clone());
                    }
                }
            }
        }

        let count = to_remove.len();
        for id in to_remove {
            let _ = self.repo.remove(&id);
        }
        Ok(count)
    }

    pub fn list(&self) -> Result<Vec<ZcodeAccount>> {
        self.repo.list()
    }

    pub fn get(&self, id: &ZcodeAccountId) -> Result<ZcodeAccount> {
        self.repo.get(id)
    }

    pub fn remove(&self, id: &ZcodeAccountId) -> Result<()> {
        self.repo.remove(id)
    }

    pub fn set_enabled(&self, id: &ZcodeAccountId, enabled: bool) -> Result<ZcodeAccount> {
        self.repo.set_enabled(id, enabled)
    }

    pub fn set_note(&self, id: &ZcodeAccountId, note: Option<&str>) -> Result<ZcodeAccount> {
        self.repo.set_note(id, note)
    }

    pub fn invalidate_pat4_by_label(&self, label: &str) {
        if let Ok(list) = self.repo.list() {
            if let Some(hit) = list
                .into_iter()
                .find(|a| a.label.eq_ignore_ascii_case(label.trim()))
            {
                self.pat4_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(hit.id.as_str());
            }
        }
    }

    /// 本机官方客户端的凭证文件在哪。界面上要显示这个路径，找不到时用户才知道去哪看。
    pub fn client_credentials_path(&self) -> PathBuf {
        import::credentials_path()
    }

    pub fn client_credentials_present(&self) -> bool {
        self.client_credentials_path().is_file()
    }

    /// 从本机官方 ZCode 客户端导入。
    pub fn import_from_client(&self, note: Option<&str>) -> Result<ImportReport> {
        let path = self.client_credentials_path();
        let found = import::read_local(&path)?;
        self.absorb(found, note.or(Some("来自本机 ZCode 客户端")))
    }

    /// 粘贴导入：一行 `{apiKeyId}.{apiKeySecret}`、一个 JWT，或一整份 credentials.json。
    pub fn import_text(
        &self,
        text: &str,
        provider: ZcodeProvider,
        note: Option<&str>,
    ) -> Result<ImportReport> {
        let found = import::parse_pasted(text, provider)?;
        self.absorb(found, note)
    }

    fn absorb(&self, found: Vec<ImportedAccount>, note: Option<&str>) -> Result<ImportReport> {
        let mut report = ImportReport {
            accounts: Vec::new(),
            created: 0,
            updated: 0,
            skipped: Vec::new(),
        };
        for item in found {
            match self.repo.upsert(&item, note) {
                Ok(Upserted { account, created }) => {
                    if created {
                        report.created += 1;
                    } else {
                        report.updated += 1;
                    }
                    report.accounts.push(account);
                }
                Err(err) => {
                    // 一条坏的不该挡住好的：多档套餐是常态，逐条记下来交给界面显示。
                    tracing::warn!(%err, "这条 ZCode 凭证存不进去");
                    report.skipped.push(err.message);
                }
            }
        }
        if report.accounts.is_empty() {
            let why = report.skipped.join("；");
            return Err(AppError::invalid(if why.is_empty() {
                "没有导入到任何 ZCode 账号。".to_string()
            } else {
                format!("没有导入到任何 ZCode 账号：{why}")
            }));
        }
        if let Ok(removed) = self.cleanup_duplicates() {
            if removed > 0 {
                if let Ok(live) = self.repo.list() {
                    let survivors: Vec<ZcodeAccount> = report
                        .accounts
                        .iter()
                        .filter(|acct| live.iter().any(|item| item.id == acct.id))
                        .cloned()
                        .collect();
                    if !survivors.is_empty() {
                        report.accounts = survivors;
                    }
                }
            }
        }
        Ok(report)
    }

    /// 取这个号发请求要用的凭证。编码套餐给 API key（若为 ZCode 4.0 短效项目引用则自动换取并缓存），体验套餐给 JWT。
    pub async fn credential(&self, id: &ZcodeAccountId) -> Result<Secret> {
        let account = self.repo.get(id)?;
        let kind = match account.plan {
            ZcodePlan::CodingPlan => ZcodeSecret::ApiKey,
            ZcodePlan::StartPlan => ZcodeSecret::Jwt,
        };
        match self.repo.secret(id, kind)? {
            Some(s) if !s.is_empty() => {
                if let Some(rest) = s.expose().strip_prefix("pat4:") {
                    return self.exchange_pat4(id, rest).await;
                }
                Ok(s)
            }
            _ => {
                let _ = self
                    .repo
                    .record_failure(id, "凭证缺失", Some(ZcodeStatus::NeedsLogin));
                Err(AppError::new(
                    ErrorCode::SecretMissing,
                    match account.plan {
                        ZcodePlan::CodingPlan => "这个 ZCode 账号没有 API key。",
                        ZcodePlan::StartPlan => "这个 ZCode 账号没有登录凭证。",
                    },
                )
                .with_hint("可打开浏览器重新授权，或在官方 ZCode 客户端里登录一次后再导入。"))
            }
        }
    }

    async fn exchange_pat4(&self, id: &ZcodeAccountId, raw_json: &str) -> Result<Secret> {
        {
            let mut cache = self.pat4_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, (_, exp)| Instant::now() < *exp);
            if let Some((tok, _)) = cache.get(id.as_str()) {
                return Ok(Secret::new(tok.clone()));
            }
        }

        let pat4: Pat4Ref = serde_json::from_str(raw_json)
            .map_err(|e| AppError::internal(format!("ZCode 项目令牌信息损坏：{e}")))?;
        let bare_auth = pat4
            .auth
            .trim()
            .strip_prefix("Bearer ")
            .or_else(|| pat4.auth.trim().strip_prefix("bearer "))
            .unwrap_or(pat4.auth.trim());
        let url = format!(
            "{}/api/biz/v1/organization/{}/projects/{}/api_keys/{}/access_tokens",
            pat4.origin.trim_end_matches('/'),
            pat4.org,
            pat4.project,
            pat4.api_key_id
        );
        let resp = self
            .http_client()
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {bare_auth}"),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::USER_AGENT,
                format!("ZCode/{ZCODE_LOGIN_APP_VER}"),
            )
            .json(&json!({
                "clientType": "zcode",
                "clientVersion": ZCODE_LOGIN_APP_VER,
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("换取 ZCode 访问令牌失败：{e}")))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status == 401 || status == 403 {
            let _ = self
                .repo
                .record_failure(id, "ZCode 登录已过期", Some(ZcodeStatus::NeedsLogin));
            return Err(AppError::unauthorized(
                "ZCode 登录已过期，请重新打开浏览器登录。",
            ));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| AppError::network(format!("解析 ZCode 访问令牌响应失败：{e}")))?;
        let data = v.get("data").unwrap_or(&v);
        if data.get("enable") == Some(&Value::Bool(false)) {
            return Err(AppError::invalid("这把 ZCode 项目密钥已在控制台被停用。"));
        }
        let access = data
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::network("ZCode 未返回有效的项目访问令牌。"))?;
        let expires_in_secs = data
            .get("expiresIn")
            .and_then(Value::as_u64)
            .unwrap_or(3600)
            .saturating_sub(120)
            .max(60);
        let valid_until = Instant::now() + Duration::from_secs(expires_in_secs);
        self.pat4_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.as_str().to_string(), (access.to_string(), valid_until));
        Ok(Secret::new(access))
    }

    /// 发起浏览器免粘贴登录（支持 `"bigmodel"` 智谱开放平台、`"zai_cn"` Z.ai 国内、`"zai"` Z.ai 国际）。
    pub async fn start_login(
        &self,
        login_provider: Option<&str>,
        note: Option<String>,
    ) -> Result<LoginStart> {
        self.cancel_login();
        let login_kind = match login_provider
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("zai") => "zai",
            Some("zai_cn" | "zai-cn") => "zai_cn",
            _ => "bigmodel",
        };
        let poll_hex = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let poll_bearer = format!("Bearer {poll_hex}");
        let device_id = uuid::Uuid::new_v4().to_string();
        let init_url = format!("{}/api/v1/oauth/cli/init", self.zcode_origin());
        let resp = self
            .http_client()
            .post(&init_url)
            .header(reqwest::header::AUTHORIZATION, &poll_bearer)
            .header("X-Device-Mid", &device_id)
            .header(
                reqwest::header::USER_AGENT,
                format!("ZCode/{ZCODE_LOGIN_APP_VER}"),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&json!({ "provider": login_kind }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("请求 ZCode 登录链接失败：{e}")))?;
        let raw = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&raw)
            .map_err(|e| AppError::network(format!("解析 ZCode 登录响应失败：{e}")))?;
        let data = v.get("data").unwrap_or(&v);
        let flow_id = data
            .get("flow_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::network("ZCode 登录响应缺少 flow_id。"))?
            .to_string();
        let auth_raw = data
            .get("authorize_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::network("ZCode 登录响应缺少 authorize_url。"))?;

        let mut back_url = reqwest::Url::parse(&format!("{}/app/oauth/login", self.zcode_origin()))
            .map_err(|e| AppError::internal(format!("回调地址异常：{e}")))?;
        {
            let mut bq = back_url.query_pairs_mut();
            bq.append_pair("redirect", "zcode://oauth/callback")
                .append_pair("app_version", ZCODE_LOGIN_APP_VER);
            if login_kind == "zai_cn" {
                bq.append_pair("provider", "zai_cn");
            }
        }

        let mut auth_url = reqwest::Url::parse(auth_raw)
            .map_err(|e| AppError::network(format!("ZCode 授权地址格式异常：{e}")))?;
        let redir_param = if login_kind == "bigmodel" {
            "redirect"
        } else {
            "redirect_uri"
        };
        let pairs: Vec<(String, String)> = auth_url
            .query_pairs()
            .filter(|(k, _)| k != redir_param)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        auth_url.set_query(None);
        {
            let mut qp = auth_url.query_pairs_mut();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
            qp.append_pair(redir_param, back_url.as_str());
        }

        let login_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        *self.pending_login.lock().unwrap_or_else(|e| e.into_inner()) = Some((
            login_id.clone(),
            PendingZcodeLogin {
                login_kind: login_kind.to_string(),
                flow_id,
                poll_bearer,
                device_id,
                note,
                cancelled,
            },
        ));
        Ok(LoginStart {
            login_id,
            authorize_url: auth_url.to_string(),
            callback_listening: true,
        })
    }

    pub fn cancel_login(&self) {
        if let Some((_, p)) = self
            .pending_login
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            p.cancelled.store(true, Ordering::SeqCst);
        }
    }

    pub async fn wait_login(
        &self,
        login_id: &str,
        emit: &(dyn Fn(LoginState) + Send + Sync),
    ) -> Result<Vec<ZcodeAccount>> {
        let (login_kind, flow_id, poll_bearer, device_id, note, cancelled) = {
            let guard = self.pending_login.lock().unwrap_or_else(|e| e.into_inner());
            let Some((_, p)) = guard.as_ref().filter(|(id, _)| id == login_id) else {
                return Err(AppError::new(ErrorCode::Cancelled, "授权已取消。"));
            };
            (
                p.login_kind.clone(),
                p.flow_id.clone(),
                p.poll_bearer.clone(),
                p.device_id.clone(),
                p.note.clone(),
                p.cancelled.clone(),
            )
        };

        let started = Instant::now();
        let deadline = Duration::from_secs(600);
        let http = self.http_client();
        let poll_url = format!("{}/api/v1/oauth/cli/poll/{flow_id}", self.zcode_origin());

        while started.elapsed() < deadline {
            if cancelled.load(Ordering::SeqCst) {
                emit(LoginState::Cancelled {
                    session_id: login_id.to_string(),
                });
                return Err(AppError::new(ErrorCode::Cancelled, "已取消登录。"));
            }
            emit(LoginState::Waiting {
                session_id: login_id.to_string(),
                elapsed_secs: started.elapsed().as_secs(),
            });
            tokio::time::sleep(Duration::from_secs(2)).await;
            if cancelled.load(Ordering::SeqCst) {
                emit(LoginState::Cancelled {
                    session_id: login_id.to_string(),
                });
                return Err(AppError::new(ErrorCode::Cancelled, "已取消登录。"));
            }

            let Ok(resp) = http
                .get(&poll_url)
                .header(reqwest::header::AUTHORIZATION, &poll_bearer)
                .header("X-Device-Mid", &device_id)
                .header(
                    reqwest::header::USER_AGENT,
                    format!("ZCode/{ZCODE_LOGIN_APP_VER}"),
                )
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(v) = resp.json::<Value>().await else {
                continue;
            };
            let got = v.get("data").unwrap_or(&v);
            match got.get("status").and_then(Value::as_str).unwrap_or("") {
                "ready" => match self
                    .finish_oauth_poll(&login_kind, got, note.as_deref())
                    .await
                {
                    Ok(accts) => {
                        emit(LoginState::Succeeded {
                            session_id: login_id.to_string(),
                        });
                        return Ok(accts);
                    }
                    Err(err) => {
                        emit(LoginState::Failed {
                            session_id: login_id.to_string(),
                            message: err.message.clone(),
                            hint: err.hint.clone(),
                        });
                        return Err(err);
                    }
                },
                "failed" => {
                    let msg = "网页授权未通过，请重试。".to_string();
                    emit(LoginState::Failed {
                        session_id: login_id.to_string(),
                        message: msg.clone(),
                        hint: None,
                    });
                    return Err(AppError::invalid(msg));
                }
                _ => {}
            }
        }

        let msg = "等待网页授权超时，请重新点击登录。".to_string();
        emit(LoginState::Failed {
            session_id: login_id.to_string(),
            message: msg.clone(),
            hint: None,
        });
        Err(AppError::invalid(msg))
    }

    async fn finish_oauth_poll(
        &self,
        login_kind: &str,
        got: &Value,
        note: Option<&str>,
    ) -> Result<Vec<ZcodeAccount>> {
        let http = self.http_client();
        let jwt = got
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let user = got.get("user").unwrap_or(got);
        let email = user
            .get("email")
            .or_else(|| user.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let uid = user
            .get("user_id")
            .or_else(|| user.get("id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            });

        let (provider, biz_origin, biz_auth_opt) = if login_kind == "zai" {
            let zai_tok = got
                .pointer("/zai/access_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let mut exchanged_auth = None;
            if let Some(zt) = zai_tok {
                if let Ok(r) = http
                    .post("https://api.z.ai/api/auth/z/login")
                    .json(&json!({ "token": zt }))
                    .send()
                    .await
                {
                    if let Ok(jv) = r.json::<Value>().await {
                        if let Some(at) = jv
                            .pointer("/data/access_token")
                            .or_else(|| jv.get("access_token"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            exchanged_auth = Some(format!("Bearer {at}"));
                        }
                    }
                }
            }
            (ZcodeProvider::Zai, "https://api.z.ai", exchanged_auth)
        } else {
            let bm_tok = got
                .pointer("/bigmodel/access_token")
                .or_else(|| got.pointer("/bigmodel/accessToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            (ZcodeProvider::Bigmodel, "https://bigmodel.cn", bm_tok)
        };

        let mut items = Vec::new();
        if let Some(ref biz_auth) = biz_auth_opt {
            if let Ok(resp) = http
                .get(format!("{biz_origin}/api/biz/customer/getCustomerInfo"))
                .header(reqwest::header::AUTHORIZATION, biz_auth)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
            {
                if let Ok(cv) = resp.json::<Value>().await {
                    let orgs = cv
                        .pointer("/data/organizations")
                        .or_else(|| cv.get("organizations"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for org in orgs {
                        let Some(org_id) = org
                            .get("organizationId")
                            .or_else(|| org.get("id"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let projects = org
                            .get("projects")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        for proj in projects {
                            let Some(proj_id) = proj
                                .get("projectId")
                                .or_else(|| proj.get("id"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            let is_team = proj
                                .get("projectType")
                                .and_then(|v| {
                                    v.as_str()
                                        .map(|s| s == "2")
                                        .or_else(|| v.as_i64().map(|n| n == 2))
                                })
                                .unwrap_or(false);
                            if let Some(key_str) = self
                                .resolve_or_mint_project_key(
                                    biz_origin, biz_auth, org_id, proj_id, is_team,
                                )
                                .await
                            {
                                let fam_prefix = match provider {
                                    ZcodeProvider::Zai => "zai",
                                    ZcodeProvider::Bigmodel => "bigmodel",
                                };
                                let family = format!(
                                    "{fam_prefix}-{}-coding-plan",
                                    if is_team { "team" } else { "individual" }
                                );
                                items.push(ImportedAccount {
                                    provider,
                                    plan: ZcodePlan::CodingPlan,
                                    family: Some(family),
                                    account_uuid: Some(format!("{org_id}-{proj_id}")),
                                    email: email.clone(),
                                    api_key: Some(key_str),
                                    jwt: jwt.clone(),
                                });
                                if !is_team {
                                    break;
                                }
                            }
                        }
                        if !items.is_empty() {
                            break;
                        }
                    }
                }
            }
        }

        if items.is_empty() {
            if let Some(j) = jwt {
                items.push(ImportedAccount {
                    provider,
                    plan: ZcodePlan::StartPlan,
                    family: None,
                    account_uuid: uid,
                    email,
                    api_key: None,
                    jwt: Some(j),
                });
            } else {
                return Err(AppError::invalid(
                    "已完成网页登录，但未在这个账号下找到可用的编码套餐项目。",
                ));
            }
        }

        let report = self.absorb(items, note)?;
        let mut out = Vec::new();
        for a in report.accounts {
            let fresh = self.refresh_quota(&a.id).await.unwrap_or(a);
            out.push(fresh);
        }
        Ok(out)
    }

    async fn resolve_or_mint_project_key(
        &self,
        biz_origin: &str,
        biz_auth: &str,
        org_id: &str,
        proj_id: &str,
        is_team: bool,
    ) -> Option<String> {
        let http = self.http_client();
        let list_url = format!(
            "{biz_origin}/api/biz/v1/organization/{org_id}/projects/{proj_id}/api_keys?pageSize=50&pageNum=1"
        );
        let mut key_id: Option<String> = None;
        if let Ok(r) = http
            .get(&list_url)
            .header(reqwest::header::AUTHORIZATION, biz_auth)
            .send()
            .await
        {
            if let Ok(jv) = r.json::<Value>().await {
                let rows = jv
                    .pointer("/data/list")
                    .or_else(|| jv.pointer("/data/records"))
                    .or_else(|| jv.get("data"))
                    .and_then(Value::as_array);
                if let Some(arr) = rows {
                    for row in arr {
                        if let Some(id) =
                            row.get("id").or_else(|| row.get("apiKeyId")).and_then(|v| {
                                v.as_str()
                                    .map(str::to_string)
                                    .or_else(|| v.as_i64().map(|n| n.to_string()))
                            })
                        {
                            let name = row.get("name").and_then(Value::as_str).unwrap_or("");
                            if name.contains("zcode") || key_id.is_none() {
                                key_id = Some(id);
                                if name.contains("zcode") {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if key_id.is_none() {
            let create_url = format!(
                "{biz_origin}/api/biz/v1/organization/{org_id}/projects/{proj_id}/api_keys"
            );
            let body = if is_team {
                json!({ "name": "zcode-team-api-key", "keyType": 2, "usageScene": 1 })
            } else {
                json!({ "name": "zcode-api-key", "usageScene": 1 })
            };
            if let Ok(r) = http
                .post(&create_url)
                .header(reqwest::header::AUTHORIZATION, biz_auth)
                .json(&body)
                .send()
                .await
            {
                if let Ok(jv) = r.json::<Value>().await {
                    key_id = jv
                        .pointer("/data/id")
                        .or_else(|| jv.pointer("/data/apiKeyId"))
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                        });
                }
            }
        }

        let kid = key_id?;
        let copy_url = format!(
            "{biz_origin}/api/biz/v1/organization/{org_id}/projects/{proj_id}/api_keys/copy/{kid}"
        );
        if let Ok(r) = http
            .get(&copy_url)
            .header(reqwest::header::AUTHORIZATION, biz_auth)
            .send()
            .await
        {
            if r.status().as_u16() == 403 {
                let pat4 = Pat4Ref {
                    origin: biz_origin.to_string(),
                    org: org_id.to_string(),
                    project: proj_id.to_string(),
                    api_key_id: kid,
                    auth: biz_auth.to_string(),
                };
                return serde_json::to_string(&pat4)
                    .ok()
                    .map(|s| format!("pat4:{s}"));
            }
            if r.status().is_success() {
                if let Ok(jv) = r.json::<Value>().await {
                    if let Some(sec) = jv
                        .pointer("/data/secretKey")
                        .or_else(|| jv.get("secretKey"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if sec.contains('.') {
                            return Some(sec.to_string());
                        }
                        return Some(format!("{kid}.{sec}"));
                    }
                }
            }
        }

        let pat4 = Pat4Ref {
            origin: biz_origin.to_string(),
            org: org_id.to_string(),
            project: proj_id.to_string(),
            api_key_id: kid,
            auth: biz_auth.to_string(),
        };
        serde_json::to_string(&pat4)
            .ok()
            .map(|s| format!("pat4:{s}"))
    }

    /// 刷新编码套餐滚动配额窗口（5 小时 / 7 天）与赠送套餐余量。
    pub async fn refresh_quota(&self, id: &ZcodeAccountId) -> Result<ZcodeAccount> {
        let acct = self.repo.get(id)?;
        let http = self.http_client();
        let mut level: Option<String> = None;
        let mut windows: Vec<ZcodeUsageWindow> = Vec::new();
        let mut gifts: Vec<ZcodeGiftBalance> = Vec::new();

        if acct.plan == ZcodePlan::CodingPlan && acct.has_api_key {
            let tok = self.credential(id).await?;
            let quota_root = self
                .zcode_origin_override
                .as_deref()
                .unwrap_or_else(|| protocol::biz_host(acct.provider));
            let is_team = acct.family.as_deref().is_some_and(|f| f.contains("team"));
            let url = if is_team {
                format!("{quota_root}/api/monitor/usage/quota/limit?type=2")
            } else {
                format!("{quota_root}/api/monitor/usage/quota/limit")
            };
            if let Ok(resp) = http
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, tok.expose())
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        let data = v.get("data").unwrap_or(&v);
                        level = data
                            .get("level")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if let Some(limits) = data.get("limits").and_then(Value::as_array) {
                            for lim in limits {
                                let pct = lim
                                    .get("percentage")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(0.0)
                                    .clamp(0.0, 100.0);
                                let unit = lim.get("unit").and_then(Value::as_i64).unwrap_or(3);
                                let num = lim.get("number").and_then(Value::as_i64).unwrap_or(5);
                                let (wid, wlabel) = match unit {
                                    3 => (format!("{num}h"), format!("{num} 小时限额")),
                                    6 => ("7d".to_string(), "每周限额".to_string()),
                                    4 => (format!("{num}d"), format!("{num} 天限额")),
                                    5 => ("30d".to_string(), "30 天限额".to_string()),
                                    _ => ("quota".to_string(), "周期限额".to_string()),
                                };
                                let reset_at_ms = lim.get("nextResetTime").and_then(Value::as_i64);
                                windows.push(ZcodeUsageWindow {
                                    id: wid,
                                    label: wlabel,
                                    used_percent: pct,
                                    reset_at_ms,
                                });
                            }
                        }
                    }
                }
            }
        }

        if let Ok(Some(jwt)) = self.repo.secret(id, ZcodeSecret::Jwt) {
            if !jwt.is_empty() {
                let bal_url = format!(
                    "{}/api/v1/zcode-plan/billing/balance?app_version={ZCODE_LOGIN_APP_VER}",
                    self.zcode_origin()
                );
                if let Ok(resp) = http
                    .get(&bal_url)
                    .header(
                        reqwest::header::AUTHORIZATION,
                        format!("Bearer {}", jwt.expose()),
                    )
                    .header(
                        reqwest::header::USER_AGENT,
                        format!("ZCode/{ZCODE_LOGIN_APP_VER}"),
                    )
                    .header(reqwest::header::ACCEPT, "application/json")
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        if let Ok(v) = resp.json::<Value>().await {
                            if let Some(bals) = v
                                .pointer("/data/balances")
                                .or_else(|| v.get("balances"))
                                .and_then(Value::as_array)
                            {
                                for b in bals {
                                    let name = b
                                        .get("show_name")
                                        .or_else(|| b.get("plan_id"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("赠送额度")
                                        .to_string();
                                    let total =
                                        b.get("total_units").and_then(Value::as_f64).unwrap_or(0.0);
                                    let rem = b
                                        .get("remaining_units")
                                        .and_then(Value::as_f64)
                                        .unwrap_or(0.0);
                                    let exp = b.get("expires_at").and_then(Value::as_i64);
                                    gifts.push(ZcodeGiftBalance {
                                        name,
                                        remaining: rem,
                                        total,
                                        expires_at: exp,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        let snap = ZcodeUsage {
            level,
            windows,
            gifts,
            checked_at: now_iso(),
        };
        self.repo.save_usage(id, &snap)?;
        self.repo.get(id)
    }

    /// 一键检查并领取当前账号可领的 ZCode 免费赠送套餐（每日/活动额度）。
    pub async fn claim_gifts(&self, id: &ZcodeAccountId) -> Result<ClaimReport> {
        let Some(jwt) = self
            .repo
            .secret(id, ZcodeSecret::Jwt)?
            .filter(|s| !s.is_empty())
        else {
            return Err(AppError::invalid(
                "当前账号是通过纯 API Key 添加的，没有 ZCode 会话，无法领取活动赠送额度。",
            )
            .with_hint("用「授权登录」或从本机 ZCode 客户端导入后即可领取活动赠送额度。"));
        };
        let http = self.http_client();
        let origin = self.zcode_origin();
        let device_id = uuid::Uuid::new_v4().to_string();
        let platform_tag = protocol::identity()
            .platform_tag()
            .unwrap_or_else(|| "darwin-arm64".into());

        // 1. 检查客户端配置是否开启了强制验证码门禁
        let cfg_url = format!(
            "{origin}/api/v1/client/configs?app_version={ZCODE_LOGIN_APP_VER}&platform={platform_tag}"
        );
        if let Ok(r) = http.get(&cfg_url).send().await {
            if let Ok(v) = r.json::<Value>().await {
                if let Some(cap) = v.pointer("/data/configs/captcha") {
                    if cap.is_object() && cap.get("enabled") != Some(&Value::Bool(false)) {
                        return Err(AppError::invalid(
                            "当前活动要求在官方 ZCode 客户端内完成人机验证后领取。",
                        ));
                    }
                }
            }
        }

        // 2. 查询可领取的赠送套餐列表
        let touch_url = format!("{origin}/api/v1/marketing/touch?seq=0");
        let resp = http
            .get(&touch_url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", jwt.expose()),
            )
            .header("X-Device-Mid", &device_id)
            .header(
                reqwest::header::USER_AGENT,
                format!("ZCode/{ZCODE_LOGIN_APP_VER}"),
            )
            .header("X-ZCode-App-Version", ZCODE_LOGIN_APP_VER)
            .header("X-Platform", &platform_tag)
            .header("X-Client-Language", "zh-CN")
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询可领赠送额度失败：{e}")))?;
        let tv: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析赠送活动列表失败：{e}")))?;
        let mut plan_ids = Vec::new();
        collect_claim_plan_ids(&tv, &mut plan_ids);
        if plan_ids.is_empty() {
            let _ = self.refresh_quota(id).await;
            return Ok(ClaimReport {
                claimed: 0,
                already: 0,
                message: "当前没有新的免费赠送套餐可领。".into(),
            });
        }

        let mut claimed = 0usize;
        let mut already = 0usize;
        let claim_url = format!("{origin}/api/v1/zcode-plan/billing/claim");
        for pid in plan_ids {
            let Ok(cr) = http
                .post(&claim_url)
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", jwt.expose()),
                )
                .header("X-Device-Mid", &device_id)
                .header(
                    reqwest::header::USER_AGENT,
                    format!("ZCode/{ZCODE_LOGIN_APP_VER}"),
                )
                .header("X-ZCode-App-Version", ZCODE_LOGIN_APP_VER)
                .header("X-Platform", &platform_tag)
                .header("X-Client-Language", "zh-CN")
                .json(&json!({ "plan_id": pid }))
                .send()
                .await
            else {
                continue;
            };
            let Ok(cv) = cr.json::<Value>().await else {
                continue;
            };
            let code = cv.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code == 0 {
                claimed += 1;
            } else if code == 1003 {
                already += 1;
            }
        }
        let _ = self.refresh_quota(id).await;
        let message = if claimed > 0 {
            format!("成功领取 {claimed} 份免费赠送额度。")
        } else if already > 0 {
            "今日赠送额度已领取过。".into()
        } else {
            "暂未领取到新的赠送额度。".into()
        };
        Ok(ClaimReport {
            claimed,
            already,
            message,
        })
    }

    /// 网关把这个号拿去发请求要知道的三件事：地址、套餐、服务商。
    pub fn dispatch_of(&self, id: &ZcodeAccountId) -> Result<(ZcodeProvider, ZcodePlan)> {
        let a = self.repo.get(id)?;
        Ok((a.provider, a.plan))
    }
}

fn collect_claim_plan_ids(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("claim_zcode_plan") {
                if let Some(pid) = map
                    .get("args")
                    .and_then(|a| a.get("plan_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !out.iter().any(|x| x == pid) {
                        out.push(pid.to_string());
                    }
                }
            }
            for child in map.values() {
                collect_claim_plan_ids(child, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_claim_plan_ids(item, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    fn service() -> ZcodeService {
        ZcodeService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(MemorySecrets::new()),
        )
    }

    #[tokio::test]
    async fn a_pasted_api_key_becomes_a_usable_coding_plan_account() {
        let s = service();
        let report = s
            .import_text("abc12345.def67890", ZcodeProvider::Zai, None)
            .unwrap();
        assert_eq!(report.created, 1);
        let account = &report.accounts[0];
        assert_eq!(account.plan, ZcodePlan::CodingPlan);
        assert!(account.has_credential());
        assert_eq!(
            s.credential(&account.id).await.unwrap().expose(),
            "abc12345.def67890"
        );
        assert_eq!(s.dispatch_of(&account.id).unwrap().1, ZcodePlan::CodingPlan);
    }

    #[tokio::test]
    async fn a_start_plan_account_hands_back_the_jwt_not_a_key() {
        let s = service();
        let report = s
            .import_text("head.body.sig", ZcodeProvider::Zai, None)
            .unwrap();
        let account = &report.accounts[0];
        assert_eq!(account.plan, ZcodePlan::StartPlan);
        assert!(account.has_jwt && !account.has_api_key);
        assert_eq!(
            s.credential(&account.id).await.unwrap().expose(),
            "head.body.sig"
        );
    }

    #[tokio::test]
    async fn an_account_without_its_credential_says_why() {
        let s = service();
        let report = s
            .import_text("abc12345.def67890", ZcodeProvider::Zai, None)
            .unwrap();
        let id = report.accounts[0].id.clone();
        s.repo
            .store_credentials(&id, None, None)
            .expect("no-op update");
        // 直接把秘密删掉，模拟秘密库和表不同步。
        s.repo.remove(&id).unwrap();
        assert!(s.credential(&id).await.is_err());
    }

    #[test]
    fn garbage_input_is_refused_with_a_hint() {
        let s = service();
        let err = s
            .import_text("这不是凭证", ZcodeProvider::Zai, None)
            .unwrap_err();
        assert!(err.hint.is_some());
    }

    #[test]
    fn the_catalog_is_not_empty_and_is_all_glm() {
        let s = service();
        let m = s.models();
        assert!(!m.is_empty());
        assert!(m.iter().all(|id| id.starts_with("glm-")));
    }

    #[test]
    fn list_is_read_only_while_new_and_import_prune_duplicates() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::new());
        let s = ZcodeService::new(Arc::clone(&db), Arc::clone(&secrets));

        // Seed both a CodingPlan and a redundant StartPlan directly in repo to verify
        // list() does NOT mutate SQLite on read, whereas ZcodeService::new() and import_text() do.
        s.repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("zai-individual-coding-plan".into()),
                    account_uuid: Some("u-1".into()),
                    email: Some("dev@example.com".into()),
                    api_key: Some("key12345.sec67890".into()),
                    jwt: None,
                },
                None,
            )
            .unwrap();
        s.repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::StartPlan,
                    family: None,
                    account_uuid: Some("u-start".into()),
                    email: Some("dev@example.com".into()),
                    api_key: None,
                    jwt: Some("hdr.payload.sig".into()),
                },
                None,
            )
            .unwrap();

        // list() must not delete rows behind the caller's back
        assert_eq!(s.list().unwrap().len(), 2);

        // Constructing a new ZcodeService runs startup cleanup_duplicates() once
        let reopened = ZcodeService::new(Arc::clone(&db), Arc::clone(&secrets));
        let remaining = reopened.list().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].plan, ZcodePlan::CodingPlan);

        // Importing via import_text also prunes redundant StartPlan entries
        reopened
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::StartPlan,
                    family: None,
                    account_uuid: Some("u-anon".into()),
                    email: None,
                    api_key: None,
                    jwt: Some("anon.jwt.sig".into()),
                },
                None,
            )
            .unwrap();
        assert_eq!(reopened.list().unwrap().len(), 2);

        reopened
            .import_text("other123.secret456", ZcodeProvider::Zai, None)
            .unwrap();
        let after_import = reopened.list().unwrap();
        assert!(after_import
            .iter()
            .all(|acct| acct.plan == ZcodePlan::CodingPlan));
        assert_eq!(after_import.len(), 2);
    }

    #[tokio::test]
    async fn pat4_exchange_quota_and_gift_claiming_work_offline() {
        let app = axum::Router::new()
            .route(
                "/api/biz/v1/organization/org1/projects/proj1/api_keys/key12345678/access_tokens",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "code": 0,
                        "data": {
                            "accessToken": "short_lived_tok_xyz",
                            "expiresIn": 3600,
                            "enable": true
                        }
                    }))
                }),
            )
            .route(
                "/api/monitor/usage/quota/limit",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "data": {
                            "level": "pro",
                            "limits": [
                                { "unit": 3, "number": 5, "percentage": 32.5, "nextResetTime": 1790000000000i64 },
                                { "unit": 6, "number": 1, "percentage": 18.0, "nextResetTime": 1790500000000i64 }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/api/v1/zcode-plan/billing/balance",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "data": {
                            "balances": [
                                { "show_name": "周末赠送包", "total_units": 100.0, "remaining_units": 75.0 }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/api/v1/client/configs",
                axum::routing::get(|| async {
                    axum::Json(json!({ "data": { "configs": { "captcha": { "enabled": false } } } }))
                }),
            )
            .route(
                "/api/v1/marketing/touch",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "data": {
                            "deliveries": [
                                { "action": { "type": "claim_zcode_plan", "args": { "plan_id": "gift_wk_1" } } }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/api/v1/zcode-plan/billing/claim",
                axum::routing::post(|| async {
                    axum::Json(json!({ "code": 0, "msg": "ok" }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let origin = format!("http://{addr}");
        let s = ZcodeService::with_test_origin(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(MemorySecrets::new()),
            origin.clone(),
        );
        let pat4 = serde_json::to_string(&Pat4Ref {
            origin,
            org: "org1".into(),
            project: "proj1".into(),
            api_key_id: "key12345678".into(),
            auth: "bm_auth_token".into(),
        })
        .unwrap();
        let up = s
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Bigmodel,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("bigmodel-individual-coding-plan".into()),
                    account_uuid: Some("u-pat4".into()),
                    email: Some("zhipu@example.com".into()),
                    api_key: Some(format!("pat4:{pat4}")),
                    jwt: Some("jwt.tok.sig".into()),
                },
                None,
            )
            .unwrap();

        let cred = s.credential(&up.account.id).await.unwrap();
        assert_eq!(cred.expose(), "short_lived_tok_xyz");

        let claimed = s.claim_gifts(&up.account.id).await.unwrap();
        assert_eq!(claimed.claimed, 1);

        let refreshed = s.get(&up.account.id).unwrap();
        let usage = refreshed.usage.unwrap();
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].used_percent, 32.5);
        assert_eq!(usage.gifts.len(), 1);
        assert_eq!(usage.gifts[0].remaining, 75.0);
    }
}
