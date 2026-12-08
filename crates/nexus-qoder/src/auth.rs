//! PAT 换成 job token，再用 job token 问用户是谁。
//!
//! 交换接口不需要 COSY 签名。聊天才要。`expires_in` 在交换接口上是毫秒；
//! 大得不像毫秒的才按秒解释。

use crate::model::QoderBackend;
use crate::protocol::{self, CLIENT_TYPE, OPENAPI_COSY_VERSION};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

const UA: &str = "QoderCLI/1.1.38";

#[derive(Debug, Clone)]
pub struct Exchanged {
    pub job_token: String,
    pub job_refresh: String,
    pub expires_at: String,
    pub user_id: String,
    pub email: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
struct ExchangeBody {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    expire_time: Option<Value>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    user_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DeviceToken {
    pub token: String,
    pub refresh_token: String,
    pub user_id: String,
    pub expires_at: String,
}

pub fn pkce_pair() -> (String, String) {
    let raw = format!(
        "{}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let verifier = URL_SAFE_NO_PAD.encode(&raw.as_bytes()[..64]);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

pub async fn poll_device_token(
    http: &reqwest::Client,
    backend: QoderBackend,
    nonce: &str,
    verifier: &str,
) -> Result<Option<DeviceToken>, String> {
    let mut url = reqwest::Url::parse(&protocol::device_token_poll_url(backend))
        .map_err(|e| format!("轮询地址无效：{e}"))?;
    url.query_pairs_mut()
        .append_pair("nonce", nonce)
        .append_pair("verifier", verifier)
        .append_pair("challenge_method", "S256");

    let res = http
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, UA)
        .header("Cosy-Version", OPENAPI_COSY_VERSION)
        .header("Cosy-ClientType", CLIENT_TYPE)
        .send()
        .await
        .map_err(|e| format!("连不上 Qoder：{e}"))?;
    if !res.status().is_success() {
        return Ok(None);
    }
    let text = res.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
    let Ok(body) = serde_json::from_value::<ExchangeBody>(data.clone()) else {
        return Ok(None);
    };
    let Some(token) = body.token.filter(|t| !t.trim().is_empty()) else {
        return Ok(None);
    };
    let exp_str = body.expires_at.or_else(|| {
        body.expire_time.as_ref().and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
    });
    Ok(Some(DeviceToken {
        token,
        refresh_token: body.refresh_token.unwrap_or_default(),
        user_id: body.user_id.unwrap_or_default(),
        expires_at: format_expiry(exp_str.as_deref(), body.expires_in),
    }))
}

/// 将浏览器授权拿到的 `DeviceToken` 换成聊天用的 `Exchanged` 凭证与持久化续期标识。
pub async fn finalize_device_token(
    http: &reqwest::Client,
    backend: QoderBackend,
    dt: DeviceToken,
) -> Result<(Exchanged, String), String> {
    let (mut exchanged, pat_marker) = if backend == QoderBackend::Qwenwork {
        let marker = format!("devref:{}", dt.refresh_token);
        (
            Exchanged {
                job_token: dt.token.clone(),
                job_refresh: dt.refresh_token,
                expires_at: dt.expires_at,
                user_id: dt.user_id,
                email: String::new(),
                name: String::new(),
            },
            marker,
        )
    } else {
        let res = http
            .post(protocol::me_job_token_url(backend))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", dt.token),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, UA)
            .header("Cosy-Version", OPENAPI_COSY_VERSION)
            .header("Cosy-ClientType", CLIENT_TYPE)
            .json(&serde_json::json!({ "clientId": protocol::client_id(backend) }))
            .send()
            .await
            .map_err(|e| format!("换取 Qoder 会话令牌失败：{e}"))?;
        let status = res.status().as_u16();
        let raw = res.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
            let body: ExchangeBody = serde_json::from_value(data.clone())
                .map_err(|e| format!("解析 Qoder 会话令牌失败：{e}"))?;
            if let Some(jt) = body.token.filter(|s| !s.trim().is_empty()) {
                let exp_str = body.expires_at.or_else(|| {
                    body.expire_time.as_ref().and_then(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    })
                });
                (
                    Exchanged {
                        job_token: jt,
                        job_refresh: body.refresh_token.unwrap_or_default(),
                        expires_at: format_expiry(exp_str.as_deref(), body.expires_in),
                        user_id: dt.user_id,
                        email: String::new(),
                        name: String::new(),
                    },
                    format!("jobref:{}", dt.token),
                )
            } else if matches!(backend, QoderBackend::Cn | QoderBackend::Team) {
                let marker = format!("devref:{}", dt.refresh_token);
                (
                    Exchanged {
                        job_token: dt.token.clone(),
                        job_refresh: dt.refresh_token,
                        expires_at: dt.expires_at,
                        user_id: dt.user_id,
                        email: String::new(),
                        name: String::new(),
                    },
                    marker,
                )
            } else {
                return Err("Qoder 未返回可用的会话令牌。".into());
            }
        } else if (400..500).contains(&status)
            && matches!(backend, QoderBackend::Cn | QoderBackend::Team)
        {
            // 国内版 / 团队版回退直接使用 deviceToken 对话
            let marker = format!("devref:{}", dt.refresh_token);
            (
                Exchanged {
                    job_token: dt.token.clone(),
                    job_refresh: dt.refresh_token,
                    expires_at: dt.expires_at,
                    user_id: dt.user_id,
                    email: String::new(),
                    name: String::new(),
                },
                marker,
            )
        } else {
            return Err(format!(
                "换取 Qoder 会话令牌失败（{status}）：{}",
                clip(&raw)
            ));
        }
    };

