//! GitHub Copilot 账号存储、设备码授权、本机配置导入、短票自动换取与额度刷新。

use crate::protocol::{
    all_static_model_ids, copilot_token_url, copilot_user_url, default_api_endpoint,
    device_code_url, normalize_github_host, oauth_token_url, parse_models_response,
    parse_usage_response, CopilotUsageSnapshot, CLIENT_ID, COPILOT_INTEGRATION_ID,
    COPILOT_USER_AGENT, EDITOR_PLUGIN_VERSION, EDITOR_VERSION, GITHUB_API_VERSION,
};
use nexus_core::{now_iso, AppError, CopilotAccountId, ErrorCode, Result, Secret};
use nexus_store::{copilot_secret, CopilotSecret, Db, SecretStore, SqlExt};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopilotStatus {
    Active,
    AuthFailed,
    Disabled,
}

impl CopilotStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CopilotStatus::Active => "active",
            CopilotStatus::AuthFailed => "auth_failed",
            CopilotStatus::Disabled => "disabled",
        }
    }

    pub fn from_db(s: &str, enabled: bool) -> Self {
        if !enabled {
            return CopilotStatus::Disabled;
        }
        match s {
            "auth_failed" => CopilotStatus::AuthFailed,
            "disabled" => CopilotStatus::Disabled,
            _ => CopilotStatus::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotAccount {
    pub id: CopilotAccountId,
    pub label: String,
    pub github_host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub api_endpoint: String,
    pub status: CopilotStatus,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<CopilotUsageSnapshot>,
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
pub struct CopilotDeviceSession {
    pub session_id: String,
    pub github_host: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CopilotDevicePollStatus {
    Pending { interval_secs: u64 },
    Complete { account: Box<CopilotAccount> },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotImportReport {
    pub scanned_paths: Vec<String>,
    pub imported: Vec<CopilotAccount>,
}

#[derive(Clone)]
struct PendingDeviceFlow {
    github_host: String,
    device_code: String,
    interval_secs: u64,
    created_at_epoch: i64,
    expires_in: i64,
}

fn build_copilot_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none());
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

pub struct CopilotService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    pending_flows: Mutex<HashMap<String, PendingDeviceFlow>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    host_override: Option<String>,
}

impl CopilotService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_copilot_http_client(None)),
            proxy_url: RwLock::new(None),
            pending_flows: Mutex::new(HashMap::new()),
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
            build_copilot_http_client(clean.as_deref());
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 清除缓存的短效 Copilot 推理令牌，供 401 时立即换票重试。
    pub fn invalidate_inference_token(&self, id: &str) {
        let acct_id = CopilotAccountId::from_raw(id.to_string());
        let _ = self
            .secrets
            .delete(&copilot_secret(&acct_id, CopilotSecret::CopilotToken));
        let _ = self.db.with(|conn| {
            conn.execute(
                "UPDATE copilot_accounts SET token_expires_at = NULL WHERE id = ?1",
                [id],
            )
        });
    }

    #[cfg(test)]
    pub fn with_test_host(db: Arc<Db>, secrets: Arc<dyn SecretStore>, base_url: String) -> Self {
        let mut s = Self::new(db, secrets);
        s.host_override = Some(base_url);
        s
    }

    fn effective_host<'a>(&'a self, github_host: &'a str) -> &'a str {
        self.host_override.as_deref().unwrap_or(github_host)
    }

    fn account_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.refresh_locks.lock().unwrap();
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn list(&self) -> Result<Vec<CopilotAccount>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, github_host, login, email, plan, api_endpoint,
                        status, enabled, note, token_expires_at, usage_json, models_json,
                        last_checked_at, last_error, created_at, updated_at
                 FROM copilot_accounts
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], row_to_account)?;
            rows.collect()
        })
    }

    pub fn get(&self, id: &str) -> Result<CopilotAccount> {
        self.db
            .read(|conn| {
                conn.query_row(
                    "SELECT id, account_ref, github_host, login, email, plan, api_endpoint,
                            status, enabled, note, token_expires_at, usage_json, models_json,
                            last_checked_at, last_error, created_at, updated_at
                     FROM copilot_accounts WHERE id = ?1",
                    [id],
                    row_to_account,
                )
                .optional()
            })?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::AccountNotFound,
                    format!("找不到 GitHub Copilot 账号：{id}"),
                )
            })
    }

    pub fn find_by_label_or_id(&self, needle: &str) -> Option<CopilotAccount> {
        let needle = needle.trim();
        if needle.is_empty() {
            return None;
        }
        let all = self.list().ok()?;
        all.into_iter().find(|a| {
            a.id.as_str().eq_ignore_ascii_case(needle)
                || a.label.eq_ignore_ascii_case(needle)
                || a.login
                    .as_deref()
                    .map(|l| l.eq_ignore_ascii_case(needle))
                    .unwrap_or(false)
        })
    }

    pub async fn start_device_login(
        &self,
        enterprise_host: Option<&str>,
    ) -> Result<CopilotDeviceSession> {
        let github_host = normalize_github_host(enterprise_host)?;
        let url = device_code_url(self.effective_host(&github_host));
        let resp = self
            .http_client()
            .post(&url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("User-Agent", COPILOT_USER_AGENT)
            .json(&serde_json::json!({
                "client_id": CLIENT_ID,
                "scope": "read:user",
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("请求 GitHub 设备授权码失败：{e}")))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 GitHub 设备授权响应失败：{e}")))?;
        if !status.is_success() {
            let msg = body
                .get("error_description")
                .or_else(|| body.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("GitHub 拒绝返回设备码");
            return Err(AppError::new(
                ErrorCode::Upstream,
                format!("获取 GitHub 设备码失败（HTTP {}）：{msg}", status.as_u16()),
            ));
        }

        let device_code = body
            .get("device_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::internal("GitHub 未返回 device_code。"))?
            .to_string();
        let user_code = body
            .get("user_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::internal("GitHub 未返回 user_code。"))?
            .to_string();
        let verification_uri = body
            .get("verification_uri")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("https://{github_host}/login/device"));
        let interval_secs = body
            .get("interval")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .max(2);
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(900);

        let session_id = uuid::Uuid::new_v4().to_string();
        let now_epoch = OffsetDateTime::now_utc().unix_timestamp();
        {
            let mut flows = self.pending_flows.lock().unwrap();
            flows.retain(|_, f| now_epoch - f.created_at_epoch < f.expires_in + 60);
            flows.insert(
                session_id.clone(),
                PendingDeviceFlow {
                    github_host: github_host.clone(),
                    device_code,
                    interval_secs,
                    created_at_epoch: now_epoch,
                    expires_in: expires_in as i64,
                },
            );
        }

        Ok(CopilotDeviceSession {
            session_id,
            github_host,
            user_code,
            verification_uri,
            expires_in,
            interval_secs,
        })
    }

    pub async fn poll_device_login(
        &self,
        session_id: &str,
        note: Option<String>,
    ) -> Result<CopilotDevicePollStatus> {
        let flow = {
            let flows = self.pending_flows.lock().unwrap();
            flows.get(session_id).cloned()
        }
        .ok_or_else(|| AppError::invalid("设备码会话不存在或已过期，请重新获取验证码。"))?;

        let now_epoch = OffsetDateTime::now_utc().unix_timestamp();
        if now_epoch - flow.created_at_epoch > flow.expires_in {
            self.pending_flows.lock().unwrap().remove(session_id);
            return Err(AppError::invalid("验证码已过期，请重新点击开始登录。"));
        }

        let url = oauth_token_url(self.effective_host(&flow.github_host));
        let resp = self
            .http_client()
            .post(&url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("User-Agent", COPILOT_USER_AGENT)
            .json(&serde_json::json!({
                "client_id": CLIENT_ID,
                "device_code": flow.device_code,
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 GitHub 授权状态失败：{e}")))?;
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 GitHub 授权结果失败：{e}")))?;

        if let Some(access_token) = body
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.pending_flows.lock().unwrap().remove(session_id);
            let acct = self
                .save_and_probe_oauth_token(access_token, &flow.github_host, None, note)
                .await?;
            return Ok(CopilotDevicePollStatus::Complete {
                account: Box::new(acct),
            });
        }

        let err = body.get("error").and_then(Value::as_str).unwrap_or("");
        match err {
            "authorization_pending" => Ok(CopilotDevicePollStatus::Pending {
                interval_secs: flow.interval_secs,
            }),
            "slow_down" => {
                let next = body
                    .get("interval")
                    .and_then(Value::as_u64)
                    .unwrap_or(flow.interval_secs + 5)
                    .max(flow.interval_secs + 5);
                if let Some(entry) = self.pending_flows.lock().unwrap().get_mut(session_id) {
                    entry.interval_secs = next;
                }
                Ok(CopilotDevicePollStatus::Pending {
                    interval_secs: next,
                })
            }
            "expired_token" => {
                self.pending_flows.lock().unwrap().remove(session_id);
                Err(AppError::invalid("验证码已过期，请重新获取。"))
            }
            "access_denied" => {
                self.pending_flows.lock().unwrap().remove(session_id);
                Err(AppError::new(
                    ErrorCode::Unauthorized,
                    "你在浏览器里取消了 GitHub 授权。",
                ))
            }
            _ => {
                let desc = body
                    .get("error_description")
                    .and_then(Value::as_str)
                    .unwrap_or("GitHub 未返回授权令牌");
                Err(AppError::new(ErrorCode::Upstream, desc.to_string()))
            }
        }
    }

    /// 扫描本机 VS Code / JetBrains / Copilot CLI 已登录的 `~/.config/github-copilot/{hosts,apps}.json`。
    pub async fn scan_local_sessions(&self) -> Result<CopilotImportReport> {
        let candidates = local_copilot_config_paths();
        let mut scanned_paths = Vec::new();
        let mut found_tokens: Vec<(String, String, Option<String>)> = Vec::new();

        for path in candidates {
            if !path.is_file() {
                continue;
            }
            scanned_paths.push(path.display().to_string());
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Some(obj) = doc.as_object() else {
                continue;
            };
            for (key, entry) in obj {
                let Some(token) = entry
                    .get("oauth_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                // key 可能是 "github.com" 或 "github.com:Iv1.b507a08c87ecfe98"
                let raw_host = key.split(':').next().unwrap_or("github.com");
                let host = normalize_github_host(Some(raw_host))
                    .unwrap_or_else(|_| "github.com".to_string());
                let user = entry
                    .get("user")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if !found_tokens
                    .iter()
                    .any(|(t, h, _)| t == token && h == &host)
                {
                    found_tokens.push((token.to_string(), host, user));
                }
            }
        }

        let mut imported = Vec::new();
        for (token, host, hint_user) in found_tokens {
            if let Ok(acct) = self
                .save_and_probe_oauth_token(&token, &host, hint_user, None)
                .await
            {
                imported.push(acct);
            }
        }
        Ok(CopilotImportReport {
            scanned_paths,
            imported,
        })
    }

    pub async fn import_token_or_json(
        &self,
        raw: &str,
        enterprise_host: Option<&str>,
        label: Option<String>,
        note: Option<String>,
    ) -> Result<CopilotAccount> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::invalid(
                "请粘贴 GitHub OAuth 令牌（ghu_ / gho_ 开头）或导出的 JSON。",
            ));
        }

        let mut host = normalize_github_host(enterprise_host)?;
        let mut token = String::new();
        let mut login_hint = label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 格式无法解析：{e}")))?;
            if let Some(t) = v
                .get("oauth_token")
                .or_else(|| v.get("github_token"))
                .or_else(|| v.get("githubToken"))
                .or_else(|| v.get("refresh"))
                .or_else(|| v.get("access_token"))
                .or_else(|| v.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                token = t.to_string();
            }
            if let Some(h) = v
                .get("github_host")
                .or_else(|| v.get("githubHost"))
                .or_else(|| v.get("enterpriseUrl"))
                .or_else(|| v.get("host"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                host = normalize_github_host(Some(h))?;
            }
            if login_hint.is_none() {
                login_hint = v
                    .get("login")
                    .or_else(|| v.get("user"))
                    .or_else(|| v.get("label"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
            }
        } else {
            let clean = trimmed
                .strip_prefix("Bearer ")
                .or_else(|| trimmed.strip_prefix("bearer "))
                .or_else(|| trimmed.strip_prefix("token "))
                .unwrap_or(trimmed)
                .trim();
            token = clean.to_string();
        }

        if token.is_empty() {
            return Err(AppError::invalid("未在输入中找到 GitHub OAuth 令牌。"));
        }

        self.save_and_probe_oauth_token(&token, &host, login_hint, note)
            .await
    }

    pub fn import_token_sync(
        &self,
        github_token: &str,
        github_host: Option<&str>,
        login: Option<String>,
        note: Option<String>,
    ) -> Result<CopilotAccount> {
        let token = github_token.trim();
        if token.is_empty() {
            return Err(AppError::invalid("GitHub OAuth 令牌不能为空。"));
        }
        let host = normalize_github_host(github_host)?;
        let api_endpoint = default_api_endpoint(&host);
        let account_ref = build_account_ref(&host, login.as_deref(), token);
        self.upsert_account_record(
            &account_ref,
            &host,
            login,
            None,
            None,
            &api_endpoint,
            token,
            None,
            None,
            None,
            all_static_model_ids(),
            note,
        )
    }

    pub fn export_token_json(&self, id: &str) -> Result<String> {
        let acct = self.get(id)?;
        let gh_tok = self
            .secrets
            .get(&copilot_secret(&acct.id, CopilotSecret::GithubToken))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::AccountNotFound,
                    "未找到该账号的 GitHub OAuth 令牌。",
                )
            })?;
        let payload = serde_json::json!({
            "platform": "copilot",
            "githubHost": acct.github_host,
            "login": acct.login,
            "plan": acct.plan,
            "oauth_token": gh_tok.expose(),
            "note": acct.note,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|e| AppError::internal(format!("序列化导出 JSON 失败：{e}")))
    }

    async fn save_and_probe_oauth_token(
        &self,
        github_token: &str,
        github_host: &str,
        login_hint: Option<String>,
        note: Option<String>,
    ) -> Result<CopilotAccount> {
        let eff_host = self.effective_host(github_host);
        // 1) 查询额度与用户名（/copilot_internal/user）
        let mut usage_opt: Option<CopilotUsageSnapshot> = None;
        let mut login = login_hint;
        let mut plan = None;
        let user_url = copilot_user_url(eff_host);
        if let Ok(resp) = self
            .http_client()
            .get(&user_url)
            .header("Accept", "application/json")
            .header("Authorization", format!("token {github_token}"))
            .header("User-Agent", COPILOT_USER_AGENT)
            .header("Editor-Version", EDITOR_VERSION)
            .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .send()
            .await
        {
            if resp.status().as_u16() == 401 {
                return Err(AppError::new(
                    ErrorCode::Unauthorized,
                    "GitHub OAuth 令牌无效或已过期，请重新授权。",
                ));
            }
            if resp.status().is_success() {
                if let Ok(body) = resp.json::<Value>().await {
                    let snap = parse_usage_response(&body);
                    if snap.login.is_some() {
                        login = snap.login.clone();
                    }
                    plan = snap.plan.clone();
                    usage_opt = Some(snap);
                }
            }
        }

        // 2) 尝试换取一次 Copilot 短票（/copilot_internal/v2/token），验证 Copilot 资格并拿到推理端点
        let mut copilot_tok_opt: Option<String> = None;
        let mut expires_iso_opt: Option<String> = None;
        let mut api_endpoint = default_api_endpoint(github_host);
        if let Ok((tok, exp_iso, ep)) = self
            .exchange_inference_token(github_host, github_token)
            .await
        {
            copilot_tok_opt = Some(tok);
            expires_iso_opt = Some(exp_iso);
            if !ep.is_empty() {
                api_endpoint = ep;
            }
        }

        // 3) 拉取实时模型目录（失败则回退静态目录）
        let mut models = all_static_model_ids();
        if let Some(ref ctok) = copilot_tok_opt {
            if let Ok(live) = self.fetch_models_catalog(&api_endpoint, ctok).await {
                if !live.is_empty() {
                    models = live;
                }
            }
        }

        let account_ref = build_account_ref(github_host, login.as_deref(), github_token);
        self.upsert_account_record(
            &account_ref,
            github_host,
            login,
            None,
            plan,
            &api_endpoint,
            github_token,
            copilot_tok_opt.as_deref(),
            expires_iso_opt,
            usage_opt,
            models,
            note,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_account_record(
        &self,
        account_ref: &str,
        github_host: &str,
        login: Option<String>,
        email: Option<String>,
        plan: Option<String>,
        api_endpoint: &str,
        github_token: &str,
        copilot_token: Option<&str>,
        token_expires_at: Option<String>,
        usage: Option<CopilotUsageSnapshot>,
        models: Vec<String>,
        note: Option<String>,
    ) -> Result<CopilotAccount> {
        let now = now_iso();
        let existing_id: Option<String> = self.db.read(|conn| {
            conn.query_row(
                "SELECT id FROM copilot_accounts WHERE account_ref = ?1",
                [account_ref],
                |r| r.get(0),
            )
            .optional()
        })?;
        let id = existing_id
            .map(CopilotAccountId::from_raw)
            .unwrap_or_default();
        let usage_json = usage.as_ref().and_then(|u| serde_json::to_string(u).ok());
        let models_json = serde_json::to_string(&models).ok();
        let checked_at = if usage_json.is_some() || copilot_token.is_some() {
            Some(now.clone())
        } else {
            None
        };

        self.db.tx(|tx| {
            tx.execute(
                "INSERT INTO copilot_accounts (
                    id, account_ref, github_host, login, email, plan, api_endpoint,
                    status, enabled, note, token_expires_at, usage_json, models_json,
                    last_checked_at, last_error, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', 1, ?8, ?9, ?10, ?11, ?12, NULL, ?13, ?13)
                 ON CONFLICT(account_ref) DO UPDATE SET
                    github_host = excluded.github_host,
                    login = COALESCE(excluded.login, copilot_accounts.login),
                    email = COALESCE(excluded.email, copilot_accounts.email),
                    plan = COALESCE(excluded.plan, copilot_accounts.plan),
                    api_endpoint = excluded.api_endpoint,
                    status = 'active',
                    note = COALESCE(excluded.note, copilot_accounts.note),
                    token_expires_at = COALESCE(excluded.token_expires_at, copilot_accounts.token_expires_at),
                    usage_json = COALESCE(excluded.usage_json, copilot_accounts.usage_json),
                    models_json = COALESCE(excluded.models_json, copilot_accounts.models_json),
                    last_checked_at = COALESCE(excluded.last_checked_at, copilot_accounts.last_checked_at),
                    last_error = NULL,
                    updated_at = excluded.updated_at",
                params![
                    id.as_str(),
                    account_ref,
                    github_host,
                    login,
                    email,
                    plan,
                    api_endpoint,
                    note,
                    token_expires_at,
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
            &copilot_secret(&id, CopilotSecret::GithubToken),
            &Secret::new(github_token),
        )?;
        if let Some(ctok) = copilot_token {
            self.secrets.set(
                &copilot_secret(&id, CopilotSecret::CopilotToken),
                &Secret::new(ctok),
            )?;
        }
        self.get(id.as_str())
    }

    async fn exchange_inference_token(
        &self,
        github_host: &str,
        github_token: &str,
    ) -> Result<(String, String, String)> {
        let url = copilot_token_url(self.effective_host(github_host));
        let resp = self
            .http_client()
            .get(&url)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {github_token}"))
            .header("User-Agent", COPILOT_USER_AGENT)
            .header("Editor-Version", EDITOR_VERSION)
            .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID)
            .send()
            .await
            .map_err(|e| AppError::network(format!("换取 Copilot 推理令牌失败：{e}")))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Copilot 令牌响应失败：{e}")))?;
        if status.as_u16() == 401 {
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "GitHub 登录已过期，无法换取 Copilot 推理令牌。",
            ));
        }
        if !status.is_success() {
            let msg = body
                .get("message")
                .or_else(|| body.get("error_details").and_then(|d| d.get("message")))
                .and_then(Value::as_str)
                .unwrap_or("该账号可能未开通 GitHub Copilot 订阅");
            return Err(AppError::new(
                ErrorCode::Upstream,
                format!("换取 Copilot 令牌失败（HTTP {}）：{msg}", status.as_u16()),
            ));
        }
        let token = body
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::internal("Copilot 令牌接口未返回 token。"))?
            .to_string();
        let exp_epoch = body
            .get("expires_at")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| OffsetDateTime::now_utc().unix_timestamp() + 1500);
        let exp_iso = OffsetDateTime::from_unix_timestamp(exp_epoch)
            .ok()
            .and_then(|t| t.format(&Rfc3339).ok())
            .unwrap_or_else(now_iso);
        let endpoint = body
            .get("endpoints")
            .and_then(|e| e.get("api"))
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_api_endpoint(github_host));

        Ok((token, exp_iso, endpoint))
    }

    async fn fetch_models_catalog(
        &self,
        api_endpoint: &str,
        copilot_token: &str,
    ) -> Result<Vec<String>> {
        let base = self
            .host_override
            .as_deref()
            .unwrap_or(api_endpoint)
            .trim_end_matches('/');
        let url = format!("{base}/models");
        let resp = self
            .http_client()
            .get(&url)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {copilot_token}"))
            .header("User-Agent", COPILOT_USER_AGENT)
            .header("Editor-Version", EDITOR_VERSION)
            .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID)
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Copilot 模型目录失败：{e}")))?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Copilot 模型列表失败：{e}")))?;
        Ok(parse_models_response(&body))
    }

    /// 获取可用的 Copilot 短效推理令牌与对应 API 根地址；临期（120 秒内）自动续期。
    pub async fn fresh_inference_token(&self, id: &str) -> Result<(String, String)> {
        let guard_arc = self.account_lock(id);
        let _guard = guard_arc.lock().await;

        let acct = self.get(id)?;
        if let (Some(ref exp_str), Ok(Some(cached))) = (
            &acct.token_expires_at,
            self.secrets
                .get(&copilot_secret(&acct.id, CopilotSecret::CopilotToken)),
        ) {
            if let Ok(exp_dt) = OffsetDateTime::parse(exp_str, &Rfc3339) {
                if exp_dt.unix_timestamp() - OffsetDateTime::now_utc().unix_timestamp() > 120 {
                    return Ok((cached.expose().to_string(), acct.api_endpoint));
                }
            }
        }

        let gh_tok = self
            .secrets
            .get(&copilot_secret(&acct.id, CopilotSecret::GithubToken))?
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "缺少 GitHub OAuth 令牌，请重新登录。",
                )
            })?;

        match self
            .exchange_inference_token(&acct.github_host, gh_tok.expose())
            .await
        {
            Ok((token, exp_iso, endpoint)) => {
                self.secrets.set(
                    &copilot_secret(&acct.id, CopilotSecret::CopilotToken),
                    &Secret::new(&token),
                )?;
                let now = now_iso();
                self.db.with(|conn| {
                    conn.execute(
                        "UPDATE copilot_accounts
                         SET token_expires_at = ?1,
                             api_endpoint = ?2,
                             status = CASE WHEN enabled = 1 THEN 'active' ELSE 'disabled' END,
                             last_error = NULL,
                             updated_at = ?3
                         WHERE id = ?4",
                        params![exp_iso, endpoint, now, acct.id.as_str()],
                    )
                })?;
                Ok((token, endpoint))
            }
            Err(err) => {
                if err.code == ErrorCode::Unauthorized {
                    let _ = self.mark_auth_failed(acct.id.as_str(), &err.message);
                }
                Err(err)
            }
        }
    }

    pub async fn refresh_quota(&self, id: &str) -> Result<CopilotAccount> {
        let acct = self.get(id)?;
        let gh_tok = self
            .secrets
            .get(&copilot_secret(&acct.id, CopilotSecret::GithubToken))?
            .ok_or_else(|| AppError::new(ErrorCode::Unauthorized, "缺少 GitHub OAuth 令牌。"))?;

        let url = copilot_user_url(self.effective_host(&acct.github_host));
        let resp = self
            .http_client()
            .get(&url)
            .header("Accept", "application/json")
            .header("Authorization", format!("token {}", gh_tok.expose()))
            .header("User-Agent", COPILOT_USER_AGENT)
            .header("Editor-Version", EDITOR_VERSION)
            .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
            .header("Copilot-Integration-Id", COPILOT_INTEGRATION_ID)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Copilot 额度失败：{e}")))?;

        let status = resp.status();
        if status.as_u16() == 401 {
            let msg = "GitHub 登录已失效，请重新获取设备码登录。";
            let _ = self.mark_auth_failed(acct.id.as_str(), msg);
            return Err(AppError::new(ErrorCode::Unauthorized, msg));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let msg = format!(
                "查询 Copilot 额度失败（HTTP {}）：{}",
                status.as_u16(),
                text.chars().take(160).collect::<String>()
            );
            let now = now_iso();
            let _ = self.db.with(|conn| {
                conn.execute(
                    "UPDATE copilot_accounts SET last_error = ?1, last_checked_at = ?2, updated_at = ?2 WHERE id = ?3",
                    params![msg, now, acct.id.as_str()],
                )
            });
            return Err(AppError::new(ErrorCode::Upstream, msg));
        }

        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Copilot 额度数据失败：{e}")))?;
        let snap = parse_usage_response(&body);

        // 顺带尝试刷新模型目录（不阻塞额度主流程）
        let mut next_models = acct.models.clone();
        if let Ok((ctok, ep)) = self.fresh_inference_token(acct.id.as_str()).await {
            if let Ok(live) = self.fetch_models_catalog(&ep, &ctok).await {
                if !live.is_empty() {
                    next_models = live;
                }
            }
        }

        let usage_json = serde_json::to_string(&snap).ok();
        let models_json = serde_json::to_string(&next_models).ok();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE copilot_accounts
                 SET login = COALESCE(?1, login),
                     plan = COALESCE(?2, plan),
                     usage_json = ?3,
                     models_json = COALESCE(?4, models_json),
                     status = CASE WHEN enabled = 1 THEN 'active' ELSE 'disabled' END,
                     last_checked_at = ?5,
                     last_error = NULL,
                     updated_at = ?5
                 WHERE id = ?6",
                params![
                    snap.login,
                    snap.plan,
                    usage_json,
                    models_json,
                    now,
                    acct.id.as_str()
                ],
            )
        })?;
        self.get(acct.id.as_str())
    }

    pub async fn refresh_all_quotas(&self) -> Vec<Result<CopilotAccount>> {
        let accounts = match self.list() {
            Ok(list) => list,
            Err(e) => return vec![Err(e)],
        };
        let mut out = Vec::with_capacity(accounts.len());
        for acct in accounts {
            out.push(self.refresh_quota(acct.id.as_str()).await);
        }
        out
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<CopilotAccount> {
        let now = now_iso();
        let status = if enabled { "active" } else { "disabled" };
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE copilot_accounts SET enabled = ?1, status = ?2, updated_at = ?3 WHERE id = ?4",
                params![i32::from(enabled), status, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 GitHub Copilot 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn update_note(&self, id: &str, note: Option<String>) -> Result<CopilotAccount> {
        let clean = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE copilot_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 GitHub Copilot 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn mark_auth_failed(&self, id: &str, reason: &str) -> Result<()> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE copilot_accounts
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
        for kind in CopilotSecret::ALL {
            let _ = self.secrets.delete(&copilot_secret(&acct.id, kind));
        }
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM copilot_accounts WHERE id = ?1",
                [acct.id.as_str()],
            )
        })?;
        Ok(())
    }
}

