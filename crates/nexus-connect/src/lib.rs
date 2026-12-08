//! `nexus-connect` —— 一键接入：把客户端（Claude Code / Codex / OpenCode / Grok CLI / Pi /
//! DeepSeek Harness）的配置文件直接改到中转 API 上。
//!
//! 接入页原来只给「复制」：用户抄一段 JSON / TOML 回自己的配置文件里。桌面应用明明就在这台
//! 机器上、拿得到那些文件，让人手抄是把最容易错的一步留给了人。这个 crate 替他改：
//!
//! - **只动我们那几个键**，其余一字不改（`claude.rs` / `codex.rs`；YAML 见 `yamlx.rs`）；文件
//!   本来就坏的（不是合法 JSON / TOML / YAML）**拒绝改**，让人自己看；
//! - **动之前先备份**到 `~/.roviix/backups/clients/<tool>/`，并记一份清单；
//! - **可撤销**：按清单把备份拷回去；文件是我们建的就删掉；清单丢了就退回「只删我们的键」。
//!   客户端自己的凭证库（`strip_only`，里面有别家的钥匙）例外：撤销时只删我们那一把。
//!
//! 它只认三个字串 —— 地址、钥匙、模型 —— 从哪个号源来、钥匙怎么取，是 Tauri 层的事；
//! 这里不依赖 gateway / shop。写进去的键与前端 `relay/snippets.ts` 里「复制」给出的一致。

mod claude;
mod codex;
mod dsh;
pub mod env;
mod fsx;
mod gemini;
mod grok;
mod kimi;
mod opencode;
mod pi;
mod qwen;
mod workbuddy;
pub mod wsl;
mod yamlx;
mod zed;

pub use claude::{ensure_onboarded as ensure_claude_onboarded, ClaudeModels, ClaudeSlot};
pub use env::{env_conflicts, env_conflicts_in_home, EnvConflict};
pub use wsl::{WslDistro, WslNetworkMode};

use nexus_core::{AppError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 一份配置里读出来的三样。各工具的 `inspect` 都交这个。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// 配置里的钥匙。只给 Tauri 层比对「是不是网关现在的口令」，不序列化出去。
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    /// `~/.claude/settings.json`
    ClaudeCode,
    /// `~/.codex/config.toml` + `~/.codex/auth.json`
    Codex,
    /// `~/.config/opencode/opencode.json`
    OpenCode,
    /// `~/.grok/config.toml`
    Grok,
    /// `~/.pi/agent/models.json` + `~/.pi/agent/settings.json`
    Pi,
    /// `~/.dsh/profiles/web/cordis.patch.yml` + `~/.dsh/.credentials.yaml`
    Dsh,
    /// `~/.gemini/settings.json` + `~/.gemini/.env`
    GeminiCli,
    /// `~/.qwen/settings.json` + `~/.qwen/.env`
    QwenCode,
    /// `~/.config/zed/settings.json`（Windows 为 `%APPDATA%\Zed\settings.json`）
    Zed,
    /// `~/.workbuddy/models.json` + `~/.codebuddy/models.json`
    WorkBuddy,
    /// `~/.kimi/config.toml`
    Kimi,
}

impl Tool {
    pub fn id(self) -> &'static str {
        match self {
            Tool::ClaudeCode => "claude",
            Tool::Codex => "codex",
            Tool::OpenCode => "opencode",
            Tool::Grok => "grok",
            Tool::Pi => "pi",
            Tool::Dsh => "dsh",
            Tool::GeminiCli => "gemini",
            Tool::QwenCode => "qwen",
            Tool::Zed => "zed",
            Tool::WorkBuddy => "workbuddy",
            Tool::Kimi => "kimi",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::ClaudeCode => "Claude Code",
            Tool::Codex => "Codex CLI",
            Tool::OpenCode => "OpenCode",
            Tool::Grok => "Grok CLI",
            Tool::Pi => "Pi",
            Tool::Dsh => "DeepSeek Harness",
            Tool::GeminiCli => "Gemini CLI",
            Tool::QwenCode => "Qwen Code",
            Tool::Zed => "Zed",
            Tool::WorkBuddy => "WorkBuddy",
            Tool::Kimi => "Kimi CLI",
        }
    }

    /// 前端用的 id（`relay/snippets.ts` 的 `Tool`）。
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Tool::ClaudeCode),
            "codex" => Some(Tool::Codex),
            "opencode" => Some(Tool::OpenCode),
            "grok" => Some(Tool::Grok),
            "pi" => Some(Tool::Pi),
            "dsh" => Some(Tool::Dsh),
            "gemini" => Some(Tool::GeminiCli),
            "qwen" => Some(Tool::QwenCode),
            "zed" => Some(Tool::Zed),
            "workbuddy" | "codebuddy" => Some(Tool::WorkBuddy),
            "kimi" | "kimi-cli" => Some(Tool::Kimi),
            _ => None,
        }
    }

    pub fn bins(self) -> &'static [&'static str] {
        match self {
            Tool::ClaudeCode => &["claude"],
            Tool::Codex => &["codex"],
            Tool::OpenCode => &["opencode"],
            Tool::Grok => &["grok"],
            Tool::Pi => &["pi"],
            Tool::Dsh => &["dsh"],
            Tool::GeminiCli => &["gemini"],
            Tool::QwenCode => &["qwen"],
            Tool::Zed => &["zed"],
            Tool::WorkBuddy => &["workbuddy", "codebuddy"],
            Tool::Kimi => &["kimi", "kimi-cli"],
        }
    }
}

