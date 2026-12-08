//! Windows WSL 发行版自动发现、路径映射与宿主机网关可达性解析。
//!
//! Windows 开发者常把 Claude Code / Codex / OpenCode / Gemini CLI / Qwen Code / Kimi CLI 等
//! 终端工具装在 WSL（Ubuntu / Debian / Arch …）里，而 Nexus 跑在 Windows 宿主机上。
//! 这个模块把三件最容易踩坑的事做成纯函数 + 最小平台探测：
//! 1. 发行版发现：解析 `wsl.exe --list --verbose`（兼容 UTF-16LE 与 UTF-8），自动过滤
//!    `docker-desktop` / `docker-desktop-data` 等容器内部发行版；
//! 2. 路径映射：把 WSL 里的 `$HOME`（如 `/home/alice`）映到 Windows 可直接读写的 UNC 路径
//!    （`\\wsl.localhost\<distro>\home\alice`，旧版 Windows 10 兜底 `\\wsl$\<distro>`）；
//! 3. 网关可达性：识别 WSL 1 / WSL 2 `networkingMode=mirrored`（直连 `127.0.0.1`）与
//!    WSL 2 默认 NAT 模式（自动解析 WSL 默认路由里的 Windows 宿主机 IP，如 `172.x.x.1`，
//!    并告知上层需要网关监听 `0.0.0.0`）。

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// WSL 访问 Windows 宿主机本地网关的网络形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WslNetworkMode {
    /// WSL 1：与 Windows 共享回环地址，直接访问 `127.0.0.1`。
    Wsl1,
    /// WSL 2 且 `.wslconfig` 配了 `networkingMode=mirrored`：直接访问 `127.0.0.1`。
    Mirrored,
    /// WSL 2 默认 NAT 网络：需通过虚拟网关 IP 访问宿主机，且网关需监听 `0.0.0.0`。
    Nat,
}

/// 一个可用的 WSL 发行版及其宿主映射信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WslDistro {
    pub name: String,
    pub is_default: bool,
    pub running: bool,
    pub version: u8,
    /// Linux 内部家目录（例如 `/home/alice`）。
    pub home_linux: String,
    /// Windows 可直接读写的 UNC 家目录（例如 `\\wsl.localhost\Ubuntu\home\alice`）。
    pub home_unc: PathBuf,
    /// 发行版 UNC 根目录（例如 `\\wsl.localhost\Ubuntu`）。
    pub root_unc: PathBuf,
    pub network_mode: WslNetworkMode,
    /// WSL 内访问 Windows 宿主机网关时应写入的主机名/IP（`127.0.0.1` 或 `172.x.x.1`）。
    pub gateway_host: String,
    /// 是否需要 Windows 宿主机网关开启非回环监听（`0.0.0.0`）。
    pub needs_lan_bind: bool,
    /// 在该 WSL 发行版内探到的编程工具可执行文件名（用于加速安装检测）。
    pub detected_bins: Vec<String>,
}

/// 从 `wsl.exe --list --verbose` 逐行解析出的基础信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDistro {
    pub name: String,
    pub is_default: bool,
    pub running: bool,
    pub version: u8,
}

/// `wsl.exe` 在 Windows 上默认输出 UTF-16LE（有时带 BOM，设了 `WSL_UTF8=1` 时为 UTF-8）。
pub fn decode_wsl_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16_le(&bytes[2..]);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    // 无 BOM 的 UTF-16LE（`wsl -l -v` 常见形态）：偶数长度且几乎每两个字节的高字节为 0。
    if bytes.len() >= 2 && bytes.len() % 2 == 0 {
        let nul_on_odd = bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        let pairs = bytes.len() / 2;
        if nul_on_odd * 4 >= pairs {
            return decode_utf16_le(bytes);
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_utf16_le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// 容器引擎自带的内部 WSL 发行版，不是用户的开发环境。
pub fn is_internal_container_distro(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "docker-desktop"
            | "docker-desktop-data"
            | "rancher-desktop"
            | "rancher-desktop-data"
            | "podman-machine-default"
    ) || lower.starts_with("docker-desktop-")
        || lower.starts_with("podman-machine-")
}

/// 解析 `wsl.exe --list --verbose`（兼容英文与中文等本地化表头和状态词）。
///
/// 示例输出：
/// ```text
///   NAME                   STATE           VERSION
/// * Ubuntu-24.04           Running         2
///   Debian                 Stopped         2
///   docker-desktop         Running         2
/// ```
pub fn parse_wsl_list_verbose(raw: &str) -> Vec<ParsedDistro> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let cleaned = line.replace('\0', "");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (is_default, rest) = if let Some(after) = trimmed.strip_prefix('*') {
            (true, after.trim())
        } else {
            (false, trimmed)
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        // 最后一列必须是 WSL 版本号（1 或 2）——这自然跳过英文 `NAME STATE VERSION` 或任何本地化表头。
        let Ok(version) = parts[parts.len() - 1].parse::<u8>() else {
            continue;
        };
        if version != 1 && version != 2 {
            continue;
        }
        let state = parts[parts.len() - 2];
        let name = parts[..parts.len() - 2].join(" ");
        if name.is_empty() || is_internal_container_distro(&name) {
            continue;
        }
        let running = state.eq_ignore_ascii_case("running")
            || state.contains("正在运行")
            || state.contains("运行中");
        out.push(ParsedDistro {
            name,
            is_default,
            running,
            version,
        });
    }
    // 默认发行版排前面，其次正在运行的，最后按名字排。
    out.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| b.running.cmp(&a.running))
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
    });
    out
}