fn build_account_ref(github_host: &str, login: Option<&str>, token: &str) -> String {
    if let Some(l) = login.map(str::trim).filter(|s| !s.is_empty()) {
        return format!(
            "{}@{}",
            l.to_ascii_lowercase(),
            github_host.to_ascii_lowercase()
        );
    }
    let tail: String = token
        .chars()
        .rev()
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("token-{tail}@{}", github_host.to_ascii_lowercase())
}

fn account_label(account_ref: &str, github_host: &str, login: Option<&str>) -> String {
    if let Some(l) = login.filter(|s| !s.is_empty()) {
        if github_host.eq_ignore_ascii_case("github.com") {
            return l.to_string();
        }
        return format!("{l} ({github_host})");
    }
    account_ref.to_string()
}

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<CopilotAccount> {
    let raw_id: String = row.get(0)?;
    let account_ref: String = row.get(1)?;
    let github_host: String = row.get(2)?;
    let login: Option<String> = row.get(3)?;
    let email: Option<String> = row.get(4)?;
    let plan: Option<String> = row.get(5)?;
    let api_endpoint: String = row.get(6)?;
    let raw_status: String = row.get(7)?;
    let enabled_int: i32 = row.get(8)?;
    let note: Option<String> = row.get(9)?;
    let token_expires_at: Option<String> = row.get(10)?;
    let usage_json: Option<String> = row.get(11)?;
    let models_json: Option<String> = row.get(12)?;
    let last_checked_at: Option<String> = row.get(13)?;
    let last_error: Option<String> = row.get(14)?;
    let created_at: String = row.get(15)?;
    let updated_at: String = row.get(16)?;

    let enabled = enabled_int != 0;
    let status = CopilotStatus::from_db(&raw_status, enabled);
    let usage = usage_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<CopilotUsageSnapshot>(s).ok());
    let models = models_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(all_static_model_ids);
    let label = account_label(&account_ref, &github_host, login.as_deref());

    Ok(CopilotAccount {
        id: CopilotAccountId::from_raw(raw_id),
        label,
        github_host,
        login,
        email,
        plan,
        api_endpoint,
        status,
        enabled,
        note,
        token_expires_at,
        usage,
        models,
        last_checked_at,
        last_error,
        created_at,
        updated_at,
    })
}

