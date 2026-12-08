//! 退出 / 等待 / 启动 Cursor 桌面端；以及热登录（deep link）。
//!
//! **冷切**必须在 Cursor 退出后写库：它跑着的时候会用内存里的状态把我们写的覆盖回去，
//! 机器码也是启动时读一次就缓存。所以冷切顺序永远是 **退出 → 等进程真的消失 → 写 → 启动**。
//!
//! **热切**不走写库：把 `cursor://cursorAuth?route=login&…` 交给正在跑的 Cursor，
//! 由它自己的 `storeAccessRefreshToken` 更新内存与磁盘（见 `inject_login`）。
//!
//! 「等进程真的消失」不是多余的：AppleScript 的 quit 一发出就返回，此时 Cursor 还在
//! 保存会话、关 WAL。这个空档里写库，写进去的会被它的收尾覆盖掉。
//!
//! 接口做成 trait，是为了让 `nexus-switcher` 的编排逻辑能在不真的关用户编辑器的前提下
//! 被测到——那段逻辑正是最不能出错、又最难手工回归的部分。

use nexus_core::{AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// 退出动作的结果。界面按它显示「Cursor 已退出」还是「已强制结束」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuitOutcome {
    /// 动手之前它在不在跑。
    pub was_running: bool,
    /// 是否用了强制手段（优雅退出超时）。
    pub forced: bool,
}

pub trait CursorControl: Send + Sync {
    fn is_running(&self) -> Result<bool>;
    /// 优雅退出并**等到进程真的消失**；超时则强制结束。
    fn quit(&self, timeout: Duration) -> Result<QuitOutcome>;
    fn launch(&self) -> Result<()>;
    /// 热登录：把一对 token 交给**正在跑的** Cursor（deep link），由它自己
    /// `storeAccessRefreshToken`——写盘 + 刷内存缓存。这是热切的唯一入口。
    ///
    /// 调用方必须保证 Cursor 在跑；没在跑时这条路无效，应改走冷切写库。
    fn inject_login(&self, access_token: &str, refresh_token: &str) -> Result<()>;
    /// 当前客户端是否允许通过深链无重启热切。
    ///
    /// Grok Build / Cursor 3.33+ 拦截带 token 的登录深链，返回 `false`，由切号器直接走重启写库。
    fn supports_hot_login(&self) -> bool {
        true
    }
}

/// 真机实现。
#[derive(Debug, Clone, Default)]
pub struct SystemCursor {
    /// 应用本体路径。`None` 时启动走系统默认解析（macOS 的 `open -a Cursor`）。
    app: Option<PathBuf>,
}

impl SystemCursor {
    pub fn new(app: Option<PathBuf>) -> Self {
        Self { app }
    }
}

/// 主进程退了之后，helper 进程还要一小会儿才放开文件。配合 StateDb 的 2 秒 SQLite busy_timeout，
/// 等 500ms 既能稳住写入、又能把重启切号压在 2 秒以内。
const SETTLE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(150);

const MACOS_PROCESS_NAMES: [&str; 3] = ["Grok Build", "Cursor", "grok-build"];
const WINDOWS_PROCESS_IMAGES_LOWER: [&str; 4] = [
    "grok build.exe",
    "grok-build.exe",
    "grokbuild.exe",
    "cursor.exe",
];

fn pgrep_exact(name: &str) -> Result<bool> {
    let out = command("pgrep").args(["-x", name]).output()?;
    Ok(out.status.success() && !out.stdout.is_empty())
}

/// 在 macOS `.app/Contents/MacOS` 下找到主进程可执行文件名（排除隐藏文件）。
fn macos_bundle_exec_name(app: &std::path::Path) -> Option<String> {
    let dir = app.join("Contents/MacOS");
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_str()?;
        if !s.starts_with('.') && entry.path().is_file() {
            return Some(s.to_string());
        }
    }
    None
}