/// 解析 `%USERPROFILE%\.wslconfig`，判断 `[wsl2]` 段是否启用了 `networkingMode=mirrored`。
pub fn is_mirrored_networking_config(wslconfig_text: &str) -> bool {
    let mut in_wsl2 = false;
    for raw_line in wslconfig_text.lines() {
        let line = raw_line
            .split('#')
            .next()
            .unwrap_or(raw_line)
            .split(';')
            .next()
            .unwrap_or(raw_line)
            .trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_wsl2 = section.eq_ignore_ascii_case("wsl2");
            continue;
        }
        if !in_wsl2 {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("networkingMode")
                && value.trim().eq_ignore_ascii_case("mirrored")
            {
                return true;
            }
        }
    }
    false
}

/// 从 `ip route show default` 输出提取默认网关 IPv4（例如 `default via 172.24.16.1 dev eth0`）。
pub fn parse_default_route_gateway(ip_route_out: &str) -> Option<String> {
    for line in ip_route_out.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.first().copied() != Some("default") {
            continue;
        }
        for pair in tokens.windows(2) {
            if pair[0] == "via" && is_usable_wsl_host_ip(pair[1]) {
                return Some(pair[1].to_string());
            }
        }
    }
    None
}

/// 从 `/etc/resolv.conf` 兜底提取 WSL2 宿主机 IP（跳过回环与 WSL DNS 隧道保留地址 `10.255.255.254`）。
pub fn parse_resolv_conf_nameserver(resolv_text: &str) -> Option<String> {
    for raw_line in resolv_text.lines() {
        let line = raw_line.split('#').next().unwrap_or(raw_line).trim();
        let mut parts = line.split_whitespace();
        if parts.next() == Some("nameserver") {
            if let Some(ip) = parts.next() {
                if is_usable_wsl_host_ip(ip) {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

fn is_usable_wsl_host_ip(raw: &str) -> bool {
    let Ok(addr) = raw.trim().parse::<Ipv4Addr>() else {
        return false;
    };
    if addr.is_loopback() || addr.is_unspecified() || addr.is_broadcast() {
        return false;
    }
    // WSL 2.x dnsTunneling 模式会把 resolv.conf 写成 10.255.255.254，该地址不是宿主机网关。
    if addr == Ipv4Addr::new(10, 255, 255, 254) {
        return false;
    }
    true
}

/// 从 Linux `/etc/passwd` 文本兜底推断常规交互用户的家目录（UID ∈ [1000, 60000]）。
pub fn parse_passwd_default_home(passwd_text: &str) -> Option<String> {
    for line in passwd_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(':').collect();
        if cols.len() < 7 {
            continue;
        }
        let Ok(uid) = cols[2].parse::<u32>() else {
            continue;
        };
        let home = cols[5].trim();
        let shell = cols[6].trim();
        if (1000..60_000).contains(&uid)
            && home.starts_with("/home/")
            && !shell.ends_with("nologin")
            && !shell.ends_with("/false")
        {
            return Some(home.to_string());
        }
    }
    None
}

/// 把 Linux 绝对路径（如 `/home/alice`）拼接到 WSL UNC 根路径（如 `\\wsl.localhost\Ubuntu`）。
pub fn linux_path_to_unc(root_unc: &Path, linux_path: &str) -> PathBuf {
    let mut out = root_unc.to_path_buf();
    for seg in linux_path.trim().split('/') {
        if !seg.is_empty() && seg != "." && seg != ".." {
            out.push(seg);
        }
    }
    out
}

/// 生成安全的备份子目录名，隔离不同 WSL 发行版的客户端配置备份。
pub fn distro_backup_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('_');
        }
    }
    let slug = slug.trim_matches(['_', '.']).to_string();
    if slug.is_empty() {
        "default".to_string()
    } else {
        slug
    }
}

/// 计算该 WSL 发行版访问宿主机本地网关的根地址。
pub fn gateway_base_url(distro: &WslDistro, port: u16) -> String {
    let host = distro.gateway_host.trim();
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    format!("http://{host}:{port}")
}

/// 探测本机所有可用的 WSL 发行版。非 Windows 平台恒返回空列表。
#[cfg(not(windows))]
pub fn discover_distros(_windows_home: Option<&Path>) -> Vec<WslDistro> {
    Vec::new()
}

/// 按发行版名称查找（大小写不敏感）。
pub fn find_distro(name: &str, windows_home: Option<&Path>) -> Option<WslDistro> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return None;
    }
    discover_distros(windows_home)
        .into_iter()
        .find(|d| d.name.eq_ignore_ascii_case(wanted))
}