fn local_copilot_config_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            dirs.push(PathBuf::from(xdg).join("github-copilot"));
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let home = PathBuf::from(home);
        dirs.push(home.join(".config").join("github-copilot"));
        #[cfg(target_os = "windows")]
        dirs.push(home.join("AppData").join("Local").join("github-copilot"));
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            dirs.push(PathBuf::from(local_app_data).join("github-copilot"));
        }
    }
    let mut files = Vec::new();
    for dir in dirs {
        for name in ["hosts.json", "apps.json"] {
            let f = dir.join(name);
            if !files.contains(&f) {
                files.push(f);
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;
    use serde_json::json;

    #[tokio::test]
    async fn device_login_token_exchange_and_quota_refresh_round_trip() {
        let app = axum::Router::new()
            .route(
                "/login/device/code",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "device_code": "dev_123",
                        "user_code": "ABCD-1234",
                        "verification_uri": "https://github.com/login/device",
                        "expires_in": 900,
                        "interval": 5
                    }))
                }),
            )
            .route(
                "/login/oauth/access_token",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "access_token": "ghu_test_oauth_token",
                        "token_type": "bearer"
                    }))
                }),
            )
            .route(
                "/copilot_internal/user",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "login": "devcat",
                        "copilot_plan": "individual_pro",
                        "quota_reset_date_utc": "2026-12-31T00:00:00Z",
                        "quota_snapshots": {
                            "premium_interactions": {
                                "entitlement": 300,
                                "quota_remaining": 270,
                                "unlimited": false
                            }
                        }
                    }))
                }),
            )
            .route(
                "/copilot_internal/v2/token",
                axum::routing::get(|| async {
                    let exp = OffsetDateTime::now_utc().unix_timestamp() + 1800;
                    axum::Json(json!({
                        "token": "tid=test_tok",
                        "expires_at": exp
                    }))
                }),
            )
            .route(
                "/models",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "data": [
                            { "id": "claude-sonnet-4.6", "capabilities": { "type": "chat" } },
                            { "id": "gpt-5.4", "capabilities": { "type": "chat" } },
                            { "id": "text-embedding-3-small", "capabilities": { "type": "embeddings" } }
                        ]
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
        let svc = CopilotService::with_test_host(db, secrets, format!("http://{addr}"));

        let session = svc.start_device_login(None).await.unwrap();
        assert_eq!(session.user_code, "ABCD-1234");

        let poll = svc
            .poll_device_login(&session.session_id, Some("主力号".into()))
            .await
            .unwrap();
        let CopilotDevicePollStatus::Complete { account } = poll else {
            panic!("expected Complete");
        };
        assert_eq!(account.login.as_deref(), Some("devcat"));
        assert_eq!(account.plan.as_deref(), Some("individual_pro"));
        assert_eq!(account.models, vec!["claude-sonnet-4.6", "gpt-5.4"]);
        assert_eq!(account.usage.as_ref().unwrap().windows[0].used, Some(30.0));

        let (ctok, _) = svc
            .fresh_inference_token(account.id.as_str())
            .await
            .unwrap();
        assert_eq!(ctok, "tid=test_tok");
    }
}
