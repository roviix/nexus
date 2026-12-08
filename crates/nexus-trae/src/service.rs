//! Trae 账号存储、浏览器回环登录、本机客户端导入、自动续期、额度查询与每日签到。

use crate::protocol::{
    build_client_shape_headers, build_ide_headers, build_ug_headers, catalog_for_backend,
    decode_local_client_auth, generate_device_keypair, is_saas_jwt, jwt_exp_epoch,
    parse_batch_models, parse_domestic_credits, parse_global_dollars, random_digits, random_hex,
    sign_device_proof, ug_device_15, TraeBackend, TraeCheckinSnapshot, TraeUsageSnapshot, BRAND,
    CLIENT_ID, FUNCTIONS, SOLO_CLIENT_ID,
};
use nexus_core::{now_iso, AppError, ErrorCode, Result, Secret, TraeAccountId};
use nexus_store::{trae_secret, Db, SecretStore, SqlExt, TraeSecret};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraeStatus {
    Active,
    AuthFailed,
    Disabled,
}

impl TraeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TraeStatus::Active => "active",
            TraeStatus::AuthFailed => "auth_failed",
            TraeStatus::Disabled => "disabled",
        }
    }

    pub fn from_db(s: &str, enabled: bool) -> Self {
        if !enabled {
            return TraeStatus::Disabled;
        }
        match s {
            "auth_failed" => TraeStatus::AuthFailed,
            "disabled" => TraeStatus::Disabled,
            _ => TraeStatus::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraeAccount {
    pub id: TraeAccountId,
    pub label: String,
    pub backend: TraeBackend,
    pub endpoint: String,
    pub auth_host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enterprise_host: Option<String>,
    pub client_id: String,
    pub device_id: String,
    pub machine_id: String,
    pub status: TraeStatus,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub has_refresh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TraeUsageSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkin: Option<TraeCheckinSnapshot>,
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
pub struct TraeLoginSession {
    pub session_id: String,
    pub backend: TraeBackend,
    pub enterprise: bool,
    pub auth_url: String,
    pub callback_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TraeLoginPollStatus {
    Pending,
    Complete { account: Box<TraeAccount> },
    Failed { message: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraeImportReport {
    pub scanned_paths: Vec<String>,
    pub imported: Vec<TraeAccount>,
}

struct PendingTraeLogin {
    backend: TraeBackend,
    enterprise: bool,
    device_id: String,
    machine_id: String,
    outcome: Option<std::result::Result<String, String>>,
    created_at_epoch: i64,
}

fn build_trae_http_client(proxy_url: Option<&str>) -> reqwest::Client {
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

pub struct TraeService {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    logins: Arc<Mutex<HashMap<String, PendingTraeLogin>>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    host_override: Option<String>,
}

impl TraeService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            http: RwLock::new(build_trae_http_client(None)),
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
            build_trae_http_client(clean.as_deref());
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[cfg(test)]
    pub fn with_test_host(db: Arc<Db>, secrets: Arc<dyn SecretStore>, base_url: String) -> Self {
        let mut s = Self::new(db, secrets);
        s.host_override = Some(base_url);
        s
    }

    fn effective_url(&self, base: &str, path: &str) -> String {
        let root = self
            .host_override
            .as_deref()
            .unwrap_or(base)
            .trim_end_matches('/');
        format!("{root}{path}")
    }

    fn account_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.refresh_locks.lock().unwrap();
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn list(&self) -> Result<Vec<TraeAccount>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_ref, backend, endpoint, auth_host, uid, screen_name, region,
                        enterprise_host, client_id, device_id, machine_id, status, enabled, note,
                        has_refresh, access_expires_at, usage_json, models_json, checkin_json,
                        last_checked_at, last_error, created_at, updated_at
                 FROM trae_accounts
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], row_to_account)?;
            rows.collect()
        })
    }

    pub fn get(&self, id: &str) -> Result<TraeAccount> {
        self.db
            .read(|conn| {
                conn.query_row(
                    "SELECT id, account_ref, backend, endpoint, auth_host, uid, screen_name, region,
                            enterprise_host, client_id, device_id, machine_id, status, enabled, note,
                            has_refresh, access_expires_at, usage_json, models_json, checkin_json,
                            last_checked_at, last_error, created_at, updated_at
                     FROM trae_accounts WHERE id = ?1",
                    [id],
                    row_to_account,
                )
                .optional()
            })?
            .ok_or_else(|| AppError::new(ErrorCode::AccountNotFound, format!("找不到 Trae 账号：{id}")))
    }

    pub fn find_by_label_or_id(&self, needle: &str) -> Option<TraeAccount> {
        let needle = needle.trim();
        if needle.is_empty() {
            return None;
        }
        let all = self.list().ok()?;
        all.into_iter().find(|a| {
            a.id.as_str().eq_ignore_ascii_case(needle)
                || a.label.eq_ignore_ascii_case(needle)
                || a.uid
                    .as_deref()
                    .map(|u| u.eq_ignore_ascii_case(needle))
                    .unwrap_or(false)
        })
    }

    /// 启动本机回环授权页监听，返回浏览器打开地址；既支持回环自动捕获，也支持用户手动粘贴回调地址。
    pub async fn start_browser_login(
        &self,
        backend: TraeBackend,
        enterprise: bool,
    ) -> Result<TraeLoginSession> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| AppError::internal(format!("绑定本机授权回调端口失败：{e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| AppError::internal(format!("读取回调端口失败：{e}")))?
            .port();
        let callback_url = format!("http://127.0.0.1:{port}/authorize");
        let device_id = random_digits(match backend {
            TraeBackend::Domestic => 16,
            TraeBackend::Global => 19,
        });
        let machine_id = random_hex(16);
        let trace_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();

        let base_web = if enterprise {
            backend.console_host()
        } else {
            backend.web_host()
        };
        let query = [
            ("login_version", "1"),
            ("auth_from", "solo"),
            ("login_channel", "native_ide"),
            ("plugin_version", backend.plugin_version()),
            ("auth_type", "local"),
            ("client_id", CLIENT_ID),
            ("redirect", "0"),
            ("login_trace_id", &trace_id),
            ("auth_callback_url", &callback_url),
            ("machine_id", &machine_id),
            ("device_id", &device_id),
            ("x_device_id", &device_id),
            ("x_machine_id", &machine_id),
            ("x_device_brand", BRAND),
            ("x_device_type", "windows"),
            ("x_os_version", "Windows 10 Pro"),
            ("x_env", ""),
            ("x_app_version", backend.ide_version()),
            ("x_app_type", "stable"),
            ("hide_saas_login", "false"),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}", url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
        let auth_url = format!("{base_web}/authorization?{query}");

        {
            let now_epoch = OffsetDateTime::now_utc().unix_timestamp();
            let mut map = self.logins.lock().unwrap();
            map.retain(|_, v| now_epoch - v.created_at_epoch < 660);
            map.insert(
                session_id.clone(),
                PendingTraeLogin {
                    backend,
                    enterprise,
                    device_id: device_id.clone(),
                    machine_id: machine_id.clone(),
                    outcome: None,
                    created_at_epoch: now_epoch,
                },
            );
        }

        let logins_ref = self.logins.clone();
        let sid_clone = session_id.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
            loop {
                let accept = tokio::time::timeout_at(deadline, listener.accept()).await;
                let Ok(Ok((mut stream, _))) = accept else {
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
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");

                if method.eq_ignore_ascii_case("OPTIONS") {
                    let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nContent-Length: 0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    continue;
                }
                if !target.starts_with("/authorize") {
                    let resp = "HTTP/1.1 404 Not Found\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    continue;
                }

                let full_cb = format!("http://127.0.0.1:{port}{target}");
                let has_token = target.contains("userJwt=") || target.contains("refreshToken=");
                if has_token {
                    if let Some(entry) = logins_ref.lock().unwrap().get_mut(&sid_clone) {
                        entry.outcome = Some(Ok(full_cb));
                    }
                    let html = callback_html(
                        true,
                        "Trae 登录成功",
                        "已收到授权信息，请切回应用查看账号状态，当前页面可以关闭。",
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    break;
                } else {
                    let html = callback_html(
                        false,
                        "未收到授权令牌",
                        "网页未附带登录凭证，请回到应用重新发起登录。",
                    );
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nAccess-Control-Allow-Origin: *\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });

        Ok(TraeLoginSession {
            session_id,
            backend,
            enterprise,
            auth_url,
            callback_url,
        })
    }

    pub async fn poll_browser_login(
        &self,
        session_id: &str,
        note: Option<String>,
    ) -> Result<TraeLoginPollStatus> {
        let snapshot = {
            let map = self.logins.lock().unwrap();
            let Some(p) = map.get(session_id) else {
                return Err(AppError::invalid(
                    "登录会话不存在或已结束，请重新点击浏览器登录。",
                ));
            };
            (
                p.backend,
                p.enterprise,
                p.device_id.clone(),
                p.machine_id.clone(),
                p.outcome.clone(),
            )
        };
        let (backend, enterprise, device_id, machine_id, outcome) = snapshot;
        match outcome {
            None => Ok(TraeLoginPollStatus::Pending),
            Some(Err(msg)) => {
                self.logins.lock().unwrap().remove(session_id);
                Ok(TraeLoginPollStatus::Failed { message: msg })
            }
            Some(Ok(cb_url)) => {
                self.logins.lock().unwrap().remove(session_id);
                let acct = self
                    .finish_callback_url(
                        &cb_url,
                        backend,
                        enterprise,
                        &device_id,
                        &machine_id,
                        note,
                    )
                    .await?;
                Ok(TraeLoginPollStatus::Complete {
                    account: Box::new(acct),
                })
            }
        }
    }

    pub async fn complete_login_url(
        &self,
        session_id: Option<&str>,
        callback_url: &str,
        backend_hint: TraeBackend,
        enterprise: bool,
        note: Option<String>,
    ) -> Result<TraeAccount> {
        let (backend, ent, device_id, machine_id) = if let Some(sid) = session_id {
            if let Some(p) = self.logins.lock().unwrap().remove(sid) {
                (p.backend, p.enterprise, p.device_id, p.machine_id)
            } else {
                (
                    backend_hint,
                    enterprise,
                    random_digits(if backend_hint == TraeBackend::Domestic {
                        16
                    } else {
                        19
                    }),
                    random_hex(16),
                )
            }
        } else {
            (
                backend_hint,
                enterprise,
                random_digits(if backend_hint == TraeBackend::Domestic {
                    16
                } else {
                    19
                }),
                random_hex(16),
            )
        };
        self.finish_callback_url(callback_url, backend, ent, &device_id, &machine_id, note)
            .await
    }

    async fn finish_callback_url(
        &self,
        callback_url: &str,
        backend: TraeBackend,
        enterprise: bool,
        device_id: &str,
        machine_id: &str,
        note: Option<String>,
    ) -> Result<TraeAccount> {
        let q = parse_query_map(callback_url);
        if let Some(err) = q.get("error").filter(|s| !s.is_empty()) {
            let desc = q
                .get("error_description")
                .cloned()
                .unwrap_or_else(|| err.clone());
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                format!("Trae 授权失败：{desc}"),
            ));
        }

        let user_jwt: Value = q
            .get("userJwt")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let user_info: Value = q
            .get("userInfo")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);

        let mut token = user_jwt
            .get("Token")
            .or_else(|| user_jwt.get("token"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut refresh = user_jwt
            .get("RefreshToken")
            .or_else(|| user_jwt.get("refreshToken"))
            .and_then(Value::as_str)
            .or_else(|| q.get("refreshToken").map(String::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        let client_id = user_jwt
            .get("ClientID")
            .or_else(|| user_jwt.get("clientId"))
            .and_then(Value::as_str)
            .or_else(|| q.get("clientId").map(String::as_str))
            .unwrap_or(CLIENT_ID)
            .to_string();

        let mut uid = user_info
            .get("UserID")
            .or_else(|| user_info.get("userId"))
            .and_then(val_to_string)
            .or_else(|| q.get("userId").cloned());
        let mut screen_name = user_info
            .get("ScreenName")
            .or_else(|| user_info.get("screenName"))
            .and_then(val_to_string);
        let mut region = user_info
            .get("region")
            .or_else(|| user_info.get("aiRegion"))
            .or_else(|| user_info.get("Region"))
            .and_then(val_to_string);
        let auth_host = q
            .get("authHost")
            .or_else(|| q.get("auth_host"))
            .cloned()
            .or_else(|| user_info.get("AuthHost").and_then(val_to_string))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| backend.default_auth_host().to_string());

        let enterprise_host = q
            .get("host")
            .cloned()
            .or_else(|| user_info.get("Host").and_then(val_to_string))
            .or_else(|| {
                if enterprise {
                    Some(backend.console_host().to_string())
                } else {
                    None
                }
            })
            .filter(|s| !s.trim().is_empty());

        if token.is_empty() && !refresh.is_empty() {
            let ex = self
                .exchange_refresh_token(backend, &auth_host, &client_id, &refresh)
                .await?;
            token = ex.token;
            if !ex.refresh.is_empty() {
                refresh = ex.refresh;
            }
            if uid.is_none() {
                uid = ex.uid;
            }
            if screen_name.is_none() {
                screen_name = ex.screen_name;
            }
            if region.is_none() {
                region = ex.region;
            }
        }
        if token.is_empty() {
            return Err(AppError::invalid(
                "回调链接里没有包含有效的 Trae 登录令牌。",
            ));
        }

        let keypair = generate_device_keypair();
        // 国内版优先做一次设备绑定换票，让每日签到和对话一致绑定在该设备密钥上
        if backend == TraeBackend::Domestic && !refresh.is_empty() {
            if let Some((ref pub_pem, ref priv_b64)) = keypair {
                if let Ok((btok, bref)) = self
                    .bound_exchange_domestic(
                        &auth_host, &token, &refresh, device_id, machine_id, pub_pem, priv_b64,
                    )
                    .await
                {
                    token = btok;
                    if !bref.is_empty() {
                        refresh = bref;
                    }
                }
            }
        }

        let final_ent_host = enterprise_host.or_else(|| {
            if is_saas_jwt(&token) {
                Some(backend.console_host().to_string())
            } else {
                None
            }
        });
        let endpoint = backend.default_api_endpoint(region.as_deref(), final_ent_host.as_deref());

        let acct = self.upsert_account_record(
            backend,
            &endpoint,
            &auth_host,
            uid,
            screen_name,
            region,
            final_ent_host,
            &client_id,
            device_id,
            machine_id,
            &token,
            (!refresh.is_empty()).then_some(refresh.as_str()),
            keypair.as_ref().map(|(p, _)| p.as_str()),
            keypair.as_ref().map(|(_, k)| k.as_str()),
            note,
        )?;
        let _ = self.refresh_quota(acct.id.as_str()).await;
        self.get(acct.id.as_str())
    }

    /// 扫描本机已安装的 Trae / Trae CN / TRAE SOLO CN 客户端 `storage.json`，一键导入登录态。
    pub async fn scan_local_sessions(&self) -> Result<TraeImportReport> {
        let candidates = local_trae_storage_paths();
        let mut scanned_paths = Vec::new();
        let mut imported = Vec::new();

        for (backend, path) in candidates {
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
            let device_id = obj
                .keys()
                .find_map(|k| k.strip_prefix("iCubeAuthInfo://icube-dc:"))
                .filter(|d| d.len() >= 8 && d.chars().all(|c| c.is_ascii_digit()))
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    random_digits(if backend == TraeBackend::Domestic {
                        16
                    } else {
                        19
                    })
                });
            let Some(raw_auth) = obj
                .get("iCubeAuthInfo://icube.cloudide")
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(envelope) = decode_local_client_auth(raw_auth) else {
                continue;
            };
            let Some(token) = envelope
                .get("token")
                .or_else(|| envelope.get("Token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let refresh = envelope
                .get("refreshToken")
                .or_else(|| envelope.get("RefreshToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let uid = envelope
                .get("userId")
                .or_else(|| envelope.get("UserID"))
                .and_then(val_to_string);
            let screen_name = envelope
                .get("account")
                .and_then(|a| a.get("username").or_else(|| a.get("screenName")))
                .and_then(val_to_string)
                .or_else(|| envelope.get("screenName").and_then(val_to_string));
            let region = envelope
                .get("region")
                .or_else(|| envelope.get("aiRegion"))
                .and_then(val_to_string);
            let ent_host = envelope.get("host").and_then(val_to_string).or_else(|| {
                if is_saas_jwt(token) {
                    Some(backend.console_host().to_string())
                } else {
                    None
                }
            });
            let endpoint = backend.default_api_endpoint(region.as_deref(), ent_host.as_deref());
            let machine_id = obj
                .get("telemetry.machineId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| random_hex(16));
            let keypair = generate_device_keypair();
            if let Ok(acct) = self.upsert_account_record(
                backend,
                &endpoint,
                backend.default_auth_host(),
                uid,
                screen_name,
                region,
                ent_host,
                CLIENT_ID,
                &device_id,
                &machine_id,
                token,
                refresh,
                keypair.as_ref().map(|(p, _)| p.as_str()),
                keypair.as_ref().map(|(_, k)| k.as_str()),
                None,
            ) {
                let _ = self.refresh_quota(acct.id.as_str()).await;
                if let Ok(updated) = self.get(acct.id.as_str()) {
                    imported.push(updated);
                } else {
                    imported.push(acct);
                }
            }
        }

        Ok(TraeImportReport {
            scanned_paths,
            imported,
        })
    }

    pub async fn import_json(
        &self,
        raw: &str,
        backend_hint: Option<TraeBackend>,
        note: Option<String>,
    ) -> Result<TraeAccount> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::invalid(
                "请粘贴 Trae 回调链接、Cloud-IDE-JWT 令牌或导出的 JSON。",
            ));
        }
        let default_backend = backend_hint.unwrap_or(TraeBackend::Domestic);

        if trimmed.contains("authorize?")
            || trimmed.contains("userJwt=")
            || trimmed.contains("refreshToken=")
        {
            let auto_backend = if trimmed.contains("trae.ai") {
                TraeBackend::Global
            } else {
                default_backend
            };
            let is_ent = trimmed.contains("console.enterprise.trae");
            return self
                .complete_login_url(None, trimmed, auto_backend, is_ent, note)
                .await;
        }

        if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| AppError::invalid(format!("JSON 解析失败：{e}")))?;
            let creds = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
            let backend = v
                .get("backend")
                .or_else(|| v.get("site"))
                .or_else(|| creds.get("backend"))
                .and_then(Value::as_str)
                .map(TraeBackend::from_raw)
                .unwrap_or(default_backend);
            let token = creds
                .get("accessToken")
                .or_else(|| creds.get("access_token"))
                .or_else(|| creds.get("access"))
                .or_else(|| creds.get("token"))
                .or_else(|| v.get("accessToken"))
                .or_else(|| v.get("access_token"))
                .or_else(|| v.get("access"))
                .or_else(|| v.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let refresh = creds
                .get("refreshToken")
                .or_else(|| creds.get("refresh_token"))
                .or_else(|| creds.get("refresh"))
                .or_else(|| v.get("refreshToken"))
                .or_else(|| v.get("refresh_token"))
                .or_else(|| v.get("refresh"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if token.is_empty() && refresh.is_none() {
                return Err(AppError::invalid("JSON 中未找到 token 或 refreshToken。"));
            }
            let auth_host = v
                .get("authHost")
                .or_else(|| v.get("auth_host"))
                .or_else(|| creds.get("authHost"))
                .or_else(|| creds.get("auth_host"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| backend.default_auth_host());
            let mut final_token = token.to_string();
            let mut final_refresh = refresh.map(ToString::to_string);
            let mut uid = v
                .get("uid")
                .or_else(|| v.get("userId"))
                .and_then(val_to_string);
            let mut screen_name = v
                .get("screenName")
                .or_else(|| v.get("name"))
                .or_else(|| v.get("accountId"))
                .and_then(val_to_string);
            let mut region = v.get("region").and_then(val_to_string);

            if final_token.is_empty() {
                if let Some(ref rt) = final_refresh {
                    let ex = self
                        .exchange_refresh_token(backend, auth_host, CLIENT_ID, rt)
                        .await?;
                    final_token = ex.token;
                    if !ex.refresh.is_empty() {
                        final_refresh = Some(ex.refresh);
                    }
                    if uid.is_none() {
                        uid = ex.uid;
                    }
                    if screen_name.is_none() {
                        screen_name = ex.screen_name;
                    }
                    if region.is_none() {
                        region = ex.region;
                    }
                }
            }
            let ent_host = v
                .get("enterpriseHost")
                .or_else(|| v.get("host"))
                .and_then(val_to_string)
                .or_else(|| {
                    if is_saas_jwt(&final_token) {
                        Some(backend.console_host().to_string())
                    } else {
                        None
                    }
                });
            let endpoint = v
                .get("endpoint")
                .or_else(|| v.get("api"))
                .and_then(val_to_string)
                .unwrap_or_else(|| {
                    backend.default_api_endpoint(region.as_deref(), ent_host.as_deref())
                });
            let device_id = v
                .get("deviceId")
                .and_then(val_to_string)
                .unwrap_or_else(|| {
                    random_digits(if backend == TraeBackend::Domestic {
                        16
                    } else {
                        19
                    })
                });
            let machine_id = v
                .get("machineId")
                .and_then(val_to_string)
                .unwrap_or_else(|| random_hex(16));
            let keypair = generate_device_keypair();
            let acct = self.upsert_account_record(
                backend,
                &endpoint,
                auth_host,
                uid,
                screen_name,
                region,
                ent_host,
                CLIENT_ID,
                &device_id,
                &machine_id,
                &final_token,
                final_refresh.as_deref(),
                keypair.as_ref().map(|(p, _)| p.as_str()),
                keypair.as_ref().map(|(_, k)| k.as_str()),
                note,
            )?;
            let _ = self.refresh_quota(acct.id.as_str()).await;
            return self.get(acct.id.as_str());
        }

        // 裸 JWT 令牌粘贴
        let clean_tok = trimmed
            .strip_prefix("Cloud-IDE-JWT ")
            .or_else(|| trimmed.strip_prefix("Bearer "))
            .unwrap_or(trimmed)
            .trim();
        let ent_host = is_saas_jwt(clean_tok).then(|| default_backend.console_host().to_string());
        let endpoint = default_backend.default_api_endpoint(None, ent_host.as_deref());
        let device_id = random_digits(if default_backend == TraeBackend::Domestic {
            16
        } else {
            19
        });
        let machine_id = random_hex(16);
        let keypair = generate_device_keypair();
        let acct = self.upsert_account_record(
            default_backend,
            &endpoint,
            default_backend.default_auth_host(),
            None,
            None,
            None,
            ent_host,
            CLIENT_ID,
            &device_id,
            &machine_id,
            clean_tok,
            None,
            keypair.as_ref().map(|(p, _)| p.as_str()),
            keypair.as_ref().map(|(_, k)| k.as_str()),
            note,
        )?;
        let _ = self.refresh_quota(acct.id.as_str()).await;
        self.get(acct.id.as_str())
    }

    pub fn export_json(&self, id: &str) -> Result<String> {
        let acct = self.get(id)?;
        let access = self
            .secrets
            .get(&trae_secret(&acct.id, TraeSecret::Access))?
            .map(|s| s.expose().to_string())
            .unwrap_or_default();
        let refresh = self
            .secrets
            .get(&trae_secret(&acct.id, TraeSecret::Refresh))?
            .map(|s| s.expose().to_string());
        let payload = serde_json::json!({
            "platform": "trae",
            "backend": acct.backend.as_str(),
            "endpoint": acct.endpoint,
            "authHost": acct.auth_host,
            "uid": acct.uid,
            "screenName": acct.screen_name,
            "region": acct.region,
            "enterpriseHost": acct.enterprise_host,
            "deviceId": acct.device_id,
            "machineId": acct.machine_id,
            "accessToken": access,
            "refreshToken": refresh,
            "note": acct.note,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|e| AppError::internal(format!("序列化 Trae 导出数据失败：{e}")))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_account_record(
        &self,
        backend: TraeBackend,
        endpoint: &str,
        auth_host: &str,
        uid: Option<String>,
        screen_name: Option<String>,
        region: Option<String>,
        enterprise_host: Option<String>,
        client_id: &str,
        device_id: &str,
        machine_id: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        device_public_key: Option<&str>,
        device_private_key: Option<&str>,
        note: Option<String>,
    ) -> Result<TraeAccount> {
        let now = now_iso();
        let account_ref = build_account_ref(
            backend,
            uid.as_deref(),
            screen_name.as_deref(),
            access_token,
        );
        let existing_id: Option<String> = self.db.read(|conn| {
            conn.query_row(
                "SELECT id FROM trae_accounts WHERE account_ref = ?1",
                [&account_ref],
                |r| r.get(0),
            )
            .optional()
        })?;
        let id = existing_id.map(TraeAccountId::from_raw).unwrap_or_default();
        let exp_iso = jwt_exp_epoch(access_token).and_then(|secs| {
            OffsetDateTime::from_unix_timestamp(secs)
                .ok()
                .and_then(|t| t.format(&Rfc3339).ok())
        });
        let has_refresh = refresh_token.is_some_and(|s| !s.trim().is_empty());
        let default_models = serde_json::to_string(&catalog_for_backend(backend)).ok();

        self.db.tx(|tx| {
            tx.execute(
                "INSERT INTO trae_accounts (
                    id, account_ref, backend, endpoint, auth_host, uid, screen_name, region,
                    enterprise_host, client_id, device_id, machine_id, device_public_key,
                    status, enabled, note, has_refresh, access_expires_at, models_json,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                           'active', 1, ?14, ?15, ?16, ?17, ?18, ?18)
                 ON CONFLICT(account_ref) DO UPDATE SET
                    endpoint = excluded.endpoint,
                    auth_host = excluded.auth_host,
                    uid = COALESCE(excluded.uid, trae_accounts.uid),
                    screen_name = COALESCE(excluded.screen_name, trae_accounts.screen_name),
                    region = COALESCE(excluded.region, trae_accounts.region),
                    enterprise_host = COALESCE(excluded.enterprise_host, trae_accounts.enterprise_host),
                    device_public_key = COALESCE(excluded.device_public_key, trae_accounts.device_public_key),
                    status = 'active',
                    note = COALESCE(excluded.note, trae_accounts.note),
                    has_refresh = CASE WHEN excluded.has_refresh = 1 THEN 1 ELSE trae_accounts.has_refresh END,
                    access_expires_at = COALESCE(excluded.access_expires_at, trae_accounts.access_expires_at),
                    last_error = NULL,
                    updated_at = excluded.updated_at",
                params![
                    id.as_str(),
                    account_ref,
                    backend.as_str(),
                    endpoint,
                    auth_host,
                    uid,
                    screen_name,
                    region,
                    enterprise_host,
                    client_id,
                    device_id,
                    machine_id,
                    device_public_key,
                    note,
                    i32::from(has_refresh),
                    exp_iso,
                    default_models,
                    now,
                ],
            )
            .sql()?;
            Ok(())
        })?;

        self.secrets.set(
            &trae_secret(&id, TraeSecret::Access),
            &Secret::new(access_token),
        )?;
        if let Some(rt) = refresh_token.filter(|s| !s.trim().is_empty()) {
            self.secrets
                .set(&trae_secret(&id, TraeSecret::Refresh), &Secret::new(rt))?;
        }
        if let Some(pk) = device_private_key.filter(|s| !s.trim().is_empty()) {
            self.secrets
                .set(&trae_secret(&id, TraeSecret::DeviceKey), &Secret::new(pk))?;
        }
        self.get(id.as_str())
    }

    async fn exchange_refresh_token(
        &self,
        backend: TraeBackend,
        auth_host: &str,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<ExchangedToken> {
        let url = self.effective_url(auth_host, "/cloudide/api/v3/trae/oauth/ExchangeToken");
        let resp = self
            .http_client()
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({
                "ClientID": if client_id.is_empty() { CLIENT_ID } else { client_id },
                "RefreshToken": refresh_token,
                "ClientSecret": "-",
                "UserID": "",
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("续期 Trae 令牌失败：{e}")))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Trae 续期响应失败：{e}")))?;
        let r = body
            .get("Result")
            .or_else(|| body.get("result"))
            .unwrap_or(&body);
        if let Some(token) = r
            .get("Token")
            .or_else(|| r.get("token"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let info = r
                .get("UserInfo")
                .or_else(|| r.get("userInfo"))
                .cloned()
                .unwrap_or(Value::Null);
            let info_obj = if let Some(s) = info.as_str() {
                serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
            } else {
                info
            };
            return Ok(ExchangedToken {
                token: token.to_string(),
                refresh: r
                    .get("RefreshToken")
                    .or_else(|| r.get("refreshToken"))
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token)
                    .to_string(),
                uid: info_obj
                    .get("UserID")
                    .or_else(|| info_obj.get("userId"))
                    .and_then(val_to_string),
                screen_name: info_obj
                    .get("ScreenName")
                    .or_else(|| info_obj.get("screenName"))
                    .and_then(val_to_string),
                region: info_obj
                    .get("region")
                    .or_else(|| info_obj.get("aiRegion"))
                    .and_then(val_to_string),
            });
        }

        let msg = body
            .get("ResponseMetadata")
            .and_then(|m| m.get("Error"))
            .and_then(|e| e.get("Message"))
            .or_else(|| body.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("刷新令牌已被吊销或过期");
        if matches!(status.as_u16(), 400 | 401 | 403) {
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                format!("Trae {}登录已过期（{msg}），请重新登录。", backend.label()),
            ));
        }
        Err(AppError::new(
            ErrorCode::Upstream,
            format!("Trae 续期失败（HTTP {}）：{msg}", status.as_u16()),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn bound_exchange_domestic(
        &self,
        auth_host: &str,
        current_jwt: &str,
        refresh_token: &str,
        device_id: &str,
        machine_id: &str,
        pub_pem: &str,
        priv_b64: &str,
    ) -> Result<(String, String)> {
        let path = "/trae/api/v3/oauth/ExchangeToken";
        let now_secs = OffsetDateTime::now_utc().unix_timestamp();
        let nonce = random_hex(16);
        let Some(proof) = sign_device_proof(
            path,
            SOLO_CLIENT_ID,
            refresh_token,
            priv_b64,
            now_secs,
            &nonce,
        ) else {
            return Err(AppError::internal("设备签名失败。"));
        };
        let url = self.effective_url(auth_host, path);
        let mut req = self
            .http_client()
            .post(&url)
            .header("Content-Type", "application/json");
        if !current_jwt.is_empty() {
            req = req.header("Authorization", format!("Cloud-IDE-JWT {current_jwt}"));
        }
        let resp = req
            .json(&serde_json::json!({
                "ClientID": SOLO_CLIENT_ID,
                "ClientSecret": "",
                "RefreshToken": refresh_token,
                "DeviceInfo": {
                    "DeviceID": device_id,
                    "MachineID": machine_id,
                    "PlatformCode": "SOLO_PC",
                    "DeviceType": "PC",
                    "DeviceName": "",
                    "DeviceModel": "",
                    "ClientVersion": "0.1.64",
                    "DevicePublicKey": pub_pem,
                    "DeviceBrand": BRAND,
                    "DeviceCPU": "AMD",
                    "OSInfo": "Windows",
                    "OSVersion": "10.0.22631",
                },
                "DeviceProof": proof,
                "IDEVersion": "0.1.64",
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("设备续期请求失败：{e}")))?;
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("设备续期解析失败：{e}")))?;
        let r = body
            .get("Result")
            .or_else(|| body.get("result"))
            .unwrap_or(&body);
        let tok = r
            .get("Token")
            .or_else(|| r.get("token"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::internal("设备续期未返回 Token"))?;
        let next_rt = r
            .get("RefreshToken")
            .or_else(|| r.get("refreshToken"))
            .and_then(Value::as_str)
            .unwrap_or(refresh_token);
        Ok((tok.to_string(), next_rt.to_string()))
    }

    pub async fn fresh_access_token(&self, id: &str) -> Result<String> {
        let lock = self.account_lock(id);
        let _guard = lock.lock().await;

        let acct = self.get(id)?;
        let current = self
            .secrets
            .get(&trae_secret(&acct.id, TraeSecret::Access))?
            .map(|s| s.expose().to_string())
            .unwrap_or_default();

        let needs_refresh = if current.is_empty() {
            true
        } else if let Some(ref exp_str) = acct.access_expires_at {
            OffsetDateTime::parse(exp_str, &Rfc3339)
                .map(|dt| dt.unix_timestamp() - OffsetDateTime::now_utc().unix_timestamp() <= 180)
                .unwrap_or(false)
        } else {
            false
        };

        if !needs_refresh {
            return Ok(current);
        }

        let Some(refresh_sec) = self
            .secrets
            .get(&trae_secret(&acct.id, TraeSecret::Refresh))?
        else {
            if !current.is_empty() {
                return Ok(current);
            }
            return Err(AppError::new(
                ErrorCode::Unauthorized,
                "Trae 令牌已过期且没有刷新凭证，请重新登录。",
            ));
        };
        let rt = refresh_sec.expose();

        let pub_key: Option<String> = self.db.read(|conn| {
            conn.query_row(
                "SELECT device_public_key FROM trae_accounts WHERE id = ?1",
                [acct.id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map(|o| o.flatten())
        })?;
        let priv_key = self
            .secrets
            .get(&trae_secret(&acct.id, TraeSecret::DeviceKey))?
            .map(|s| s.expose().to_string());

        let mut renewed_pair: Option<(String, String)> = None;
        if acct.backend == TraeBackend::Domestic {
            if let (Some(ref pub_pem), Some(ref priv_b64)) = (pub_key, priv_key) {
                if let Ok(pair) = self
                    .bound_exchange_domestic(
                        &acct.auth_host,
                        &current,
                        rt,
                        &acct.device_id,
                        &acct.machine_id,
                        pub_pem,
                        priv_b64,
                    )
                    .await
                {
                    renewed_pair = Some(pair);
                }
            }
        }

        let (new_tok, new_rt) = match renewed_pair {
            Some(p) => p,
            None => match self
                .exchange_refresh_token(acct.backend, &acct.auth_host, &acct.client_id, rt)
                .await
            {
                Ok(ex) => (ex.token, ex.refresh),
                Err(err) => {
                    if err.code == ErrorCode::Unauthorized {
                        let _ = self.mark_auth_failed(acct.id.as_str(), &err.message);
                    }
                    return Err(err);
                }
            },
        };

        self.secrets.set(
            &trae_secret(&acct.id, TraeSecret::Access),
            &Secret::new(&new_tok),
        )?;
        if !new_rt.is_empty() {
            self.secrets.set(
                &trae_secret(&acct.id, TraeSecret::Refresh),
                &Secret::new(&new_rt),
            )?;
        }
        let exp_iso = jwt_exp_epoch(&new_tok).and_then(|secs| {
            OffsetDateTime::from_unix_timestamp(secs)
                .ok()
                .and_then(|t| t.format(&Rfc3339).ok())
        });
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE trae_accounts
                 SET access_expires_at = COALESCE(?1, access_expires_at),
                     status = CASE WHEN enabled = 1 THEN 'active' ELSE 'disabled' END,
                     last_error = NULL,
                     updated_at = ?2
                 WHERE id = ?3",
                params![exp_iso, now, acct.id.as_str()],
            )
        })?;
        Ok(new_tok)
    }

    pub async fn refresh_quota(&self, id: &str) -> Result<TraeAccount> {
        let token = self.fresh_access_token(id).await?;
        let acct = self.get(id)?;
        let uid = acct.uid.as_deref().unwrap_or("");
        let headers = build_ide_headers(&token, uid, &acct.device_id, &acct.machine_id);

        let (pay_base, pay_path, pay_body) = match acct.backend {
            TraeBackend::Domestic => (
                acct.auth_host.as_str(),
                "/trae/api/v2/pay/ide_user_ent_usage",
                serde_json::json!({ "require_usage": true, "req_source": 0 }),
            ),
            TraeBackend::Global => (
                acct.backend
                    .pay_host(acct.region.as_deref(), &acct.endpoint),
                "/trae/api/v1/pay/user_current_entitlement_list",
                serde_json::json!({}),
            ),
        };

        let url = self.effective_url(pay_base, pay_path);
        let mut req = self.http_client().post(&url);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = req
            .json(&pay_body)
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Trae 额度失败：{e}")))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Trae 额度数据失败：{e}")))?;

        let code_num = body.get("code").and_then(|c| {
            c.as_i64()
                .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
        });
        if status.as_u16() == 401 || matches!(code_num, Some(1001 | 20101)) {
            let msg = format!("Trae {}登录已过期，请重新登录。", acct.backend.label());
            let _ = self.mark_auth_failed(acct.id.as_str(), &msg);
            return Err(AppError::new(ErrorCode::Unauthorized, msg));
        }

        let snap = match acct.backend {
            TraeBackend::Domestic => parse_domestic_credits(&body),
            TraeBackend::Global => parse_global_dollars(&body),
        };

        // 顺带拉取实时模型列表
        let mut next_models = acct.models.clone();
        if let Ok(live) = self.fetch_live_models(&acct, &token).await {
            if !live.is_empty() {
                next_models = live;
            }
        }

        let usage_json = serde_json::to_string(&snap).ok();
        let models_json = serde_json::to_string(&next_models).ok();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE trae_accounts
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

    async fn fetch_live_models(&self, acct: &TraeAccount, token: &str) -> Result<Vec<String>> {
        let url = self.effective_url(&acct.endpoint, "/api/ide/v1/batch_get_detail_param");
        let headers = build_ide_headers(
            token,
            acct.uid.as_deref().unwrap_or(""),
            &acct.device_id,
            &acct.machine_id,
        );
        let mut req = self.http_client().post(&url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req
            .json(&serde_json::json!({
                "functions": FUNCTIONS,
                "agent_type": "",
                "current_config_info": { "config_name": "", "is_custom_model": false },
                "mode_type": 0,
                "access_type": 0,
                "ab_force_vids": "",
                "ab_autotest_advanced_mode": 0,
                "show_custom_model": true,
            }))
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Trae 模型目录失败：{e}")))?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Trae 模型列表失败：{e}")))?;
        Ok(parse_batch_models(&body))
    }

    pub async fn refresh_all_quotas(&self) -> Vec<Result<TraeAccount>> {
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

    /// Trae 国内版每日签到领积分（先查当日状态，未签再领并回读确认）。
    pub async fn checkin(&self, id: &str) -> Result<TraeAccount> {
        let token = self.fresh_access_token(id).await?;
        let acct = self.get(id)?;
        if acct.backend != TraeBackend::Domestic {
            return Err(AppError::invalid(
                "目前仅 Trae 国内版开放每日签到领积分活动。",
            ));
        }
        let uid = acct.uid.as_deref().unwrap_or("");
        let dev15 = ug_device_15(&acct.device_id, uid);
        let ug_headers = build_ug_headers(&token, &dev15);

        let status_url =
            self.effective_url(&acct.auth_host, "/trae/api/v2/ug/checkin_credits/status");
        let mut s_req = self.http_client().post(&status_url);
        for (k, v) in &ug_headers {
            s_req = s_req.header(k, v);
        }
        let s_body: Value = s_req
            .body("{}")
            .send()
            .await
            .map_err(|e| AppError::network(format!("查询 Trae 签到状态失败：{e}")))?
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Trae 签到状态失败：{e}")))?;
        let s_data = s_body.get("data").unwrap_or(&s_body);
        if s_data.get("checked_in").and_then(Value::as_bool) == Some(true) {
            let credits = s_data.get("credits").and_then(Value::as_f64);
            return self.save_checkin_result(
                acct.id.as_str(),
                TraeCheckinSnapshot {
                    outcome: "done".to_string(),
                    checked_in_today: true,
                    reward_credits: credits,
                    message: "今日已签到".to_string(),
                    checked_at: now_iso(),
                },
            );
        }

        let claim_url =
            self.effective_url(&acct.auth_host, "/trae/api/v2/ug/checkin_credits/claim");
        let mut c_req = self.http_client().post(&claim_url);
        for (k, v) in &ug_headers {
            c_req = c_req.header(k, v);
        }
        let mut c_body: Value = c_req
            .body("{}")
            .send()
            .await
            .map_err(|e| AppError::network(format!("发送 Trae 签到请求失败：{e}")))?
            .json()
            .await
            .map_err(|e| AppError::network(format!("解析 Trae 签到结果失败：{e}")))?;

        let code_str = c_body
            .get("code")
            .map(|c| c.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        if code_str == "9074" && !uid.is_empty() {
            let alt_headers = build_client_shape_headers(&token, uid);
            let mut retry_req = self.http_client().post(&claim_url);
            for (k, v) in &alt_headers {
                retry_req = retry_req.header(k, v);
            }
            if let Ok(resp) = retry_req.body("{}").send().await {
                if let Ok(v) = resp.json::<Value>().await {
                    c_body = v;
                }
            }
        }

        let final_code = c_body
            .get("code")
            .map(|c| c.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        if final_code == "0" || final_code.is_empty() {
            let reward = c_body
                .get("data")
                .unwrap_or(&c_body)
                .get("credits")
                .and_then(Value::as_f64)
                .or_else(|| s_data.get("credits").and_then(Value::as_f64));
            let msg = match reward {
                Some(c) if c > 0.0 => format!("签到成功，获得 {} 积分", c as i64),
                _ => "签到成功".to_string(),
            };
            let _ = self.refresh_quota(acct.id.as_str()).await;
            return self.save_checkin_result(
                acct.id.as_str(),
                TraeCheckinSnapshot {
                    outcome: "claimed".to_string(),
                    checked_in_today: true,
                    reward_credits: reward,
                    message: msg,
                    checked_at: now_iso(),
                },
            );
        }

        let err_msg = c_body
            .get("message")
            .or_else(|| c_body.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("今日当前设备无法领取签到奖励");
        self.save_checkin_result(
            acct.id.as_str(),
            TraeCheckinSnapshot {
                outcome: "ineligible".to_string(),
                checked_in_today: final_code == "9095",
                reward_credits: None,
                message: err_msg.to_string(),
                checked_at: now_iso(),
            },
        )
    }

    fn save_checkin_result(&self, id: &str, snap: TraeCheckinSnapshot) -> Result<TraeAccount> {
        let json_str = serde_json::to_string(&snap).ok();
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE trae_accounts SET checkin_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![json_str, now, id],
            )
        })?;
        self.get(id)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<TraeAccount> {
        let now = now_iso();
        let status = if enabled { "active" } else { "disabled" };
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE trae_accounts SET enabled = ?1, status = ?2, updated_at = ?3 WHERE id = ?4",
                params![i32::from(enabled), status, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 Trae 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn update_note(&self, id: &str, note: Option<String>) -> Result<TraeAccount> {
        let clean = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = now_iso();
        let changed = self.db.with(|conn| {
            conn.execute(
                "UPDATE trae_accounts SET note = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean, now, id],
            )
        })?;
        if changed == 0 {
            return Err(AppError::new(
                ErrorCode::AccountNotFound,
                format!("找不到 Trae 账号：{id}"),
            ));
        }
        self.get(id)
    }

    pub fn mark_auth_failed(&self, id: &str, reason: &str) -> Result<()> {
        let now = now_iso();
        self.db.with(|conn| {
            conn.execute(
                "UPDATE trae_accounts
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
        for kind in TraeSecret::ALL {
            let _ = self.secrets.delete(&trae_secret(&acct.id, kind));
        }
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM trae_accounts WHERE id = ?1",
                [acct.id.as_str()],
            )
        })?;
        Ok(())
    }
}

struct ExchangedToken {
    token: String,
    refresh: String,
    uid: Option<String>,
    screen_name: Option<String>,
    region: Option<String>,
}

fn val_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn build_account_ref(
    backend: TraeBackend,
    uid: Option<&str>,
    screen_name: Option<&str>,
    token: &str,
) -> String {
    let who = uid
        .filter(|s| !s.is_empty())
        .or_else(|| screen_name.filter(|s| !s.is_empty()))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| {
            token
                .chars()
                .rev()
                .take(10)
                .collect::<String>()
                .chars()
                .rev()
                .collect()
        });
    format!("{}:{who}", backend.as_str())
}

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<TraeAccount> {
    let raw_id: String = row.get(0)?;
    let account_ref: String = row.get(1)?;
    let raw_backend: String = row.get(2)?;
    let endpoint: String = row.get(3)?;
    let auth_host: String = row.get(4)?;
    let uid: Option<String> = row.get(5)?;
    let screen_name: Option<String> = row.get(6)?;
    let region: Option<String> = row.get(7)?;
    let enterprise_host: Option<String> = row.get(8)?;
    let client_id: String = row.get(9)?;
    let device_id: String = row.get(10)?;
    let machine_id: String = row.get(11)?;
    let raw_status: String = row.get(12)?;
    let enabled_int: i32 = row.get(13)?;
    let note: Option<String> = row.get(14)?;
    let has_refresh_int: i32 = row.get(15)?;
    let access_expires_at: Option<String> = row.get(16)?;
    let usage_json: Option<String> = row.get(17)?;
    let models_json: Option<String> = row.get(18)?;
    let checkin_json: Option<String> = row.get(19)?;
    let last_checked_at: Option<String> = row.get(20)?;
    let last_error: Option<String> = row.get(21)?;
    let created_at: String = row.get(22)?;
    let updated_at: String = row.get(23)?;

    let backend = TraeBackend::from_raw(&raw_backend);
    let enabled = enabled_int != 0;
    let status = TraeStatus::from_db(&raw_status, enabled);
    let usage = usage_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<TraeUsageSnapshot>(s).ok());
    let checkin = checkin_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<TraeCheckinSnapshot>(s).ok());
    let models = models_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| catalog_for_backend(backend));

    let base_name = screen_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| uid.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&account_ref);
    let label = format!("{} ({})", base_name, backend.label());

    Ok(TraeAccount {
        id: TraeAccountId::from_raw(raw_id),
        label,
        backend,
        endpoint,
        auth_host,
        uid,
        screen_name,
        region,
        enterprise_host,
        client_id,
        device_id,
        machine_id,
        status,
        enabled,
        note,
        has_refresh: has_refresh_int != 0,
        access_expires_at,
        usage,
        checkin,
        models,
        last_checked_at,
        last_error,
        created_at,
        updated_at,
    })
}

fn local_trae_storage_paths() -> Vec<(TraeBackend, PathBuf)> {
    let mut roots = Vec::new();
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let home = PathBuf::from(home);
        #[cfg(target_os = "macos")]
        roots.push(home.join("Library").join("Application Support"));
        #[cfg(target_os = "windows")]
        roots.push(home.join("AppData").join("Roaming"));
        #[cfg(target_os = "linux")]
        roots.push(home.join(".config"));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            let p = PathBuf::from(appdata);
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    let mut out = Vec::new();
    for root in roots {
        for (backend, folder) in [
            (TraeBackend::Domestic, "Trae CN"),
            (TraeBackend::Domestic, "TRAE SOLO CN"),
            (TraeBackend::Global, "Trae"),
        ] {
            let p = root
                .join(folder)
                .join("User")
                .join("globalStorage")
                .join("storage.json");
            out.push((backend, p));
        }
    }
    out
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

fn callback_html(ok: bool, title: &str, msg: &str) -> String {
    let dot = if ok { "#2a9d58" } else { "#d1453b" };
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title><style>body{{font:15px/1.6 -apple-system,system-ui,sans-serif;margin:0;display:grid;place-items:center;min-height:100vh;background:#f7f7f5;color:#1f2328}}main{{max-width:420px;padding:28px;border-radius:14px;background:#fff;box-shadow:0 8px 28px rgba(0,0,0,.06)}}h1{{font-size:19px;margin:0 0 8px;display:flex;align-items:center;gap:8px}}.dot{{width:10px;height:10px;border-radius:50%;background:{dot}}}p{{margin:0;color:#57606a}}</style><main><h1><span class=\"dot\"></span>{title}</h1><p>{msg}</p></main>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::MemorySecrets;
    use serde_json::json;

    #[tokio::test]
    async fn callback_import_quota_and_checkin_work_offline() {
        let app = axum::Router::new()
            .route(
                "/trae/api/v2/pay/ide_user_ent_usage",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "code": 0,
                        "is_credits_billing": true,
                        "user_entitlement_pack_list": [{
                            "entitlement_base_info": { "quota": { "credits_limit": 600 }, "end_time": 4_102_444_800i64 },
                            "usage": { "credits_amount": 120 }
                        }]
                    }))
                }),
            )
            .route(
                "/api/ide/v1/batch_get_detail_param",
                axum::routing::post(|| async {
                    axum::Json(json!({
                        "function_configs": [{
                            "function": "solo_agent",
                            "config_info_list": [
                                { "config_name": "deepseek-v4.1-flash", "usage": "chat_completion" },
                                { "config_name": "glm-5.3", "usage": "chat_completion" }
                            ]
                        }]
                    }))
                }),
            )
            .route(
                "/trae/api/v2/ug/checkin_credits/status",
                axum::routing::post(|| async {
                    axum::Json(json!({ "code": 0, "data": { "checked_in": false, "credits": 100 } }))
                }),
            )
            .route(
                "/trae/api/v2/ug/checkin_credits/claim",
                axum::routing::post(|| async {
                    axum::Json(json!({ "code": 0, "message": "success" }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = TraeService::with_test_host(db, secrets, format!("http://{addr}"));

        let cb = "http://127.0.0.1:54321/authorize?userJwt=%7B%22Token%22%3A%22jwt_tok_1%22%2C%22RefreshToken%22%3A%22rt_1%22%7D&userInfo=%7B%22UserID%22%3A%228899%22%2C%22ScreenName%22%3A%22trae_user%22%7D";
        let acct = svc
            .import_json(cb, Some(TraeBackend::Domestic), None)
            .await
            .unwrap();
        assert_eq!(acct.screen_name.as_deref(), Some("trae_user"));
        assert_eq!(acct.usage.as_ref().unwrap().remaining, 480.0);
        assert_eq!(acct.models, vec!["deepseek-v4.1-flash", "glm-5.3"]);

        let checked = svc.checkin(acct.id.as_str()).await.unwrap();
        assert_eq!(checked.checkin.as_ref().unwrap().outcome, "claimed");
        assert_eq!(
            checked.checkin.as_ref().unwrap().reward_credits,
            Some(100.0)
        );
    }
}
