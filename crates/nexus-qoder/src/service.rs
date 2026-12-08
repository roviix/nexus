//! Qoder 账号用例：贴 PAT、启停、取能签名的 job token。
//!
//! 导入时就把 PAT 换成 job token 并问一次 userinfo。换不成的 PAT 不入库——
//! 否则列表里会出现一个永远发不出请求的号。短票过期后再拿 PAT 换，不走刷新接口。

use crate::auth;
use crate::model::{QoderAccount, QoderBackend, QoderIdentity, QoderStatus};
use crate::protocol;
use crate::repo::{QoderAccounts, StoredPat, Upserted};
use crate::usage;
use nexus_core::{AppError, ErrorCode, QoderAccountId, Result, Secret};
use nexus_store::{Db, QoderSecret, SecretStore};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

struct PendingQoderLogin {
    backend: QoderBackend,
    nonce: String,
    verifier: String,
    machine_id: String,
    note: Option<String>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginStart {
    pub login_id: String,
    pub authorize_url: String,
    pub callback_listening: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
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

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientProbe {
    pub present: bool,
    pub path: String,
}

pub struct QoderService {
    pub repo: QoderAccounts,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pending_login: Mutex<Option<(String, PendingQoderLogin)>>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub accounts: Vec<QoderAccount>,
    pub created: usize,
    pub updated: usize,
    pub skipped: Vec<String>,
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
        match reqwest::Proxy::all(url) {
            Ok(proxy) => {
                let proxy =
                    proxy.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
                builder = builder.no_proxy().proxy(proxy);
            }
            Err(err) => {
                tracing::warn!(%err, proxy = %url, "Qoder 出站代理地址无效，忽略");
            }
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

impl QoderService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            repo: QoderAccounts::new(db, secrets),
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            refresh_locks: Mutex::new(HashMap::new()),
            pending_login: Mutex::new(None),
        }
    }

    /// 同步网关配置的出站代理（`http://`、`https://`、`socks5://`、`socks5h://`）。
    pub fn set_proxy(&self, proxy_url: Option<String>) {
        let clean = normalize_proxy(proxy_url);
        {
            let current = self.proxy_url.read().unwrap_or_else(|e| e.into_inner());
            if *current == clean {
                return;
            }
        }
        let http = build_http_client(clean.as_deref());
        *self.http.write().unwrap_or_else(|e| e.into_inner()) = http;
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn refresh_lock(&self, id: &QoderAccountId) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.as_str().to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn models(&self) -> Vec<String> {
        protocol::catalog()
    }

    pub fn list(&self) -> Result<Vec<QoderAccount>> {
        self.repo.list()
    }

    pub fn get(&self, id: &QoderAccountId) -> Result<QoderAccount> {
        self.repo.get(id)
    }

    pub fn remove(&self, id: &QoderAccountId) -> Result<()> {
        self.repo.remove(id)
    }

    pub fn set_enabled(&self, id: &QoderAccountId, enabled: bool) -> Result<QoderAccount> {
        self.repo.set_enabled(id, enabled)
    }

    pub fn set_note(&self, id: &QoderAccountId, note: Option<&str>) -> Result<QoderAccount> {
        self.repo.set_note(id, note)
    }

    pub fn identity_of_label(&self, label: &str) -> Option<QoderIdentity> {
        let account = self.repo.by_label(label).ok()??;
        Some(self.repo.identity_of(&account))
    }

    /// 聊天被拒（登录过期）之后调用。下一轮取 token 会重新交换 PAT。
    pub fn invalidate_label(&self, label: &str) {
        let Ok(Some(account)) = self.repo.by_label(label) else {
            return;
        };
        let _ = self.repo.expire_token(&account.id);
        let _ = self.repo.record_failure(
            &account.id,
            "Qoder 拒绝了这把登录态",
            Some(QoderStatus::NeedsLogin),
        );
    }

    /// 一行一个 PAT。`backend` 是默认边；某一行写成 `cn …` 或 `global …` 就改这一行。
    pub async fn import_text(
        &self,
        text: &str,
        backend: QoderBackend,
        note: Option<&str>,
    ) -> Result<ImportReport> {
        let lines = parse_lines(text, backend)?;
        let mut report = ImportReport {
            accounts: Vec::new(),
            created: 0,
            updated: 0,
            skipped: Vec::new(),
        };
        for (line_backend, pat) in lines {
            match self.exchange_and_store(line_backend, &pat, note).await {
                Ok(Upserted { account, created }) => {
                    if created {
                        report.created += 1;
                    } else {
                        report.updated += 1;
                    }
                    let account = match self.refresh_usage(&account.id).await {
                        Ok(fresh) => fresh,
                        Err(err) => {
                            tracing::warn!(%err, "导入后没问到 Qoder 用量");
                            account
                        }
                    };
                    report.accounts.push(account);
                }
                Err(err) => report.skipped.push(err.message),
            }
        }
        if report.accounts.is_empty() {
            let why = report.skipped.join("；");
            return Err(AppError::invalid(if why.is_empty() {
                "没有导入到任何 Qoder 账号。".to_string()
            } else {
                format!("没有导入到任何 Qoder 账号：{why}")
            })
            .with_hint(
                "到 qoder.com/account/integrations（国内版是 qoder.com.cn）创建一把 Personal Access Token，整行贴进来。",
            ));
        }
        Ok(report)
    }

    async fn exchange_and_store(
        &self,
        backend: QoderBackend,
        pat: &str,
        note: Option<&str>,
    ) -> Result<Upserted> {
        let http = self.http_client();
        let exchanged = auth::exchange_pat(&http, backend, pat)
            .await
            .map_err(|message| {
                AppError::invalid(message)
                    .with_hint("确认这把 PAT 还有效，并且选对了国际版 / 国内版。")
            })?;
        if exchanged.user_id.trim().is_empty() {
            return Err(AppError::invalid(
                "PAT 换到了 job token，但没有拿到 user id。没有 user id 签不出聊天请求。",
            ));
        }
        let machine_id = uuid::Uuid::new_v4().to_string();
        self.repo.upsert(
            &StoredPat {
                backend,
                pat: pat.to_string(),
                user_id: exchanged.user_id,
                email: exchanged.email,
                name: exchanged.name,
                machine_id,
                job_token: exchanged.job_token,
                job_refresh: exchanged.job_refresh,
                expires_at: exchanged.expires_at,
            },
            note,
        )
    }

    /// 问一次套餐和额度，写进账号快照。登录态坏了由 `credential` 标成需要重贴；
    /// 额度接口自己拒绝时只记错误，号还能继续出流量。
    pub async fn refresh_usage(&self, id: &QoderAccountId) -> Result<QoderAccount> {
        let token = self.credential(id).await?;
        let account = self.repo.get(id)?;
        let http = self.http_client();
        match usage::fetch(&http, account.backend, token.expose()).await {
            Ok(snapshot) => {
                self.repo.save_usage(id, &snapshot)?;
                self.repo.get(id)
            }
            Err(err) if err.auth => {
                let _ = self.repo.record_failure(id, &err.message, None);
                Err(AppError::unauthorized(err.message)
                    .with_hint("重新贴一次 Personal Access Token。"))
            }
            Err(err) => {
                let _ = self.repo.record_failure(id, &err.message, None);
                Err(AppError::upstream(err.message).with_hint("过一会儿再刷新。"))
            }
        }
    }

    /// 网关要的短票。快过期就用 PAT 再换一把（按账号串行单飞）。
    pub async fn credential(&self, id: &QoderAccountId) -> Result<Secret> {
        let account = self.repo.get(id)?;
        if !auth::expired(account.access_expires_at.as_deref()) {
            if let Some(token) = self
                .repo
                .secret(id, QoderSecret::JobToken)?
                .filter(|t| !t.expose().is_empty())
            {
                return Ok(token);
            }
        }

        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;

        let account = self.repo.get(id)?;
        if !auth::expired(account.access_expires_at.as_deref()) {
            if let Some(token) = self
                .repo
                .secret(id, QoderSecret::JobToken)?
                .filter(|t| !t.expose().is_empty())
            {
                return Ok(token);
            }
        }

        self.refresh(&account).await?;
        match self.repo.secret(id, QoderSecret::JobToken)? {
            Some(token) if !token.expose().is_empty() => Ok(token),
            _ => {
                let _ =
                    self.repo
                        .record_failure(id, "没有 job token", Some(QoderStatus::NeedsLogin));
                Err(AppError::new(
                    ErrorCode::SecretMissing,
                    "这个 Qoder 账号没有可用的登录态。",
                )
                .with_hint("重新贴一次 Personal Access Token。"))
            }
        }
    }

    /// 发起浏览器免粘贴授权（支持国际版、国内版、团队版与千问办公）。
    pub fn start_login(&self, backend: QoderBackend, note: Option<String>) -> Result<LoginStart> {
        self.cancel_login();
        let (verifier, challenge) = auth::pkce_pair();
        let nonce = uuid::Uuid::new_v4().to_string();
        let machine_id = uuid::Uuid::new_v4().to_string();
        let mut url = reqwest::Url::parse(&format!(
            "{}/device/selectAccounts",
            protocol::web_base(backend)
        ))
        .map_err(|e| AppError::internal(format!("构造 Qoder 登录地址失败：{e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("challenge", &challenge)
                .append_pair("challenge_method", "S256")
                .append_pair("nonce", &nonce)
                .append_pair("machine_id", &machine_id)
                .append_pair("client_id", protocol::client_id(backend));
            if let Some(redir) = protocol::redirect_uri(backend) {
                qp.append_pair("redirect_uri", redir);
            }
        }
        let login_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        *self.pending_login.lock().unwrap_or_else(|e| e.into_inner()) = Some((
            login_id.clone(),
            PendingQoderLogin {
                backend,
                nonce,
                verifier,
                machine_id,
                note,
                cancelled,
            },
        ));
        Ok(LoginStart {
            login_id,
            authorize_url: url.to_string(),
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
    ) -> Result<QoderAccount> {
        let (backend, nonce, verifier, machine_id, note, cancelled) = {
            let guard = self.pending_login.lock().unwrap_or_else(|e| e.into_inner());
            let Some((id, p)) = guard.as_ref().filter(|(id, _)| id == login_id) else {
                return Err(AppError::new(ErrorCode::Cancelled, "授权已取消。"));
            };
            let _ = id;
            (
                p.backend,
                p.nonce.clone(),
                p.verifier.clone(),
                p.machine_id.clone(),
                p.note.clone(),
                p.cancelled.clone(),
            )
        };

        let started = Instant::now();
        let deadline = Duration::from_secs(600);
        let http = self.http_client();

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

            if let Ok(Some(dt)) = auth::poll_device_token(&http, backend, &nonce, &verifier).await {
                match auth::finalize_device_token(&http, backend, dt).await {
                    Ok((exchanged, pat_marker)) => {
                        if exchanged.user_id.trim().is_empty() {
                            let msg = "已完成网页授权，但未读取到账号 ID。".to_string();
                            emit(LoginState::Failed {
                                session_id: login_id.to_string(),
                                message: msg.clone(),
                                hint: None,
                            });
                            return Err(AppError::invalid(msg));
                        }
                        let up = self.repo.upsert(
                            &StoredPat {
                                backend,
                                pat: pat_marker,
                                user_id: exchanged.user_id,
                                email: exchanged.email,
                                name: exchanged.name,
                                machine_id,
                                job_token: exchanged.job_token,
                                job_refresh: exchanged.job_refresh,
                                expires_at: exchanged.expires_at,
                            },
                            note.as_deref(),
                        )?;
                        let acct = self
                            .refresh_usage(&up.account.id)
                            .await
                            .unwrap_or(up.account);
                        emit(LoginState::Succeeded {
                            session_id: login_id.to_string(),
                        });
                        return Ok(acct);
                    }
                    Err(msg) => {
                        emit(LoginState::Failed {
                            session_id: login_id.to_string(),
                            message: msg.clone(),
                            hint: None,
                        });
                        return Err(AppError::invalid(msg));
                    }
                }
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

    pub fn probe_local(&self) -> ClientProbe {
        let roots = qoder_cn_cache_roots();
        for root in &roots {
            let user_file = root.join("cache").join("user");
            if user_file.is_file() {
                return ClientProbe {
                    present: true,
                    path: user_file.display().to_string(),
                };
            }
        }
        let default_path = roots
            .into_iter()
            .next()
            .unwrap_or_else(|| {
                PathBuf::from("~/Library/Application Support/QoderCN/SharedClientCache")
            })
            .join("cache")
            .join("user");
        ClientProbe {
            present: false,
            path: default_path.display().to_string(),
        }
    }

    /// 读取本机 Qoder CN IDE（`QoderCN/SharedClientCache/cache/{id,user}`）留下的加密登录缓存。
    pub async fn import_local(&self, note: Option<&str>) -> Result<ImportReport> {
        let mut report = ImportReport {
            accounts: Vec::new(),
            created: 0,
            updated: 0,
            skipped: Vec::new(),
        };
        for root in qoder_cn_cache_roots() {
            let user_path = root.join("cache").join("user");
            if !user_path.is_file() {
                continue;
            }
            let id_path = {
                let p1 = root.join("cache").join("id");
                if p1.is_file() {
                    p1
                } else {
                    root.join("id")
                }
            };
            let Ok(raw_id) = std::fs::read_to_string(&id_path) else {
                continue;
            };
            let Ok(raw_b64) = std::fs::read_to_string(&user_path) else {
                continue;
            };
            match decode_lingma_cache(raw_id.trim(), raw_b64.trim()) {
                Ok((uid, name, email, access, refresh, exp_iso, machine_id)) => {
                    let marker = format!("devref:{refresh}");
                    match self.repo.upsert(
                        &StoredPat {
                            backend: QoderBackend::Cn,
                            pat: marker,
                            user_id: uid,
                            email,
                            name,
                            machine_id,
                            job_token: access,
                            job_refresh: refresh,
                            expires_at: exp_iso,
                        },
                        note,
                    ) {
                        Ok(Upserted { account, created }) => {
                            if created {
                                report.created += 1;
                            } else {
                                report.updated += 1;
                            }
                            let fresh = self.refresh_usage(&account.id).await.unwrap_or(account);
                            report.accounts.push(fresh);
                        }
                        Err(e) => report.skipped.push(e.message),
                    }
                }
                Err(msg) => report.skipped.push(msg),
            }
        }
        if report.accounts.is_empty() {
            return Err(AppError::invalid("未在本机找到已登录的 Qoder 客户端缓存。")
                .with_hint("可直接切到「授权登录」打开浏览器一键登录。"));
        }
        Ok(report)
    }

    async fn refresh(&self, account: &QoderAccount) -> Result<()> {
        let pat = self
            .repo
            .secret(&account.id, QoderSecret::Pat)?
            .filter(|s| !s.expose().is_empty())
            .ok_or_else(|| {
                let _ = self.repo.record_failure(
                    &account.id,
                    "登录态不在了",
                    Some(QoderStatus::NeedsLogin),
                );
                AppError::new(
                    ErrorCode::SecretMissing,
                    "这个 Qoder 账号的登录凭证不在了。",
                )
                .with_hint("请重新打开浏览器登录或贴入访问令牌。")
            })?;
        let http = self.http_client();
        let pat_str = pat.expose();
        let (exchanged, new_pat_str) =
            if pat_str.starts_with("jobref:") || pat_str.starts_with("devref:") {
                let jr = self
                    .repo
                    .secret(&account.id, QoderSecret::JobRefresh)?
                    .map(|s| s.expose().to_string());
                auth::refresh_browser_session(&http, account.backend, pat_str, jr.as_deref())
                    .await
                    .map_err(|message| {
                        let _ = self.repo.record_failure(
                            &account.id,
                            &message,
                            Some(QoderStatus::NeedsLogin),
                        );
                        AppError::invalid(message)
                    })?
            } else {
                let ex = auth::exchange_pat(&http, account.backend, pat_str)
                    .await
                    .map_err(|message| {
                        let _ = self.repo.record_failure(
                            &account.id,
                            &message,
                            Some(QoderStatus::NeedsLogin),
                        );
                        AppError::invalid(message)
                    })?;
                (ex, pat_str.to_string())
            };
        let machine_id = self.repo.identity_of(account).machine_id;
        self.repo.store_secrets(
            &account.id,
            &StoredPat {
                backend: account.backend,
                pat: new_pat_str,
                user_id: if exchanged.user_id.is_empty() {
                    account.user_id.clone().unwrap_or_default()
                } else {
                    exchanged.user_id
                },
                email: if exchanged.email.is_empty() {
                    account.email.clone().unwrap_or_default()
                } else {
                    exchanged.email
                },
                name: if exchanged.name.is_empty() {
                    account.display_name.clone().unwrap_or_default()
                } else {
                    exchanged.name
                },
                machine_id,
                job_token: exchanged.job_token,
                job_refresh: exchanged.job_refresh,
                expires_at: exchanged.expires_at,
            },
        )
    }
}

fn parse_lines(text: &str, default_backend: QoderBackend) -> Result<Vec<(QoderBackend, String)>> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (backend, token) = match line.split_once(char::is_whitespace) {
            Some((head, rest))
                if matches!(
                    head.to_ascii_lowercase().as_str(),
                    "cn" | "global" | "qoder-cn" | "team" | "qoder-team" | "qwenwork"
                ) =>
            {
                (QoderBackend::parse(head), rest.trim())
            }
            _ => (default_backend, line),
        };
        if token.chars().any(char::is_whitespace) || token.chars().count() < 8 {
            return Err(AppError::invalid("每一行应该是一把 PAT，不要夹空格。").with_hint(
                "国际版在 qoder.com/account/integrations 创建，国内版在 qoder.com.cn 的同一页。",
            ));
        }
        out.push((backend, token.to_string()));
    }
    if out.is_empty() {
        return Err(AppError::invalid("没有贴到 PAT。").with_hint(
            "国际版在 qoder.com/account/integrations 创建，国内版在 qoder.com.cn 的同一页。",
        ));
    }
    Ok(out)
}

fn qoder_cn_cache_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(v) = std::env::var("QODERCN_COSY_HOME") {
        if !v.trim().is_empty() {
            roots.push(PathBuf::from(v));
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let home = PathBuf::from(home);
        roots.push(home.join("Library/Application Support/QoderCN/SharedClientCache"));
        roots.push(home.join("AppData/Roaming/QoderCN/SharedClientCache"));
        roots.push(home.join(".config/QoderCN/SharedClientCache"));
        roots.push(home.join(".config/Qoder CN/SharedClientCache"));
        roots.push(home.join(".lingma"));
    }
    roots
}

#[allow(clippy::type_complexity)]
fn decode_lingma_cache(
    machine_id: &str,
    b64_cipher: &str,
) -> std::result::Result<(String, String, String, String, String, String, String), String> {
    use aes::Aes128;
    use base64::Engine;
    use cbc::cipher::{block_padding::Pkcs7, KeyIvInit};
    use cbc::Decryptor;
    use cipher::BlockDecryptMut;

    if machine_id.len() < 16 {
        return Err("Qoder 本机缓存 ID 长度不足。".into());
    }
    let key = &machine_id.as_bytes()[..16];
    let mut raw = base64::engine::general_purpose::STANDARD
        .decode(b64_cipher)
        .map_err(|_| "Qoder 本机缓存密文不是合法的 Base64。".to_string())?;
    let dec = Decryptor::<Aes128>::new_from_slices(key, key).map_err(|e| e.to_string())?;
    let plain = dec
        .decrypt_padded_mut::<Pkcs7>(&mut raw)
        .map_err(|_| "解密 Qoder 本机缓存失败。".to_string())?;
    let v: serde_json::Value =
        serde_json::from_slice(plain).map_err(|e| format!("解析 Qoder 缓存失败：{e}"))?;
    let str_of = |k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let uid = str_of("uid");
    let access = str_of("security_oauth_token");
    if uid.is_empty() || access.is_empty() {
        return Err("Qoder 本机缓存里没有有效登录状态。".into());
    }
    let refresh = str_of("refresh_token");
    let name = str_of("name");
    let email = str_of("email");
    let exp_ms = v
        .get("expire_time")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let exp_iso = if exp_ms > 1_000_000_000_000 {
        time::OffsetDateTime::from_unix_timestamp(exp_ms / 1000)
            .ok()
            .and_then(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    Ok((
        uid,
        name,
        email,
        access,
        refresh,
        exp_iso,
        machine_id.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;

    fn service() -> QoderService {
        QoderService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(MemorySecrets::new()),
        )
    }

    #[test]
    fn set_proxy_normalizes_and_clears_proxy_url() {
        let svc = service();
        svc.set_proxy(Some("  http://127.0.0.1:7890  ".into()));
        assert_eq!(
            svc.proxy_url.read().unwrap().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        svc.set_proxy(Some("   ".into()));
        assert!(svc.proxy_url.read().unwrap().is_none());
    }

    #[tokio::test]
    async fn credential_waits_on_per_account_lock_and_double_checks_expiry() {
        let svc = Arc::new(service());
        let up = svc
            .repo
            .upsert(
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u1".into(),
                    email: "u1@example.com".into(),
                    name: "u1".into(),
                    machine_id: "m1".into(),
                    job_token: "stale-job-token".into(),
                    job_refresh: "jr1".into(),
                    expires_at: "2020-01-01T00:00:00Z".into(),
                },
                None,
            )
            .unwrap();
        let id = up.account.id.clone();

        // 模拟前一个并发任务正持有账号刷新锁并刚刚把新票写回库：
        // 后一个任务拿到锁后双检发现已不过期，不应再去联网 exchange_pat。
        let lock = svc.refresh_lock(&id);
        let guard = lock.lock().await;
        let svc_waiter = Arc::clone(&svc);
        let id_waiter = id.clone();
        let waiter = tokio::spawn(async move { svc_waiter.credential(&id_waiter).await });
        tokio::task::yield_now().await;

        svc.repo
            .store_secrets(
                &id,
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u1".into(),
                    email: "u1@example.com".into(),
                    name: "u1".into(),
                    machine_id: "m1".into(),
                    job_token: "fresh-job-token".into(),
                    job_refresh: "jr2".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
            )
            .unwrap();
        drop(guard);

        let token = waiter.await.unwrap().unwrap();
        assert_eq!(token.expose(), "fresh-job-token");
    }
}