/// 判断本机是否已安装该编程工具（存在配置文件 / 配置目录，或在 PATH 及常用用户 bin 目录下能找到可执行文件）。
pub fn is_installed(layout: &Layout, tool: Tool) -> bool {
    is_installed_with_bins(layout, tool, &[])
}

/// 与 [`is_installed`] 相同，但支持传入外部探到的可执行文件名列表（例如在 Windows 上从 WSL 发行版内
/// 批量 `command -v` 探得的工具清单），避免对每个工具重复拉起子进程或混入宿主机 Windows `PATH`。
pub fn is_installed_with_bins(layout: &Layout, tool: Tool, extra_bins: &[String]) -> bool {
    if tool.bins().iter().any(|bin| {
        extra_bins
            .iter()
            .any(|found| found.eq_ignore_ascii_case(bin))
    }) {
        return true;
    }
    if layout.files(tool).iter().any(|p| p.exists()) {
        return true;
    }
    let marker_dir = match tool {
        Tool::ClaudeCode => layout.home.join(".claude"),
        Tool::Codex => layout.home.join(".codex"),
        Tool::OpenCode => layout.home.join(".config").join("opencode"),
        Tool::Grok => layout.home.join(".grok"),
        Tool::Pi => layout.home.join(".pi"),
        Tool::Dsh => layout.home.join(".dsh"),
        Tool::GeminiCli => layout.home.join(".gemini"),
        Tool::QwenCode => layout.home.join(".qwen"),
        Tool::Zed => {
            if layout.posix {
                layout.home.join(".config").join("zed")
            } else {
                layout.home.join("AppData").join("Roaming").join("Zed")
            }
        }
        Tool::WorkBuddy => layout.home.join(".workbuddy"),
        Tool::Kimi => layout.home.join(".kimi"),
    };
    if marker_dir.is_dir() || (tool == Tool::WorkBuddy && layout.home.join(".codebuddy").is_dir()) {
        return true;
    }
    // Windows 上探测 WSL 发行版时（layout.posix == true），不混查宿主机 Windows PATH 或 macOS .app。
    let foreign_wsl_from_windows = cfg!(windows) && layout.posix;

    #[cfg(target_os = "macos")]
    if !foreign_wsl_from_windows {
        if tool == Tool::Zed
            && (Path::new("/Applications/Zed.app").exists()
                || layout.home.join("Applications").join("Zed.app").exists())
        {
            return true;
        }
        if tool == Tool::WorkBuddy
            && (Path::new("/Applications/WorkBuddy.app").exists()
                || Path::new("/Applications/WorkBuddy AI.app").exists()
                || layout
                    .home
                    .join("Applications")
                    .join("WorkBuddy.app")
                    .exists()
                || layout
                    .home
                    .join("Applications")
                    .join("WorkBuddy AI.app")
                    .exists())
        {
            return true;
        }
    }

    let mut search_dirs: Vec<PathBuf> = if foreign_wsl_from_windows {
        Vec::new()
    } else {
        std::env::var_os("PATH")
            .map(|raw| std::env::split_paths(&raw).collect())
            .unwrap_or_default()
    };
    for extra in [
        layout.home.join(".local").join("bin"),
        layout.home.join(".bun").join("bin"),
        layout.home.join(".npm-global").join("bin"),
        layout.home.join(".cargo").join("bin"),
    ] {
        if !search_dirs.contains(&extra) {
            search_dirs.push(extra);
        }
    }
    if !foreign_wsl_from_windows {
        for extra in [
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ] {
            if !search_dirs.contains(&extra) {
                search_dirs.push(extra);
            }
        }
    }

    let exts: &[&str] = if layout.posix {
        &[""]
    } else {
        &[".exe", ".cmd", ".bat", ""]
    };

    for bin in tool.bins() {
        for dir in &search_dirs {
            for ext in exts {
                let candidate = dir.join(format!("{bin}{ext}"));
                if candidate.is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Claude Code 把钥匙写进哪个环境变量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthEnv {
    /// `ANTHROPIC_AUTH_TOKEN`，第三方中转的默认。
    #[default]
    AuthToken,
    /// `ANTHROPIC_API_KEY`，官方 API。
    ApiKey,
}

impl AuthEnv {
    pub fn as_env(self) -> &'static str {
        match self {
            AuthEnv::AuthToken => "ANTHROPIC_AUTH_TOKEN",
            AuthEnv::ApiKey => "ANTHROPIC_API_KEY",
        }
    }
}

/// Codex 的 `wire_api`。本地网关和云端走 Responses；OpenAI Chat 供应商走 `chat`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WireApi {
    #[default]
    Responses,
    Chat,
}

impl WireApi {
    pub fn as_str(self) -> &'static str {
        match self {
            WireApi::Responses => "responses",
            WireApi::Chat => "chat",
        }
    }
}

/// 要接到哪：地址（带不带 `/v1` 都行，这里会归一）、钥匙、模型。
///
/// `claude` 给了就按它写四档（接本地网关：稳定档名 + 显示名）；没给时四档都钉成 `model`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub claude: Option<ClaudeModels>,
    pub auth_env: AuthEnv,
    pub wire_api: WireApi,
}