/// 扫描 `ps -axo comm=`，识别正在跑的 macOS 应用名（`"Grok Build"` / `"Cursor"` 等），
/// 严格只认 `.app/Contents/MacOS/` 主进程，忽略 `Contents/Frameworks/.../Helpers/` 渲染器。
///
/// 重要：Grok Build 3.33 的主进程二进制名仍是 `Cursor`（路径为
/// `/Applications/Grok Build.app/Contents/MacOS/Cursor`）。若先跑 `pgrep -x Cursor`，
/// 会误判成 `Cursor.app` 也在运行，导致 `osascript` 执行 `tell application "Cursor" to quit`
/// 时弹出「Cursor 在哪里？」或退出失败。因此必须优先以 `ps` 完整路径判别所属 `.app` 包名，
/// 只有在 `ps` 不可用时才退回 `pgrep`。
fn running_macos_apps(configured_app: Option<&std::path::Path>) -> Result<Vec<String>> {
    if let Ok(out) = command("ps").args(["-axo", "comm="]).output() {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Ok(macos_apps_from_ps(&stdout, configured_app));
        }
    }

    let mut found: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, name: &str| {
        if !list.iter().any(|x| x == name) {
            list.push(name.to_string());
        }
    };

    if let Some(app) = configured_app {
        if let Some(exec_name) = macos_bundle_exec_name(app) {
            if pgrep_exact(&exec_name)? {
                if let Some(stem) = app.file_stem().and_then(|s| s.to_str()) {
                    push_unique(&mut found, stem);
                } else {
                    push_unique(&mut found, &exec_name);
                }
            }
        }
    }
    if found.is_empty() {
        for &candidate in &["Grok Build", "Cursor"] {
            if pgrep_exact(candidate)? {
                push_unique(&mut found, candidate);
            }
        }
    }
    Ok(found)
}

/// 从 `ps -axo pid=,comm=` 提取正在运行的 Cursor / Grok Build 主进程 PID（不含 Helper）。
/// 当 macOS 自动化权限未授权导致 AppleScript `tell application ... to quit` 失败时，
/// 对主进程发 `SIGTERM` 可触发 Electron 正常退出并刷盘，避免白等 20 秒超时强杀。
fn macos_main_pids_from_ps(stdout: &str, configured_app: Option<&std::path::Path>) -> Vec<u32> {
    let custom_prefix = configured_app.map(|p| format!("{}/Contents/MacOS/", p.display()));
    let mut pids = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((pid_str, comm)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let comm = comm.trim();
        if comm.contains("/Contents/Frameworks/") || comm.contains("Helper.app/") {
            continue;
        }
        let matched = comm.contains("/Grok Build.app/Contents/MacOS/")
            || comm.contains("/Cursor.app/Contents/MacOS/")
            || custom_prefix
                .as_deref()
                .is_some_and(|prefix| comm.starts_with(prefix));
        if matched {
            if let Ok(pid) = pid_str.parse::<u32>() {
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
        }
    }
    pids
}

fn running_macos_main_pids(configured_app: Option<&std::path::Path>) -> Vec<u32> {
    match command("ps").args(["-axo", "pid=,comm="]).output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            macos_main_pids_from_ps(&stdout, configured_app)
        }
        _ => Vec::new(),
    }
}

/// 从 `ps -axo comm=` 输出提取正在运行的 `.app` 名称（纯函数，便于测试）。
fn macos_apps_from_ps(stdout: &str, configured_app: Option<&std::path::Path>) -> Vec<String> {
    let custom_prefix = configured_app.map(|p| format!("{}/Contents/MacOS/", p.display()));
    let custom_stem = configured_app
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_string);

    let mut out = Vec::new();
    let mut push = |s: &str| {
        if !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.contains("/Contents/Frameworks/") || trimmed.contains("Helper.app/") {
            continue;
        }
        if trimmed.contains("/Grok Build.app/Contents/MacOS/") {
            push("Grok Build");
        } else if trimmed.contains("/Cursor.app/Contents/MacOS/") {
            push("Cursor");
        } else if let (Some(prefix), Some(stem)) = (&custom_prefix, &custom_stem) {
            if trimmed.starts_with(prefix.as_str()) {
                push(stem);
            }
        }
    }
    out
}