    if let Ok((uid, email, name)) = user_info(http, backend, &dt.token).await {
        if !uid.is_empty() {
            exchanged.user_id = uid;
        }
        exchanged.email = email;
        exchanged.name = name;
    } else if let Ok((uid, email, name)) = user_info(http, backend, &exchanged.job_token).await {
        if !uid.is_empty() {
            exchanged.user_id = uid;
        }
        exchanged.email = email;
        exchanged.name = name;
    }
    Ok((exchanged, pat_marker))
}

/// 续期浏览器授权产生的 `jobref:` / `devref:` 会话。
pub async fn refresh_browser_session(
    http: &reqwest::Client,
    backend: QoderBackend,
    pat_marker: &str,
    job_refresh: Option<&str>,
) -> Result<(Exchanged, String), String> {
    if let Some(dt_tok) = pat_marker.strip_prefix("jobref:") {
        if let Some(jr) = job_refresh.filter(|s| !s.trim().is_empty()) {
            let res = http
                .post(protocol::job_token_refresh_url(backend))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "application/json")
                .header(reqwest::header::USER_AGENT, UA)
                .header("Cosy-Version", OPENAPI_COSY_VERSION)
                .header("Cosy-ClientType", CLIENT_TYPE)
                .json(&serde_json::json!({ "refresh_token": jr }))
                .send()
                .await
                .map_err(|e| format!("续期 Qoder 令牌失败：{e}"))?;
            if res.status().is_success() {
                let raw = res.text().await.unwrap_or_default();
                let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
                if let Ok(body) = serde_json::from_value::<ExchangeBody>(data.clone()) {
                    if let Some(tok) = body.token.filter(|s| !s.trim().is_empty()) {
                        let exp_str = body.expires_at.or_else(|| {
                            body.expire_time.as_ref().and_then(|v| {
                                v.as_str()
                                    .map(str::to_string)
                                    .or_else(|| v.as_i64().map(|n| n.to_string()))
                            })
                        });
                        return Ok((
                            Exchanged {
                                job_token: tok,
                                job_refresh: body
                                    .refresh_token
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| jr.to_string()),
                                expires_at: format_expiry(exp_str.as_deref(), body.expires_in),
                                user_id: String::new(),
                                email: String::new(),
                                name: String::new(),
                            },
                            pat_marker.to_string(),
                        ));
                    }
                }
            }
        }
        if !dt_tok.trim().is_empty() {
            return finalize_device_token(
                http,
                backend,
                DeviceToken {
                    token: dt_tok.to_string(),
                    refresh_token: String::new(),
                    user_id: String::new(),
                    expires_at: String::new(),
                },
            )
            .await;
        }
        return Err("Qoder 浏览器登录已过期，请重新打开浏览器登录。".into());
    }

    if let Some(dev_ref) = pat_marker.strip_prefix("devref:") {
        let rt = job_refresh
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(dev_ref);
        if rt.trim().is_empty() {
            return Err("Qoder 登录已过期，请重新登录。".into());
        }
        let body_json = if backend == QoderBackend::Qwenwork {
            serde_json::json!({
                "refresh_token": rt,
                "target": "c",
                "client_id": protocol::client_id(backend),
                "redirect_uri": protocol::redirect_uri(backend).unwrap_or(""),
            })
        } else {
            serde_json::json!({ "refresh_token": rt })
        };
        let res = http
            .post(protocol::device_token_refresh_url(backend))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, UA)
            .header("Cosy-Version", OPENAPI_COSY_VERSION)
            .header("Cosy-ClientType", CLIENT_TYPE)
            .json(&body_json)
            .send()
            .await
            .map_err(|e| format!("续期 Qoder 设备令牌失败：{e}"))?;
        let status = res.status().as_u16();
        let raw = res.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!("Qoder 登录已过期（{status}），请重新登录。"));
        }
        let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
        let body: ExchangeBody = serde_json::from_value(data.clone())
            .map_err(|e| format!("解析 Qoder 续期响应失败：{e}"))?;
        let tok = body
            .token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "Qoder 续期响应缺少令牌。".to_string())?;
        let new_rt = body
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| rt.to_string());
        let exp_str = body.expires_at.or_else(|| {
            body.expire_time.as_ref().and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
        });
        return Ok((
            Exchanged {
                job_token: tok,
                job_refresh: new_rt.clone(),
                expires_at: format_expiry(exp_str.as_deref(), body.expires_in),
                user_id: String::new(),
                email: String::new(),
                name: String::new(),
            },
            format!("devref:{new_rt}"),
        ));
    }

    Err("不支持的 Qoder 凭证类型".into())
}