impl Target {
    /// 一把钥匙、一个模型，四档都钉成它，认证走 `ANTHROPIC_AUTH_TOKEN`。
    pub fn simple(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            claude: None,
            auth_env: AuthEnv::AuthToken,
            wire_api: WireApi::Responses,
        }
    }

    /// 不带 `/v1` 的根地址：Anthropic 协议填这个。
    pub fn root_url(&self) -> String {
        self.base_url
            .trim()
            .trim_end_matches('/')
            .trim_end_matches("/v1")
            .trim_end_matches('/')
            .to_string()
    }

    /// 带 `/v1`：OpenAI / Responses 协议填这个。
    pub fn v1_url(&self) -> String {
        format!("{}/v1", self.root_url())
    }
}

/// 文件都在哪。`home` 是用户目录；`backups` 是 `~/.roviix/backups/clients`。
#[derive(Debug, Clone)]
pub struct Layout {
    pub home: PathBuf,
    pub backups: PathBuf,
    /// 目标环境是否为 POSIX（macOS / Linux，以及 Windows 下的 WSL 发行版）。
    /// Windows 宿主机为 `false`；指向 WSL UNC 家目录时为 `true`，确保 Zed 等配置走 `.config/zed`。
    pub posix: bool,
}

impl Layout {
    pub fn new(home: impl Into<PathBuf>, backups: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            backups: backups.into(),
            posix: !cfg!(windows),
        }
    }

    /// 针对某个 Windows WSL 发行版构造布局：配置写进 WSL 家目录（POSIX 路径），
    /// 备份隔离落在宿主机 `<backups_root>/wsl/<distro_slug>/`，互不覆盖。
    pub fn for_wsl(
        wsl_home_unc: impl Into<PathBuf>,
        backups_root: impl AsRef<Path>,
        distro_name: &str,
    ) -> Self {
        let slug = wsl::distro_backup_slug(distro_name);
        Self {
            home: wsl_home_unc.into(),
            backups: backups_root.as_ref().join("wsl").join(slug),
            posix: true,
        }
    }

    pub fn files(&self, tool: Tool) -> Vec<PathBuf> {
        match tool {
            Tool::ClaudeCode => vec![self.home.join(".claude").join("settings.json")],
            Tool::Codex => vec![self.home.join(".codex").join("config.toml")],
            Tool::OpenCode => vec![self
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json")],
            Tool::Grok => vec![self.home.join(".grok").join("config.toml")],
            Tool::Pi => {
                let agent = self.home.join(".pi").join("agent");
                vec![agent.join("models.json"), agent.join("settings.json")]
            }
            Tool::Dsh => {
                let home = self.home.join(".dsh");
                vec![
                    home.join("profiles").join("web").join("cordis.patch.yml"),
                    home.join(".credentials.yaml"),
                ]
            }
            Tool::GeminiCli => {
                let dir = self.home.join(".gemini");
                vec![dir.join("settings.json"), dir.join(".env")]
            }
            Tool::QwenCode => {
                let dir = self.home.join(".qwen");
                vec![dir.join("settings.json"), dir.join(".env")]
            }
            Tool::Zed => {
                if self.posix {
                    vec![self.home.join(".config").join("zed").join("settings.json")]
                } else {
                    vec![self
                        .home
                        .join("AppData")
                        .join("Roaming")
                        .join("Zed")
                        .join("settings.json")]
                }
            }
            Tool::WorkBuddy => vec![
                self.home.join(".workbuddy").join("models.json"),
                self.home.join(".codebuddy").join("models.json"),
            ],
            Tool::Kimi => vec![self.home.join(".kimi").join("config.toml")],
        }
    }

    fn backup_dir(&self, tool: Tool) -> PathBuf {
        self.backups.join(tool.id())
    }

    fn manifest_path(&self, tool: Tool) -> PathBuf {
        self.backups.join(format!("{}.json", tool.id()))
    }
}