impl CursorControl for SystemCursor {
    fn is_running(&self) -> Result<bool> {
        if cfg!(target_os = "macos") {
            // 用 pgrep / ps 而不是 osascript：快一个数量级，且不会触发 macOS 的
            // 「Nexus 想要控制 Cursor / Grok Build」自动化授权弹窗——那个弹窗只在真要 quit 时才该出现。
            if !running_macos_apps(self.app.as_deref())?.is_empty() {
                return Ok(true);
            }
            pgrep_exact("grok-build")
        } else if cfg!(target_os = "linux") {
            for name in crate::locate::LINUX_BIN_NAMES {
                if pgrep_exact(name)? {
                    return Ok(true);
                }
            }
            Ok(false)
        } else if cfg!(target_os = "windows") {
            // 不用 `/NH` 的纯文本：中文系统的表头和换行位置都会变。`/FO CSV` 是
            // 稳定的机器格式，一次调用同时覆盖 Cursor.exe 与 Grok Build.exe。
            let out = command("tasklist").args(["/FO", "CSV", "/NH"]).output()?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut images: Vec<String> = WINDOWS_PROCESS_IMAGES_LOWER
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            if let Some(custom) = self
                .app
                .as_deref()
                .and_then(crate::locate::windows_exe_in)
                .and_then(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().to_ascii_lowercase())
                })
            {
                if !images.contains(&custom) {
                    images.push(custom);
                }
            }
            let refs: Vec<&str> = images.iter().map(String::as_str).collect();
            Ok(csv_lists_any_process(&stdout, &refs))
        } else {
            Err(AppError::unsupported_platform(
                "检测 Cursor / Grok Build 是否在运行",
            ))
        }
    }

    fn inject_login(&self, access_token: &str, refresh_token: &str) -> Result<()> {
        let scheme = self.resolve_url_protocol();
        open_cursor_auth_login(scheme.as_deref(), access_token, refresh_token)
    }

    fn supports_hot_login(&self) -> bool {
        self.app
            .clone()
            .or_else(crate::locate::find_app)
            .as_deref()
            .map(crate::locate::app_supports_hot_login)
            .unwrap_or(true)
    }

    fn quit(&self, timeout: Duration) -> Result<QuitOutcome> {
        if !self.is_running()? {
            return Ok(QuitOutcome {
                was_running: false,
                forced: false,
            });
        }
        request_quit(self.app.as_deref())?;

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !self.is_running()? {
                std::thread::sleep(SETTLE);
                return Ok(QuitOutcome {
                    was_running: true,
                    forced: false,
                });
            }
            std::thread::sleep(POLL);
        }

        tracing::warn!("Cursor / Grok Build 没在限时内退出，强制结束");
        force_quit(self.app.as_deref())?;
        std::thread::sleep(SETTLE);
        if self.is_running()? {
            return Err(AppError::new(
                ErrorCode::CursorControl,
                "Cursor / Grok Build 无法结束，切号已中止。",
            )
            .with_hint("手动退出编辑器后重试。你的登录态没有被改动。"));
        }
        Ok(QuitOutcome {
            was_running: true,
            forced: true,
        })
    }

    fn launch(&self) -> Result<()> {
        let status = if cfg!(target_os = "macos") {
            match self.app.clone().or_else(crate::locate::find_app) {
                Some(app) => command("open").arg("-a").arg(app).status(),
                None => {
                    let first = command("open").args(["-a", "Grok Build"]).status();
                    match first {
                        Ok(st) if st.success() => Ok(st),
                        _ => command("open").args(["-a", "Cursor"]).status(),
                    }
                }
            }
        } else if cfg!(target_os = "windows") {
            // 直接 spawn 那个 exe，不经 `cmd /C start`：后者对路径里的空格和引号
            // 极其敏感（`C:\Program Files\...` 或 `Grok Build.exe` 会被 `start` 当成窗口标题），
            // 而且会闪一个控制台窗口。
            let resolved_dir = self.app.clone().or_else(crate::locate::find_app);
            if let Some(exe) = resolved_dir
                .as_deref()
                .and_then(crate::locate::windows_exe_in)
            {
                command(&exe).spawn().map(|_| Default::default())
            } else {
                let mut last_err = None;
                let mut launched = false;
                for name in crate::locate::WINDOWS_EXE_NAMES {
                    match command(name).spawn() {
                        Ok(_) => {
                            launched = true;
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                if launched {
                    Ok(Default::default())
                } else {
                    Err(last_err.unwrap_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "no editor executable")
                    }))
                }
            }
        } else {
            let resolved_dir = self.app.clone().or_else(crate::locate::find_app);
            if let Some(bin) = resolved_dir
                .as_deref()
                .and_then(crate::locate::linux_bin_in)
            {
                command(&bin).spawn().map(|_| Default::default())
            } else {
                let mut last_err = None;
                let mut launched = false;
                for name in crate::locate::LINUX_BIN_NAMES {
                    match command(name).spawn() {
                        Ok(_) => {
                            launched = true;
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                if launched {
                    Ok(Default::default())
                } else {
                    Err(last_err.unwrap_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "no editor binary")
                    }))
                }
            }
        }?;
        if status.success() {
            Ok(())
        } else {
            Err(
                AppError::new(ErrorCode::CursorControl, "启动 Cursor / Grok Build 失败。")
                    .with_hint("登录态已经切好了，手动打开编辑器即可，不需要重新切换。"),
            )
        }
    }
}