pub async fn exchange_pat(
    http: &reqwest::Client,
    backend: QoderBackend,
    pat: &str,
) -> Result<Exchanged, String> {
    let res = http
        .post(protocol::exchange_url(backend))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, UA)
        .header("Cosy-Version", OPENAPI_COSY_VERSION)
        .header("Cosy-ClientType", CLIENT_TYPE)
        .json(&serde_json::json!({ "personal_token": pat }))
        .send()
        .await
        .map_err(|e| format!("连不上 Qoder：{e}"))?;
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!("PAT 交换失败（{status}）：{}", clip(&text)));
    }
    let body: ExchangeBody =
        serde_json::from_str(&text).map_err(|e| format!("PAT 交换的响应不是预期的 JSON：{e}"))?;
    let job_token = body
        .token
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| "PAT 交换没有返回 job token。".to_string())?;
    let mut exchanged = Exchanged {
        job_token,
        job_refresh: body.refresh_token.unwrap_or_default(),
        expires_at: format_expiry(body.expires_at.as_deref(), body.expires_in),
        user_id: String::new(),
        email: String::new(),
        name: String::new(),
    };
    if let Ok(info) = user_info(http, backend, &exchanged.job_token).await {
        exchanged.user_id = info.0;
        exchanged.email = info.1;
        exchanged.name = info.2;
    }
    Ok(exchanged)
}

async fn user_info(
    http: &reqwest::Client,
    backend: QoderBackend,
    job_token: &str,
) -> Result<(String, String, String), String> {
    let res = http
        .get(protocol::user_info_url(backend))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {job_token}"),
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, UA)
        .header("Cosy-Version", OPENAPI_COSY_VERSION)
        .header("Cosy-ClientType", CLIENT_TYPE)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("userinfo {}", res.status()));
    }
    let raw = res.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
    let user_obj = data.get("user").filter(|u| u.is_object()).unwrap_or(data);
    let str_of = |obj: &Value, keys: &[&str]| -> String {
        for k in keys {
            if let Some(s) = obj
                .get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return s.to_string();
            }
        }
        String::new()
    };
    let uid = {
        let u = str_of(user_obj, &["id", "uid", "userId", "user_id"]);
        if u.is_empty() {
            str_of(data, &["id", "uid", "userId", "user_id"])
        } else {
            u
        }
    };
    let email = str_of(user_obj, &["email"]);
    let name = str_of(user_obj, &["name", "username", "nickname", "nickName"]);
    Ok((uid, email, name))
}

fn format_expiry(expires_at: Option<&str>, expires_in: Option<i64>) -> String {
    let when = if let Some(raw) = expires_at.map(str::trim).filter(|s| !s.is_empty()) {
        OffsetDateTime::parse(raw, &Rfc3339)
            .ok()
            .or_else(|| raw.parse::<i64>().ok().and_then(from_unix))
    } else {
        None
    };
    let when = when.unwrap_or_else(|| match expires_in {
        Some(n) if n > 0 => {
            let ms = if n > 1_000_000 {
                n
            } else {
                n.saturating_mul(1000)
            };
            OffsetDateTime::now_utc() + Duration::milliseconds(ms)
        }
        _ => OffsetDateTime::now_utc() + Duration::hours(24),
    });
    // 提前五分钟换票，别卡在过期那一秒。
    let when = when - Duration::minutes(5);
    when.format(&Rfc3339).unwrap_or_else(|_| String::new())
}

fn from_unix(n: i64) -> Option<OffsetDateTime> {
    if n > 1_000_000_000_000 {
        OffsetDateTime::from_unix_timestamp(n / 1000).ok()
    } else {
        OffsetDateTime::from_unix_timestamp(n).ok()
    }
}

pub fn expired(expires_at: Option<&str>) -> bool {
    let Some(raw) = expires_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(when) = OffsetDateTime::parse(raw, &Rfc3339) else {
        return true;
    };
    OffsetDateTime::now_utc() >= when
}

fn clip(text: &str) -> String {
    text.chars().take(180).collect()
}