/// 某个工具此刻的配置指向哪。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Inspection {
    /// 主配置文件（Claude 的 settings.json / Codex 的 config.toml）。
    pub path: String,
    pub exists: bool,
    /// 文件里配的中转地址；没配、或配的不是我们能认的形状时为 `None`。
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// 有我们留下的接入清单 —— 也就是「可以撤销」。
    pub revertible: bool,
    /// 上次一键接入的时刻（清单里的）。
    pub applied_at: Option<String>,
    /// 配置里的钥匙。Tauri 层拿它和网关口令比对，**不出 IPC**。
    #[serde(skip)]
    pub api_key: Option<String>,
}

/// 一次接入写了哪些文件。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    pub files: Vec<AppliedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppliedFile {
    pub path: String,
    /// 之前没有这个文件，是我们建的。
    pub created: bool,
    /// 改之前拷的那份。
    pub backup: Option<String>,
}

/// 撤销的结果：哪些文件还原了、哪些删了。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Reverted {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    /// 只删掉了我们的键：没有清单 / 备份，或是客户端自己也在写的文件。
    pub stripped: Vec<String>,
}

/// 落在备份目录里的接入清单：撤销靠它。**只在第一次接入时写**——连续接入两次，第二次的
/// 「改之前」已经是我们的东西了，拿它当备份撤销等于撤了个寂寞。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    at: String,
    files: Vec<AppliedFile>,
}