impl SystemCursor {
    fn resolve_url_protocol(&self) -> Option<String> {
        if let Some(app) = &self.app {
            if let Some(proto) = crate::locate::url_protocol_in(app) {
                return Some(proto);
            }
        }
        crate::locate::find_app()
            .as_deref()
            .and_then(crate::locate::url_protocol_in)
    }
}

/// 起一个不弹控制台窗口的子进程。
///
/// Windows 上从 GUI 程序 spawn 控制台程序（tasklist / taskkill）会闪一个黑框；
/// 切号一次要轮询好几遍 `is_running`，那就是连闪几次。`CREATE_NO_WINDOW` 压掉它。
fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `tasklist /FO CSV /NH` 的输出里，第一列（映像名）是否命中任一给定进程。
///
/// 过滤器没匹配到任何进程时 tasklist 会打一句「信息: 没有运行的任务…」而**不是**空输出，
/// 所以不能只判断非空；按 CSV 第一列比对才不会把那句提示当成命中。
fn csv_lists_any_process(stdout: &str, images_lower: &[&str]) -> bool {
    stdout.lines().any(|line| {
        line.trim_start()
            .strip_prefix('"')
            .and_then(|rest| rest.split('"').next())
            .is_some_and(|name| {
                images_lower
                    .iter()
                    .any(|wanted| name.eq_ignore_ascii_case(wanted))
            })
    })
}

#[cfg(test)]
fn csv_lists_process(stdout: &str, image_lower: &str) -> bool {
    csv_lists_any_process(stdout, &[image_lower])
}