#[cfg(windows)]
pub fn discover_distros(windows_home: Option<&Path>) -> Vec<WslDistro> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = Command::new("wsl.exe");
    cmd.args(["--list", "--verbose"])
        .creation_flags(CREATE_NO_WINDOW);
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = decode_wsl_output(&out.stdout);
    let parsed = parse_wsl_list_verbose(&text);
    if parsed.is_empty() {
        return Vec::new();
    }

    let mirrored = windows_home
        .map(|h| h.join(".wslconfig"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|raw| is_mirrored_networking_config(&raw));

    parsed
        .into_iter()
        .filter_map(|p| inspect_windows_distro(p, mirrored))
        .collect()
}

#[cfg(windows)]
fn inspect_windows_distro(parsed: ParsedDistro, mirrored: bool) -> Option<WslDistro> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // 首选现代 Windows 11 / WSL 0.51+ 的 `\\wsl.localhost\<distro>`，旧版 Windows 10 回退 `\\wsl$\<distro>`。
    let modern_root = PathBuf::from(format!(r"\\wsl.localhost\{}", parsed.name));
    let legacy_root = PathBuf::from(format!(r"\\wsl$\{}", parsed.name));
    let root_unc = if modern_root.exists() {
        modern_root
    } else if legacy_root.exists() {
        legacy_root
    } else {
        modern_root
    };

    // 一次轻量 sh 探测拿齐三样：$HOME、默认路由网关 IP、以及所有支持工具的 PATH 可执行文件。
    let probe_script = concat!(
        r#"printf '__HOME__=%s\n' "$HOME";"#,
        r#"printf '__ROUTE__=%s\n' "$(ip route show default 2>/dev/null | head -n 1)";"#,
        r#"for b in claude codex opencode grok pi dsh gemini qwen zed workbuddy codebuddy kimi kimi-cli; do "#,
        r#"command -v "$b" >/dev/null 2>&1 && printf '__BIN__=%s\n' "$b"; "#,
        r#"done"#
    );

    let mut home_linux: Option<String> = None;
    let mut route_gw: Option<String> = None;
    let mut detected_bins: Vec<String> = Vec::new();

    let mut cmd = Command::new("wsl.exe");
    cmd.args(["-d", &parsed.name, "--", "sh", "-lc", probe_script])
        .creation_flags(CREATE_NO_WINDOW);
    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let stdout = decode_wsl_output(&out.stdout);
            for line in stdout.lines() {
                let line = line.trim();
                if let Some(h) = line.strip_prefix("__HOME__=") {
                    let h = h.trim();
                    if h.starts_with('/') {
                        home_linux = Some(h.to_string());
                    }
                } else if let Some(r) = line.strip_prefix("__ROUTE__=") {
                    if route_gw.is_none() {
                        route_gw = parse_default_route_gateway(r);
                    }
                } else if let Some(b) = line.strip_prefix("__BIN__=") {
                    let b = b.trim();
                    if !b.is_empty() && !detected_bins.iter().any(|x| x == b) {
                        detected_bins.push(b.to_string());
                    }
                }
            }
        }
    }

    // 若 wsl.exe 探测未拿到家目录，退回从 UNC 的 /etc/passwd 推断。
    let home_linux = home_linux
        .or_else(|| {
            std::fs::read_to_string(linux_path_to_unc(&root_unc, "/etc/passwd"))
                .ok()
                .and_then(|raw| parse_passwd_default_home(&raw))
        })
        .unwrap_or_else(|| "/root".to_string());

    let home_unc = linux_path_to_unc(&root_unc, &home_linux);

    let network_mode = if parsed.version == 1 {
        WslNetworkMode::Wsl1
    } else if mirrored {
        WslNetworkMode::Mirrored
    } else {
        WslNetworkMode::Nat
    };

    let gateway_host = match network_mode {
        WslNetworkMode::Wsl1 | WslNetworkMode::Mirrored => "127.0.0.1".to_string(),
        WslNetworkMode::Nat => route_gw
            .or_else(|| {
                std::fs::read_to_string(linux_path_to_unc(&root_unc, "/etc/resolv.conf"))
                    .ok()
                    .and_then(|raw| parse_resolv_conf_nameserver(&raw))
            })
            .unwrap_or_else(|| "127.0.0.1".to_string()),
    };

    let needs_lan_bind = network_mode == WslNetworkMode::Nat && gateway_host != "127.0.0.1";

    Some(WslDistro {
        name: parsed.name,
        is_default: parsed.is_default,
        running: parsed.running,
        version: parsed.version,
        home_linux,
        home_unc,
        root_unc,
        network_mode,
        gateway_host,
        needs_lan_bind,
        detected_bins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf16le_with_and_without_bom_as_well_as_utf8() {
        let sample = "  NAME      STATE           VERSION\r\n* Ubuntu    Running         2\r\n";
        let utf16_no_bom: Vec<u8> = sample.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut utf16_bom = vec![0xFF, 0xFE];
        utf16_bom.extend_from_slice(&utf16_no_bom);

        assert_eq!(decode_wsl_output(&utf16_no_bom), sample);
        assert_eq!(decode_wsl_output(&utf16_bom), sample);
        assert_eq!(decode_wsl_output(sample.as_bytes()), sample);
    }

    #[test]
    fn parses_wsl_list_verbose_filters_docker_and_sorts_default_first() {
        let raw = "\
  NAME                   STATE           VERSION\r\n\
  Debian                 Stopped         2\r\n\
  docker-desktop         Running         2\r\n\
  docker-desktop-data    Stopped         2\r\n\
* Ubuntu-24.04           Running         2\r\n\
  Arch Linux             Running         1\r\n";
        let list = parse_wsl_list_verbose(raw);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].name, "Ubuntu-24.04");
        assert!(list[0].is_default && list[0].running && list[0].version == 2);
        assert_eq!(list[1].name, "Arch Linux");
        assert!(!list[1].is_default && list[1].running && list[1].version == 1);
        assert_eq!(list[2].name, "Debian");
        assert!(!list[2].running);
    }

    #[test]
    fn detects_mirrored_networking_in_wslconfig() {
        let mirrored = "\
# comment
[wsl2]
memory=8GB
networkingMode = mirrored # inline comment
";
        assert!(is_mirrored_networking_config(mirrored));

        let nat = "\
[wsl2]
networkingMode=nat
[experimental]
networkingMode=mirrored
";
        assert!(!is_mirrored_networking_config(nat));
    }

    #[test]
    fn parses_default_route_and_resolv_conf_host_ip() {
        assert_eq!(
            parse_default_route_gateway("default via 172.24.16.1 dev eth0 proto kernel"),
            Some("172.24.16.1".to_string())
        );
        assert_eq!(
            parse_default_route_gateway("default via 127.0.0.1 dev lo"),
            None
        );

        let resolv = "\
# generated by WSL
nameserver 10.255.255.254
nameserver 172.28.0.1
";
        assert_eq!(
            parse_resolv_conf_nameserver(resolv),
            Some("172.28.0.1".to_string())
        );
    }

    #[test]
    fn maps_linux_home_to_unc_and_sanitizes_backup_slug() {
        let root = Path::new(r"\\wsl.localhost\Ubuntu-24.04");
        let home = linux_path_to_unc(root, "/home/alice");
        assert!(home.ends_with("alice"));
        assert!(home.to_string_lossy().contains("home"));

        assert_eq!(distro_backup_slug("Ubuntu-24.04"), "ubuntu-24.04");
        assert_eq!(distro_backup_slug("Arch Linux (Dev)"), "arch_linux__dev");
    }

    #[test]
    fn parses_passwd_default_user_home() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
alice:x:1000:1000:Alice:/home/alice:/bin/zsh
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin
";
        assert_eq!(
            parse_passwd_default_home(passwd),
            Some("/home/alice".to_string())
        );
    }
}