fn read_manifest(layout: &Layout, tool: Tool) -> Option<Manifest> {
    let text = std::fs::read_to_string(layout.manifest_path(tool)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_manifest(layout: &Layout, tool: Tool, m: &Manifest) -> Result<()> {
    let text = serde_json::to_string_pretty(m)
        .map_err(|e| AppError::internal(format!("接入清单序列化失败：{e}")))?;
    fsx::write_atomic(&layout.manifest_path(tool), &text)
}

fn display(p: &Path) -> String {
    p.display().to_string()
}

fn file_name(p: &Path) -> Option<&str> {
    p.file_name().and_then(|s| s.to_str())
}

/// dsh 的凭证文件与 Codex 的 `auth.json`：里面有别家的钥匙或原生 OAuth `tokens`，客户端运行中也会写它。
/// 撤销时只删我们那一把，不拿接入前的备份覆盖、也不盲删整份文件。
fn strip_only(tool: Tool, path: &Path) -> bool {
    (tool == Tool::Dsh && file_name(path) == Some(".credentials.yaml"))
        || (tool == Tool::Codex && file_name(path) == Some("auth.json"))
}

pub fn inspect(layout: &Layout, tool: Tool) -> Result<Inspection> {
    let files = layout.files(tool);
    let main = &files[0];
    let text = fsx::read_opt(main)?;
    // 第二份文件（Pi 的 settings.json、dsh 的凭证）只用来补模型和钥匙：读不出来就当没有，
    // 不让整页状态跟着报错。
    let second = || files.get(1).and_then(|p| fsx::read_opt(p).ok().flatten());
    let seen = match tool {
        Tool::ClaudeCode => claude::inspect(text.as_deref()),
        Tool::Codex => codex::inspect_config(text.as_deref()),
        Tool::OpenCode => opencode::inspect(text.as_deref()),
        Tool::Grok => grok::inspect(text.as_deref()),
        Tool::Pi => pi::inspect(text.as_deref(), second().as_deref()),
        Tool::Dsh => dsh::inspect(text.as_deref(), second().as_deref()),
        Tool::GeminiCli => gemini::inspect(text.as_deref(), second().as_deref()),
        Tool::QwenCode => qwen::inspect(text.as_deref(), second().as_deref()),
        Tool::Zed => zed::inspect(text.as_deref()),
        Tool::WorkBuddy => workbuddy::inspect(text.as_deref(), second().as_deref()),
        Tool::Kimi => kimi::inspect(text.as_deref()),
    };
    let manifest = read_manifest(layout, tool);
    Ok(Inspection {
        path: display(main),
        exists: text.is_some(),
        base_url: seen.base_url,
        model: seen.model,
        revertible: manifest.is_some(),
        applied_at: manifest.map(|m| m.at),
        api_key: seen.api_key,
    })
}

/// 接入：合并 → 备份 → 原子写。所有文件先合并好再动盘：哪一份看不懂（坏文件、没法安全地改），
/// 一份都不写。写的时候某一份失败就停在那儿（已写的文件留着——它们各自完整，撤销能收回来）。
pub fn apply(layout: &Layout, tool: Tool, target: &Target) -> Result<Applied> {
    let mut written = Vec::new();
    // 已经有清单 = 之前接过：备份沿用第一次的，不再拿「我们自己写的」当备份。
    let first_time = read_manifest(layout, tool).is_none();
    let mut manifest_files = Vec::new();

    let mut planned = Vec::new();
    for path in layout.files(tool) {
        let existing = fsx::read_opt(&path)?;
        let merged = match (tool, file_name(&path)) {
            (Tool::ClaudeCode, _) => claude::merge(existing.as_deref(), target)?,
            (Tool::Codex, _) => codex::merge_config(existing.as_deref(), target)?,
            (Tool::OpenCode, _) => opencode::merge(existing.as_deref(), target)?,
            (Tool::Grok, _) => grok::merge(existing.as_deref(), target)?,
            (Tool::Pi, Some("settings.json")) => pi::merge_settings(existing.as_deref(), target)?,
            (Tool::Pi, _) => pi::merge_models(existing.as_deref(), target)?,
            (Tool::Dsh, Some(".credentials.yaml")) => {
                dsh::merge_credentials(existing.as_deref(), target)?
            }
            (Tool::Dsh, _) => dsh::merge_patch(existing.as_deref(), target)?,
            (Tool::GeminiCli, Some(".env")) => gemini::merge_env(existing.as_deref(), target)?,
            (Tool::GeminiCli, _) => gemini::merge_settings(existing.as_deref(), target)?,
            (Tool::QwenCode, Some(".env")) => qwen::merge_env(existing.as_deref(), target)?,
            (Tool::QwenCode, _) => qwen::merge_settings(existing.as_deref(), target)?,
            (Tool::Zed, _) => zed::merge(existing.as_deref(), target)?,
            (Tool::WorkBuddy, _) => workbuddy::merge(existing.as_deref(), target, &display(&path))?,
            (Tool::Kimi, _) => kimi::merge(existing.as_deref(), target)?,
        };
        planned.push((path, existing, merged));
    }

    for (path, existing, merged) in planned {
        let backup = if first_time && !strip_only(tool, &path) {
            fsx::backup(&path, &layout.backup_dir(tool))?
        } else {
            None
        };
        fsx::write_atomic(&path, &merged)?;
        let file = AppliedFile {
            path: display(&path),
            created: existing.is_none(),
            backup: backup.as_deref().map(display),
        };
        manifest_files.push(file.clone());
        written.push(file);
    }

    if first_time {
        write_manifest(
            layout,
            tool,
            &Manifest {
                at: nexus_core::now_iso(),
                files: manifest_files,
            },
        )?;
    }
    Ok(Applied { files: written })
}

/// 撤销接入。有清单：按清单还原 / 删除；没清单：把我们的键从文件里剔掉。
pub fn revert(layout: &Layout, tool: Tool) -> Result<Reverted> {
    let mut out = Reverted {
        restored: vec![],
        removed: vec![],
        stripped: vec![],
    };
    match read_manifest(layout, tool) {
        Some(m) => {
            for f in &m.files {
                let path = PathBuf::from(&f.path);
                if strip_only(tool, &path) {
                    strip_file(tool, &path, &mut out)?;
                    continue;
                }
                match &f.backup {
                    Some(b) if Path::new(b).is_file() => {
                        fsx::restore(Path::new(b), &path)?;
                        out.restored.push(f.path.clone());
                    }
                    _ if f.created => {
                        fsx::remove_if_exists(&path)?;
                        out.removed.push(f.path.clone());
                    }
                    _ => {
                        // 有过原文件、备份却不在了：退回剔键。
                        strip_file(tool, &path, &mut out)?;
                    }
                }
            }
            if tool == Tool::Codex
                && !m
                    .files
                    .iter()
                    .any(|f| file_name(Path::new(&f.path)) == Some("auth.json"))
            {
                strip_file(
                    Tool::Codex,
                    &layout.home.join(".codex").join("auth.json"),
                    &mut out,
                )?;
            }
            fsx::remove_if_exists(&layout.manifest_path(tool))?;
        }
        None => {
            for path in layout.files(tool) {
                strip_file(tool, &path, &mut out)?;
            }
            if tool == Tool::Codex {
                strip_file(
                    Tool::Codex,
                    &layout.home.join(".codex").join("auth.json"),
                    &mut out,
                )?;
            }
        }
    }
    Ok(out)
}

fn strip_file(tool: Tool, path: &Path, out: &mut Reverted) -> Result<()> {
    let Some(existing) = fsx::read_opt(path)? else {
        return Ok(());
    };
    let stripped = match (tool, file_name(path)) {
        (Tool::ClaudeCode, _) => claude::strip(&existing)?,
        (Tool::Codex, Some("auth.json")) => codex::strip_auth(&existing)?,
        (Tool::Codex, _) => codex::strip_config(&existing)?,
        (Tool::OpenCode, _) => opencode::strip(&existing)?,
        (Tool::Grok, _) => grok::strip(&existing)?,
        (Tool::Pi, Some("settings.json")) => pi::strip_settings(&existing)?,
        (Tool::Pi, _) => pi::strip_models(&existing)?,
        (Tool::Dsh, Some(".credentials.yaml")) => dsh::strip_credentials(&existing)?,
        (Tool::Dsh, _) => dsh::strip_patch(&existing)?,
        (Tool::GeminiCli, Some(".env")) => gemini::strip_env(&existing)?,
        (Tool::GeminiCli, _) => gemini::strip_settings(&existing)?,
        (Tool::QwenCode, Some(".env")) => qwen::strip_env(&existing)?,
        (Tool::QwenCode, _) => qwen::strip_settings(&existing)?,
        (Tool::Zed, _) => zed::strip(&existing)?,
        (Tool::WorkBuddy, _) => workbuddy::strip(&existing, &display(path))?,
        (Tool::Kimi, _) => kimi::strip(&existing)?,
    };
    match stripped {
        Some(text) if text == existing => {}
        Some(text) => {
            fsx::write_atomic(path, &text)?;
            out.stripped.push(display(path));
        }
        None => {
            fsx::remove_if_exists(path)?;
            out.removed.push(display(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path().join("home"), dir.path().join("backups"));
        (dir, l)
    }

    fn target(url: &str) -> Target {
        Target::simple(url, "nx-secret", "claude-sonnet-5")
    }

    #[test]
    fn target_urls_are_normalised() {
        let t = target("http://127.0.0.1:8787/v1/");
        assert_eq!(t.root_url(), "http://127.0.0.1:8787");
        assert_eq!(t.v1_url(), "http://127.0.0.1:8787/v1");
        assert_eq!(
            target("https://relay.example.com").v1_url(),
            "https://relay.example.com/v1"
        );
    }

    #[test]
    fn apply_on_a_fresh_machine_creates_files_and_revert_removes_them() {
        let (_d, l) = layout();
        let before = inspect(&l, Tool::ClaudeCode).unwrap();
        assert!(!before.exists);
        assert!(!before.revertible);

        let applied = apply(&l, Tool::ClaudeCode, &target("http://127.0.0.1:8787")).unwrap();
        assert_eq!(applied.files.len(), 1);
        assert!(applied.files[0].created);
        assert!(applied.files[0].backup.is_none());

        let after = inspect(&l, Tool::ClaudeCode).unwrap();
        assert!(after.exists);
        assert_eq!(after.base_url.as_deref(), Some("http://127.0.0.1:8787"));
        assert_eq!(after.model.as_deref(), Some("claude-sonnet-5"));
        assert!(after.revertible);
        assert!(after.applied_at.is_some());

        let r = revert(&l, Tool::ClaudeCode).unwrap();
        assert_eq!(r.removed.len(), 1);
        assert!(!l.home.join(".claude/settings.json").exists());
        assert!(!inspect(&l, Tool::ClaudeCode).unwrap().revertible);
    }

    #[test]
    fn apply_backs_up_an_existing_file_and_revert_restores_it_byte_for_byte() {
        let (_d, l) = layout();
        // 和 lib 里一样分段 join：Windows 上 `join(".codex/config.toml")` 会保留正斜杠，
        // 与 revert 回报的 `\` 路径字面不等。
        let path = l.home.join(".codex").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "# mine\nmodel_provider = \"openai\"\nmodel = \"gpt-4.1\"\n";
        std::fs::write(&path, original).unwrap();

        let applied = apply(&l, Tool::Codex, &target("http://127.0.0.1:8787")).unwrap();
        assert_eq!(applied.files.len(), 1);
        let cfg = &applied.files[0];
        assert!(!cfg.created);
        let backup = cfg.backup.as_ref().expect("原文件要有备份");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), original);
        assert!(
            !l.home.join(".codex/auth.json").exists(),
            "接入不该创建或污染 auth.json"
        );

        let now = std::fs::read_to_string(&path).unwrap();
        assert!(now.starts_with("# mine"));
        assert!(now.contains("[model_providers.nexus]"));
        let insp = inspect(&l, Tool::Codex).unwrap();
        assert_eq!(insp.base_url.as_deref(), Some("http://127.0.0.1:8787/v1"));

        // 再接一次（换云端）：不再备份，清单仍是第一次的。
        let again = apply(&l, Tool::Codex, &target("https://relay.example.com")).unwrap();
        assert!(again.files.iter().all(|f| f.backup.is_none()));
        assert_eq!(
            inspect(&l, Tool::Codex).unwrap().base_url.as_deref(),
            Some("https://relay.example.com/v1")
        );

        let r = revert(&l, Tool::Codex).unwrap();
        assert_eq!(r.restored, vec![path.display().to_string()]);
        assert!(r.removed.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!l.home.join(".codex/auth.json").exists());
    }

    #[test]
    fn codex_apply_keeps_oauth_tokens_and_revert_cleans_legacy_nexus_key() {
        let (_d, l) = layout();
        let auth_path = l.home.join(".codex").join("auth.json");
        std::fs::create_dir_all(auth_path.parent().unwrap()).unwrap();
        let oauth_only = r#"{"tokens":{"access_token":"chatgpt-jwt"}}"#;
        std::fs::write(&auth_path, oauth_only).unwrap();

        apply(&l, Tool::Codex, &target("http://127.0.0.1:8787")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            oauth_only,
            "apply 不能往 auth.json 塞 OPENAI_API_KEY"
        );

        // 模拟旧版留下的 nx- 钥匙与 OAuth tokens 共存：revert 时只剔 nx- 钥匙，保留 tokens。
        std::fs::write(
            &auth_path,
            r#"{"OPENAI_API_KEY":"nx-legacy","tokens":{"access_token":"chatgpt-jwt"}}"#,
        )
        .unwrap();
        let r = revert(&l, Tool::Codex).unwrap();
        assert_eq!(r.stripped, vec![auth_path.display().to_string()]);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert!(v.get("OPENAI_API_KEY").is_none());
        assert_eq!(v["tokens"]["access_token"], "chatgpt-jwt");
    }

    #[test]
    fn revert_without_a_manifest_only_strips_our_keys() {
        let (_d, l) = layout();
        let path = l.home.join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 像是用户照「复制」手抄进去的：没有我们的清单。
        std::fs::write(
            &path,
            r#"{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8787","ANTHROPIC_MODEL":"m","KEEP":"1"}}"#,
        )
        .unwrap();
        let r = revert(&l, Tool::ClaudeCode).unwrap();
        assert_eq!(r.stripped.len(), 1);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["env"]["KEEP"], "1");
        assert!(v["env"].get("ANTHROPIC_BASE_URL").is_none());
    }

    #[test]
    fn a_broken_config_is_left_untouched() {
        let (_d, l) = layout();
        let path = l.home.join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ definitely not json").unwrap();
        let err = apply(&l, Tool::ClaudeCode, &target("http://x")).unwrap_err();
        assert!(err.message.contains("不是合法的 JSON"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ definitely not json"
        );
        assert!(!l.backups.join("claude.json").exists(), "没写就不该留清单");
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, l) = layout();
        apply(&l, Tool::Codex, &target("http://127.0.0.1:8787")).unwrap();
        for f in l.files(Tool::Codex) {
            let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", f.display());
        }
    }

    #[test]
    fn gemini_qwen_and_zed_round_trip_apply_inspect_and_revert() {
        let (_d, l) = layout();

        // 1. Gemini CLI（settings.json + .env）
        apply(
            &l,
            Tool::GeminiCli,
            &Target::simple(
                "http://127.0.0.1:8787/client/gemini",
                "nx-gem",
                "gemini-2.5-pro",
            ),
        )
        .unwrap();
        let g = inspect(&l, Tool::GeminiCli).unwrap();
        assert_eq!(
            g.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/gemini")
        );
        assert_eq!(g.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(g.api_key.as_deref(), Some("nx-gem"));
        revert(&l, Tool::GeminiCli).unwrap();
        assert!(!inspect(&l, Tool::GeminiCli).unwrap().exists);

        // 2. Qwen Code（settings.json + .env）
        apply(
            &l,
            Tool::QwenCode,
            &Target::simple("http://127.0.0.1:8787/client/qwen", "nx-qw", "qwen3-coder"),
        )
        .unwrap();
        let q = inspect(&l, Tool::QwenCode).unwrap();
        assert_eq!(
            q.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/qwen/v1")
        );
        assert_eq!(q.model.as_deref(), Some("qwen3-coder"));
        assert_eq!(q.api_key.as_deref(), Some("nx-qw"));
        revert(&l, Tool::QwenCode).unwrap();
        assert!(!inspect(&l, Tool::QwenCode).unwrap().exists);

        // 3. Zed（带 JSONC 注释与尾随逗号的原文件逐字节备份还原）
        let zed_path = l.files(Tool::Zed).into_iter().next().unwrap();
        std::fs::create_dir_all(zed_path.parent().unwrap()).unwrap();
        let zed_orig = "// Zed settings\n{\n  \"ui_font_size\": 15,\n}\n";
        std::fs::write(&zed_path, zed_orig).unwrap();
        apply(
            &l,
            Tool::Zed,
            &Target::simple(
                "http://127.0.0.1:8787/client/zed",
                "nx-zed",
                "claude-sonnet-5",
            ),
        )
        .unwrap();
        let z = inspect(&l, Tool::Zed).unwrap();
        assert_eq!(
            z.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/zed")
        );
        assert_eq!(z.model.as_deref(), Some("claude-sonnet-5"));
        revert(&l, Tool::Zed).unwrap();
        assert_eq!(std::fs::read_to_string(&zed_path).unwrap(), zed_orig);
    }

    #[test]
    fn workbuddy_round_trip_preserves_custom_models_and_strips_cleanly() {
        let (_d, l) = layout();
        let wb_path = l.home.join(".workbuddy").join("models.json");
        std::fs::create_dir_all(wb_path.parent().unwrap()).unwrap();
        let orig = r#"{
  "models": [
    {
      "id": "my-local-qwen",
      "name": "Local Qwen",
      "vendor": "Custom",
      "url": "http://127.0.0.1:11434/v1/chat/completions"
    }
  ],
  "availableModels": ["my-local-qwen"]
}
"#;
        std::fs::write(&wb_path, orig).unwrap();

        let applied = apply(
            &l,
            Tool::WorkBuddy,
            &Target::simple(
                "http://127.0.0.1:8787/client/workbuddy",
                "nx-wb",
                "deepseek-v4-pro",
            ),
        )
        .unwrap();
        assert_eq!(applied.files.len(), 2);

        let merged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&wb_path).unwrap()).unwrap();
        assert_eq!(merged["models"].as_array().unwrap().len(), 2);
        assert_eq!(merged["models"][0]["vendor"], "Nexus");
        assert_eq!(
            merged["models"][0]["url"],
            "http://127.0.0.1:8787/client/workbuddy/v1/chat/completions"
        );
        assert_eq!(merged["models"][1]["id"], "my-local-qwen");

        let insp = inspect(&l, Tool::WorkBuddy).unwrap();
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/workbuddy/v1")
        );
        assert_eq!(insp.model.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(insp.api_key.as_deref(), Some("nx-wb"));

        // 无清单剔除场景也能只删 Nexus 条目并完整保留自定义模型
        std::fs::remove_file(l.manifest_path(Tool::WorkBuddy)).unwrap();
        let r = revert(&l, Tool::WorkBuddy).unwrap();
        assert_eq!(r.stripped.len(), 1);
        assert_eq!(r.removed.len(), 1);
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&wb_path).unwrap()).unwrap();
        assert_eq!(after["models"].as_array().unwrap().len(), 1);
        assert_eq!(after["models"][0]["id"], "my-local-qwen");
        assert!(!l.home.join(".codebuddy").join("models.json").exists());
    }

    #[test]
    fn wsl_layout_uses_posix_paths_isolates_backups_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let wsl_home = dir.path().join("wsl-ubuntu-home");
        let backups_root = dir.path().join("backups");
        std::fs::create_dir_all(&wsl_home).unwrap();

        let lay = Layout::for_wsl(&wsl_home, &backups_root, "Ubuntu-24.04");
        assert!(lay.posix);
        assert!(lay.backups.ends_with("wsl/ubuntu-24.04"));
        assert!(lay.files(Tool::Zed)[0].ends_with(".config/zed/settings.json"));

        // 通过探测出的 bin 名识别安装状态
        assert!(is_installed_with_bins(
            &lay,
            Tool::ClaudeCode,
            &["claude".to_string()]
        ));
        assert!(!is_installed_with_bins(
            &lay,
            Tool::Dsh,
            &["claude".to_string()]
        ));

        // WSL2 NAT 宿主机 IP 写入、读取与撤销全闭环
        let target = Target::simple(
            "http://172.24.16.1:8787/client/claude",
            "nx-wsl-key",
            "claude-sonnet-5",
        );
        apply(&lay, Tool::ClaudeCode, &target).unwrap();
        let insp = inspect(&lay, Tool::ClaudeCode).unwrap();
        assert_eq!(
            insp.base_url.as_deref(),
            Some("http://172.24.16.1:8787/client/claude")
        );
        assert_eq!(insp.api_key.as_deref(), Some("nx-wsl-key"));
        assert!(insp.revertible);

        let rev = revert(&lay, Tool::ClaudeCode).unwrap();
        assert_eq!(rev.removed.len(), 1);
        assert!(!wsl_home.join(".claude/settings.json").exists());
    }
}