/// 优雅退出：只对当前真在运行的客户端发退出通知，避免 macOS 误拉起未运行的另一个客户端或弹多余授权。
fn request_quit(configured_app: Option<&std::path::Path>) -> Result<()> {
    if cfg!(target_os = "macos") {
        let running = running_macos_apps(configured_app).unwrap_or_default();
        let mut any_osascript_failed = running.is_empty();
        for app_name in running {
            let safe_name = app_name.replace('\\', "\\\\").replace('"', "\\\"");
            let ok = command("osascript")
                .args(["-e", &format!(r#"tell application "{safe_name}" to quit"#)])
                .output()
                .is_ok_and(|out| out.status.success());
            if !ok {
                any_osascript_failed = true;
            }
        }
        // 若未授权 AppleEvents 自动化权限，osascript 会立刻失败；退回给主进程发 SIGTERM，
        // Electron 会正常收尾并刷盘，不必白等 20 秒超时强杀。
        if any_osascript_failed {
            for pid in running_macos_main_pids(configured_app) {
                let _ = command("kill").args(["-TERM", &pid.to_string()]).output();
            }
        }
        Ok(())
    } else if cfg!(target_os = "windows") {
        // `/T` 连子进程一起收：客户端是 Electron，渲染进程和 extension host / agent-host 都是
        // 独立进程，只关主进程的话它们还攥着 state.vscdb 的文件锁，随后写库就会撞上
        // SQLITE_BUSY，或者写完又被它们的收尾覆盖掉。
        for exe in crate::locate::WINDOWS_EXE_NAMES {
            let _ = command("taskkill").args(["/IM", exe, "/T"]).output();
        }
        if let Some(custom) = configured_app
            .and_then(crate::locate::windows_exe_in)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        {
            if !crate::locate::WINDOWS_EXE_NAMES.contains(&custom.as_str()) {
                let _ = command("taskkill").args(["/IM", &custom, "/T"]).output();
            }
        }
        Ok(())
    } else if cfg!(target_os = "linux") {
        for name in crate::locate::LINUX_BIN_NAMES {
            let _ = command("pkill").args(["-x", name]).output();
        }
        Ok(())
    } else {
        Err(AppError::unsupported_platform("退出 Cursor / Grok Build"))
    }
}

fn force_quit(configured_app: Option<&std::path::Path>) -> Result<()> {
    if cfg!(target_os = "windows") {
        for exe in crate::locate::WINDOWS_EXE_NAMES {
            let _ = command("taskkill").args(["/F", "/T", "/IM", exe]).output();
        }
        if let Some(custom) = configured_app
            .and_then(crate::locate::windows_exe_in)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        {
            if !crate::locate::WINDOWS_EXE_NAMES.contains(&custom.as_str()) {
                let _ = command("taskkill")
                    .args(["/F", "/T", "/IM", &custom])
                    .output();
            }
        }
    } else if cfg!(target_os = "linux") {
        for name in crate::locate::LINUX_BIN_NAMES {
            let _ = command("pkill").args(["-9", "-x", name]).output();
        }
    } else {
        for name in MACOS_PROCESS_NAMES {
            let _ = command("pkill").args(["-9", "-x", name]).output();
        }
        if let Some(exec_name) = configured_app.and_then(macos_bundle_exec_name) {
            if !MACOS_PROCESS_NAMES.contains(&exec_name.as_str()) {
                let _ = command("pkill").args(["-9", "-x", &exec_name]).output();
            }
        }
    }
    Ok(())
}

/// 拼官方登录 deep link：优先用客户端 `product.json` 里的 `urlProtocol`（如 `grok-build` 或 `cursor`）。
///
/// 形状来自 `workbench.desktop.main.js` 实测：
/// `urlService` 在 `scheme ∈ {control, cursor, urlProtocol}` 且
/// `authority === "cursorAuth"` 时把 query 交给 `handleAuth`；
/// `route=login` 且带齐 access/refresh 时走 `storeAccessRefreshToken`。
/// **没有额外签名校验**——token 本身就是凭证。
fn build_auth_login_url(
    scheme: Option<&str>,
    access_token: &str,
    refresh_token: &str,
) -> Result<String> {
    if access_token.is_empty() || refresh_token.is_empty() {
        return Err(AppError::new(
            ErrorCode::ProfileIncomplete,
            "热登录需要 accessToken 和 refreshToken。",
        ));
    }
    let proto = scheme
        .map(str::trim)
        .filter(|s| crate::locate::is_valid_url_scheme(s))
        .unwrap_or("cursor");
    Ok(format!(
        "{proto}://cursorAuth?route=login&accessToken={}&refreshToken={}",
        percent_encode(access_token),
        percent_encode(refresh_token)
    ))
}

fn open_cursor_auth_login(
    scheme: Option<&str>,
    access_token: &str,
    refresh_token: &str,
) -> Result<()> {
    let proto = scheme
        .map(str::trim)
        .filter(|s| crate::locate::is_valid_url_scheme(s))
        .unwrap_or("cursor");
    let url = build_auth_login_url(Some(proto), access_token, refresh_token)?;
    open_url_scheme(&url, proto)
}

fn open_url_scheme(url: &str, proto: &str) -> Result<()> {
    // Windows 不走 `cmd /C start`：登录深链的 query 里有 `&`，Rust 只给含空格的参数加引号，
    // 于是 cmd 把它当命令分隔符——`start` 只收到 `…?route=login`，后面的
    // `accessToken=…` / `refreshToken=…` 被当成两条不存在的命令执行，exit code 1。
    // Cursor 收到的是一条没有 token 的深链，什么也不做；我们这边报「打开深链失败」。
    // ShellExecuteW 把 URL 当数据而不是命令行文本，不存在这层解析。
    #[cfg(windows)]
    {
        let _ = proto;
        return shell_execute_url(url);
    }

    #[allow(unreachable_code)]
    let result = if cfg!(target_os = "macos") {
        command("open").arg(url).status()
    } else if cfg!(target_os = "linux") {
        command("xdg-open").arg(url).status()
    } else {
        return Err(AppError::unsupported_platform(
            "打开 Grok Build 桌面端（Cursor）登录深链",
        ));
    };
    let hint = format!("确认 Grok Build 桌面端（或 Cursor）已安装且 `{proto}://` 协议已注册。");
    match result {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(AppError::new(
            ErrorCode::CursorControl,
            format!("打开桌面端深链失败（exit {status}）。"),
        )
        .with_hint(hint)),
        Err(err) => Err(AppError::new(
            ErrorCode::CursorControl,
            format!("打不开桌面端深链：{err}"),
        )
        .with_hint(hint)),
    }
}

/// 用 `ShellExecuteW(open)` 打开一个 URL scheme，等价于用户双击了这条链接。
///
/// 直接 `#[link]` shell32 而不是引入 windows-sys：只用这一个函数，不值得多一棵依赖树。
#[cfg(windows)]
fn shell_execute_url(url: &str) -> Result<()> {
    use std::ptr::null;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    const SW_SHOWNORMAL: i32 = 1;
    // 返回值 > 32 表示成功；≤ 32 是错误码（Win32 约定）。
    const SE_ERR_NOASSOC: isize = 31;
    const SE_ERR_ACCESSDENIED: isize = 5;

    let verb = wide("open");
    let file = wide(url);
    let code = unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if code > 32 {
        return Ok(());
    }
    let hint = match code {
        SE_ERR_NOASSOC => {
            "这台机器没有注册 `cursor://` 协议。重装或重新打开一次 Cursor 通常会补上注册。"
        }
        SE_ERR_ACCESSDENIED => "系统拒绝了打开协议链接。检查是否有安全软件拦截了 `cursor://`。",
        _ => "确认 Cursor 已安装且 `cursor://` 协议已注册。",
    };
    Err(AppError::new(
        ErrorCode::CursorControl,
        format!("打开 Cursor 深链失败（ShellExecute 返回 {code}）。"),
    )
    .with_hint(hint))
}

/// RFC 3986 unreserved 原样保留，其余百分号编码。JWT / refresh token 里的
/// `+` `/` `=` 都必须编码，否则 deep link 的 query 会被截断。
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod encode_tests {
    use super::percent_encode;

    #[test]
    fn percent_encode_leaves_jwt_safe_chars_and_encodes_the_rest() {
        assert_eq!(percent_encode("abc-._~"), "abc-._~");
        assert_eq!(percent_encode("a+b/c="), "a%2Bb%2Fc%3D");
        assert_eq!(percent_encode("x y"), "x%20y");
    }
}

/// 测试替身。开 `testing` 特性才编进来，发布构建里不存在。
#[cfg(feature = "testing")]
pub mod testing {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// 热登录时写入磁盘的回调。测试 harness 挂上「把 token 写进 state.vscdb」，
    /// 模拟 Cursor 收到 deep link 后自己 `storeAccessRefreshToken`。
    pub type InjectHandler = Arc<dyn Fn(&str, &str) + Send + Sync>;

    /// 记录被调用过什么的假 Cursor。用来验证切号编排的**顺序**——
    /// 那是整个应用里最不能错、又最难手工回归的一段。
    #[derive(Default)]
    pub struct FakeCursor {
        running: AtomicBool,
        pub quits: AtomicUsize,
        pub launches: AtomicUsize,
        pub injects: AtomicUsize,
        /// 设成 true 时 `quit` 报错，用来测「卡在退出这一步」的路径。
        pub quit_fails: AtomicBool,
        /// 设成 true 时 `launch` 报错，用来测「已切好但没起来」的路径。
        pub launch_fails: AtomicBool,
        /// 设成 true 时 `inject_login` 报错。
        pub inject_fails: AtomicBool,
        /// 设成 true 时 `supports_hot_login` 返回 false（模拟 Grok Build 3.33+ 拦截带 token 的深链）。
        pub hot_login_unsupported: AtomicBool,
        on_inject: Mutex<Option<InjectHandler>>,
    }

    impl std::fmt::Debug for FakeCursor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeCursor")
                .field("running", &self.running.load(Ordering::SeqCst))
                .field("quits", &self.quit_count())
                .field("launches", &self.launch_count())
                .field("injects", &self.inject_count())
                .finish()
        }
    }

    impl FakeCursor {
        pub fn running() -> Self {
            let f = Self::default();
            f.running.store(true, Ordering::SeqCst);
            f
        }

        pub fn stopped() -> Self {
            Self::default()
        }

        pub fn quit_count(&self) -> usize {
            self.quits.load(Ordering::SeqCst)
        }

        pub fn launch_count(&self) -> usize {
            self.launches.load(Ordering::SeqCst)
        }

        pub fn inject_count(&self) -> usize {
            self.injects.load(Ordering::SeqCst)
        }

        pub fn fail_quit(&self) {
            self.quit_fails.store(true, Ordering::SeqCst);
        }

        pub fn fail_launch(&self) {
            self.launch_fails.store(true, Ordering::SeqCst);
        }

        pub fn fail_inject(&self) {
            self.inject_fails.store(true, Ordering::SeqCst);
        }

        pub fn disable_hot_login(&self) {
            self.hot_login_unsupported.store(true, Ordering::SeqCst);
        }

        /// 挂上「收到热登录时把 token 落到盘上」的回调。
        pub fn on_inject(&self, handler: InjectHandler) {
            *self.on_inject.lock().expect("inject lock") = Some(handler);
        }
    }

    impl CursorControl for FakeCursor {
        fn is_running(&self) -> Result<bool> {
            Ok(self.running.load(Ordering::SeqCst))
        }

        fn quit(&self, _timeout: Duration) -> Result<QuitOutcome> {
            if self.quit_fails.load(Ordering::SeqCst) {
                return Err(AppError::new(ErrorCode::CursorControl, "假装退不掉"));
            }
            self.quits.fetch_add(1, Ordering::SeqCst);
            let was_running = self.running.swap(false, Ordering::SeqCst);
            Ok(QuitOutcome {
                was_running,
                forced: false,
            })
        }

        fn launch(&self) -> Result<()> {
            if self.launch_fails.load(Ordering::SeqCst) {
                return Err(AppError::new(ErrorCode::CursorControl, "假装起不来"));
            }
            self.launches.fetch_add(1, Ordering::SeqCst);
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn inject_login(&self, access_token: &str, refresh_token: &str) -> Result<()> {
            if self.inject_fails.load(Ordering::SeqCst) {
                return Err(AppError::new(ErrorCode::CursorControl, "假装深链打不开"));
            }
            self.injects.fetch_add(1, Ordering::SeqCst);
            if let Some(handler) = self.on_inject.lock().expect("inject lock").as_ref() {
                handler(access_token, refresh_token);
            }
            Ok(())
        }

        fn supports_hot_login(&self) -> bool {
            !self.hot_login_unsupported.load(Ordering::SeqCst)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecting_a_running_cursor_does_not_error_on_this_platform() {
        // 真机上跑：不断言结果（取决于用户此刻有没有开 Cursor），只断言不报错。
        // 这一条挡住的是命令名写错、参数写错这类低级错误。
        if cfg!(any(
            target_os = "macos",
            target_os = "windows",
            target_os = "linux"
        )) {
            assert!(SystemCursor::default().is_running().is_ok());
        }
    }

    #[test]
    fn tasklist_csv_is_read_by_column_not_by_substring() {
        // 真实命中（Cursor 与 Grok Build 皆识别）。
        assert!(csv_lists_process(
            "\"Cursor.exe\",\"12345\",\"Console\",\"1\",\"420,000 K\"\r\n",
            "cursor.exe"
        ));
        assert!(csv_lists_any_process(
            "\"Grok Build.exe\",\"23456\",\"Console\",\"1\",\"380,000 K\"\r\n",
            &WINDOWS_PROCESS_IMAGES_LOWER
        ));
        // 没匹配到时 tasklist 打的是这句话，不是空输出 —— 它里面也含 "Cursor.exe"，
        // 用 `contains` 判断就会把「没在跑」读成「在跑」。
        assert!(!csv_lists_process(
            "信息: 没有运行的任务匹配指定标准: IMAGENAME eq Cursor.exe\r\n",
            "cursor.exe"
        ));
        assert!(!csv_lists_process("", "cursor.exe"));
        // 别的进程的命令行里提到它也不算。
        assert!(!csv_lists_process(
            "\"other.exe\",\"1\",\"Console\",\"1\",\"Cursor.exe\"\r\n",
            "cursor.exe"
        ));
    }

    #[test]
    fn macos_ps_detects_both_cursor_and_grok_build_while_ignoring_helpers() {
        let ps = "\
/Applications/Grok Build.app/Contents/Frameworks/Grok Build Helper (Renderer).app/Contents/MacOS/Grok Build Helper (Renderer)\n\
/Applications/Grok Build.app/Contents/MacOS/Cursor\n\
/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper\n";
        assert_eq!(
            macos_apps_from_ps(ps, None),
            vec!["Grok Build"],
            "Grok Build 3.33 内部二进制叫 Cursor，但包名必须是 Grok Build 且不能混入 Cursor"
        );

        let helper_only = "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper\n";
        assert!(macos_apps_from_ps(helper_only, None).is_empty());

        let pid_ps = "\
  101 /Applications/Grok Build.app/Contents/MacOS/Cursor\n\
  102 /Applications/Grok Build.app/Contents/Frameworks/Cursor Helper (Renderer).app/Contents/MacOS/Cursor Helper (Renderer)\n\
  103 /usr/bin/zsh\n";
        assert_eq!(macos_main_pids_from_ps(pid_ps, None), vec![101]);
    }

    #[test]
    fn auth_login_deep_link_honors_custom_url_protocol_and_falls_back_to_cursor() {
        let grok = build_auth_login_url(Some("grok-build"), "at+1", "rt/2=").unwrap();
        assert_eq!(
            grok,
            "grok-build://cursorAuth?route=login&accessToken=at%2B1&refreshToken=rt%2F2%3D"
        );

        let fallback = build_auth_login_url(None, "at", "rt").unwrap();
        assert!(fallback.starts_with("cursor://cursorAuth?route=login&"));

        let unsafe_scheme = build_auth_login_url(Some("bad scheme!"), "at", "rt").unwrap();
        assert!(unsafe_scheme.starts_with("cursor://cursorAuth?route=login&"));

        assert!(build_auth_login_url(Some("grok-build"), "", "rt").is_err());
    }

    #[test]
    fn quit_on_a_stopped_cursor_is_a_no_op() {
        // 用假的验证契约：没在跑时不该去动任何进程。
        #[derive(Default)]
        struct NotRunning;
        impl CursorControl for NotRunning {
            fn is_running(&self) -> Result<bool> {
                Ok(false)
            }
            fn quit(&self, _t: Duration) -> Result<QuitOutcome> {
                Ok(QuitOutcome {
                    was_running: false,
                    forced: false,
                })
            }
            fn launch(&self) -> Result<()> {
                Ok(())
            }
            fn inject_login(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
        }
        let outcome = NotRunning.quit(Duration::from_secs(1)).unwrap();
        assert!(!outcome.was_running && !outcome.forced);
    }
}
