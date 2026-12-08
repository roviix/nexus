//! 轻量纯 Rust RFC 6455 WebSocket 客户端（复用 `tokio` + `tokio-rustls` + 系统根证书，无额外依赖）。

use crate::error::{UpstreamError, UpstreamKind};
use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

trait AsyncRw: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncRw for T {}

pub struct Rfc6455Client {
    stream: Box<dyn AsyncRw>,
    read_buf: Vec<u8>,
    pos: usize,
}

fn fill_random(dst: &mut [u8]) {
    let rng = SystemRandom::new();
    let _ = rng.fill(dst);
}

fn shared_tls_connector() -> Result<tokio_rustls::TlsConnector, UpstreamError> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let cfg = CONFIG.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut roots = RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    });
    Ok(tokio_rustls::TlsConnector::from(cfg.clone()))
}

impl Rfc6455Client {
    pub async fn connect(url: &str) -> Result<Self, UpstreamError> {
        let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("ws://") {
            (false, r)
        } else {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("不支持的 WebSocket 地址协议：{url}"),
            ));
        };

        let (authority, path_and_query) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
                let port_num: u16 = p.parse().unwrap_or(if tls { 443 } else { 80 });
                (h, port_num)
            }
            _ => (authority, if tls { 443 } else { 80 }),
        };

        let tcp = crate::codex::ws::connect_tcp_maybe_proxied(host, port)
            .await
            .map_err(|e| {
                let kind = if e.contains("超时") {
                    UpstreamKind::Timeout
                } else {
                    UpstreamKind::Upstream
                };
                let status = if kind == UpstreamKind::Timeout {
                    504
                } else {
                    502
                };
                UpstreamError::new(kind, status, format!("连接 Amazon Quick 失败：{e}"))
            })?;
        let _ = tcp.set_nodelay(true);

        let mut stream: Box<dyn AsyncRw> = if tls {
            let connector = shared_tls_connector()?;
            let server_name = ServerName::try_from(host.to_string()).map_err(|_| {
                UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("无效的 Quick TLS 域名：{host}"),
                )
            })?;
            let tls_stream = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                connector.connect(server_name, tcp),
            )
            .await
            .map_err(|_| {
                UpstreamError::new(UpstreamKind::Timeout, 504, "Amazon Quick TLS 握手超时。")
            })?
            .map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Amazon Quick TLS 握手失败：{e}"),
                )
            })?;
            Box::new(tls_stream)
        } else {
            Box::new(tcp)
        };

        let mut key_bytes = [0u8; 16];
        fill_random(&mut key_bytes);
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);

        let handshake = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: Mozilla/5.0 AmazonQuick/1.2.4660\r\n\r\n"
        );
        stream.write_all(handshake.as_bytes()).await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("发送 Quick WebSocket 握手失败：{e}"),
            )
        })?;

        let mut buf = Vec::with_capacity(4096);
        let header_end = loop {
            if let Some(idx) = find_double_crlf(&buf) {
                break idx + 4;
            }
            if buf.len() > 32 * 1024 {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    "Quick WebSocket 握手响应头过大。",
                ));
            }
            let mut chunk = [0u8; 2048];
            let n = stream.read(&mut chunk).await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("读取 Quick WebSocket 握手响应失败：{e}"),
                )
            })?;
            if n == 0 {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    "Quick WebSocket 握手连接提前关闭。",
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        };

        let status_head = String::from_utf8_lossy(&buf[..header_end]);
        let first_line = status_head.lines().next().unwrap_or("");
        let status_code: u16 = first_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(502);
        if status_code != 101 {
            let kind = if matches!(status_code, 401 | 403) {
                UpstreamKind::Auth
            } else if status_code == 429 {
                UpstreamKind::Quota
            } else {
                UpstreamKind::Upstream
            };
            return Err(UpstreamError::new(
                kind,
                status_code,
                format!("Amazon Quick 拒绝建立双向流（HTTP {status_code}）。"),
            ));
        }

        let leftover = buf[header_end..].to_vec();
        Ok(Self {
            stream,
            read_buf: leftover,
            pos: 0,
        })
    }

    pub async fn send_binary(&mut self, payload: &[u8]) -> Result<(), UpstreamError> {
        self.send_frame(0x02, payload).await
    }

    pub async fn send_close(&mut self) {
        let _ = self.send_frame(0x08, &[]).await;
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), UpstreamError> {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mut mask = [0u8; 4];
        fill_random(&mut mask);
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("写入 Quick WebSocket 帧失败：{e}"),
            )
        })
    }

    /// 读取下一条完整 WebSocket 消息（自动合并分片、自动响应 Ping）。对端关闭返回 `Ok(None)`。
    pub async fn read_message(&mut self) -> Result<Option<Vec<u8>>, UpstreamError> {
        let mut assembled = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            if !self.read_exact_into(&mut hdr).await? {
                return Ok(None);
            }
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let len_code = (hdr[1] & 0x7f) as usize;

            let payload_len = if len_code < 126 {
                len_code
            } else if len_code == 126 {
                let mut ext = [0u8; 2];
                if !self.read_exact_into(&mut ext).await? {
                    return Ok(None);
                }
                u16::from_be_bytes(ext) as usize
            } else {
                let mut ext = [0u8; 8];
                if !self.read_exact_into(&mut ext).await? {
                    return Ok(None);
                }
                u64::from_be_bytes(ext) as usize
            };

            if payload_len > 16 * 1024 * 1024 {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    "Quick WebSocket 单帧超过 16MB 安全上限。",
                ));
            }

            let mut mask = [0u8; 4];
            if masked && !self.read_exact_into(&mut mask).await? {
                return Ok(None);
            }
            let mut data = vec![0u8; payload_len];
            if payload_len > 0 && !self.read_exact_into(&mut data).await? {
                return Ok(None);
            }
            if masked {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }

            match opcode {
                0x08 => return Ok(None),
                0x09 => {
                    let _ = self.send_frame(0x0A, &data).await;
                    continue;
                }
                0x0A => continue,
                0x00..=0x02 => {
                    assembled.extend_from_slice(&data);
                    if fin {
                        return Ok(Some(assembled));
                    }
                }
                _ => continue,
            }
        }
    }

    async fn read_exact_into(&mut self, dst: &mut [u8]) -> Result<bool, UpstreamError> {
        let mut written = 0usize;
        while written < dst.len() {
            if self.pos < self.read_buf.len() {
                let avail = self.read_buf.len() - self.pos;
                let take = avail.min(dst.len() - written);
                dst[written..written + take]
                    .copy_from_slice(&self.read_buf[self.pos..self.pos + take]);
                self.pos += take;
                written += take;
                if self.pos == self.read_buf.len() {
                    self.read_buf.clear();
                    self.pos = 0;
                }
                continue;
            }
            let mut tmp = [0u8; 8192];
            let n = self.stream.read(&mut tmp).await.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("读取 Quick WebSocket 流中断：{e}"),
                )
            })?;
            if n == 0 {
                return Ok(false);
            }
            self.read_buf.extend_from_slice(&tmp[..n]);
        }
        Ok(true)
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}
