<div align="center">

<img src="apps/desktop/src-tauri/icons/128x128@2x.png" width="96" alt="Roviix Nexus Logo" />

# Nexus

**把你手头所有国内外 AI 订阅号与 API Key，合成一个本机通用接口**

零 Node / Bun / Python 外部依赖 · ~12 MB 原生客户端 · 18 大平台原生直连 · 12 款编程工具（含 Windows WSL）一键接入 · 免公网 IP 加密共享

[![Release](https://img.shields.io/github/v/release/roviix/nexus?include_prereleases&sort=semver&style=flat-square)](https://github.com/roviix/nexus/releases/latest)
[![CI](https://img.shields.io/github/actions/workflows/ci.yml/badge.svg?style=flat-square)](https://github.com/roviix/nexus/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](./LICENSE)
![Platform](https://img.shields.io/badge/Platform-macOS%20%7C%20Windows%20%2B%20WSL%20%7C%20Linux%20(nexusd)-lightgrey?style=flat-square)
[![Website](https://img.shields.io/badge/Docs%20%26%20Web-roviix.github.io%2Fnexus-0f172a?style=flat-square)](https://roviix.github.io/nexus/zh/)

[**📥 下载最新版 (macOS / Windows)**](https://github.com/roviix/nexus/releases/latest) · [**🌐 官网概览**](https://roviix.github.io/nexus/zh/) · [**📦 发布与公证指南**](./docs/RELEASE.md) · **中文** · [English](./README.en.md)

<br/>

<a href="https://github.com/roviix/nexus/releases/latest">
  <img src="docs/images/channels.png" width="850" alt="Roviix Nexus 通道、子密钥与共享网络界面" style="border-radius: 10px; box-shadow: 0 8px 30px rgba(0,0,0,0.25);" />
</a>

</div>

---

## ⚡ 一行命令安装

**macOS（Apple Silicon & Intel 通用包，自动校验 SHA256 并装入 `/Applications`）：**

```bash
curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh
```

**Windows（PowerShell，自动下载校验 64 位安装包）：**

```powershell
irm https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.ps1 | iex
```

> 国内网络可按需加下载加速前缀：`NEXUS_MIRROR=https://ghfast.top/ curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh`  
> Linux 服务器 / NAS / Docker 无头部署见下文 [`nexusd` 服务端部署](#-无头服务端-nexusdlinux--docker)。

---

## 💡 三步用起来：`账号 → 通道 → 接入`

很多开发者同时付了 ChatGPT、Claude、Cursor、Kiro、GitHub Copilot 或豆包、智谱、Kimi 等订阅费，却在用 **Claude Code**、**Codex CLI**、**Cursor / Grok Build**、**Gemini CLI**、**Zed** 或 **WSL 终端** 时各自为战——要么另买按量 API Key，要么撞上限流（429）手忙脚乱换号、改配置。

Nexus 把整件事收拢成最直白的三步，全部运行在你自己电脑上（无云端账号、零遥测上报）：

1. **添加账号**：网页登录、扫码或一键扫描本机已有客户端登录态，把国内外 18 个平台账号和自定义 API Key 收进本地库。
2. **归入通道**：每个平台自带默认通道，也可以按工作/个人新建通道；一个号撞上限流或额度见底，毫秒级切到通道里下一个可用号，默认粘住当前号保住上下文缓存。
3. **一键接入**：在「接入」页点一下，Nexus 自动备份原配置并把 12 款主流编程工具（含 Windows 下的 Ubuntu / Debian 等 WSL 发行版）指到本地网关（默认 `127.0.0.1:8787`），随时可一键还原。

---

## ✨ 为什么开发者选 Nexus

- **全套餐一池通用，单端口五协议互通**  
  同一个本地端口同时承接 **OpenAI Chat**、**OpenAI Responses**、**Anthropic Messages**、**Google Gemini (`/v1beta`)** 与 **Ollama (`/api/*`)** 五种接口（含流式输出、思考强度档位、提示词缓存、跨协议工具调用清洗与文生图），任何订阅都能给任何客户端用。
- **12 款编程工具 + Windows WSL 自动发现**  
  支持 **Cursor / Grok Build IDE**、**Claude Code**（支持 Sonnet / Opus / Haiku / Fable 四档分派）、**Codex CLI**、**Gemini CLI**、**OpenCode**、**Zed**、**Qwen Code**、**Grok CLI**、**WorkBuddy**、**Kimi CLI**、**Pi**、**DeepSeek Harness** 一键配置与备份还原。在 Windows 上会自动发现已安装的 WSL 发行版（Ubuntu / Debian / Arch 等），识别 WSL 1 / 镜像网络 / WSL 2 NAT 网络并自动配置可达网关地址与监听端口。
- **Cursor / Grok Build 零改包双轨接管 + 新版桌面切号**  
  - **零字节改包接入**：通过官方 `--test-backend-url` 在本机直接接管 Cursor / Grok Build 面板，免修改安装包、跨升级不失效，既能用本地号池直通原生功能，也能把外部模型（Claude / ChatGPT / Kiro / Gemini / 国内编码模型）直接塞进 Composer 跑本地终端与文件编辑。
  - **桌面切号（兼容 3.33+）**：兼容新版 Grok Build / Cursor 3.33+ 的加密存储格式（`cursor-safe-storage:v1:`），自动识别新版深链限制并走平滑重启写库，切前自动备份、随时还原、可选独立机器码。
- **免公网 IP 加密共享（Nexus Mesh）**  
  把家里台式机的闲置通道借给笔记本或信任的同伴：生成一次性 16 位配对码（10 分钟有效、用后即焚），经单 443 端口端到端加密（`Noise_X`）直连，你的原始登录凭证永远不出本机，中继服务器只能看到密文。详见 [docs/MESH.md](./docs/MESH.md)。
- **子密钥与本地用量账本**  
  按需签发多把 `nx-...` 子密钥，独立限定可用通道、美元预算上限、每分钟请求数与渠道费率倍率，支持生成对账单和手机扫码接入。
- **纯原生轻量，常驻菜单栏**  
  全 Rust + Tauri v2 实现，安装包约 **12 MB**，无需安装 Node、Bun 或 Python；支持系统菜单栏（托盘）常驻，关闭窗口后网关仍在后台安静运行。

<div align="center">
  <img src="docs/images/accounts.png" width="800" alt="Nexus 多平台账号池与额度概览" style="border-radius: 8px;" />
</div>

---

## 🧩 支持的 18 个原生平台与 12 款编程工具

### 国际平台（8 个）

| 平台 | 接入方式 | 能力亮点 |
| :--- | :--- | :--- |
| **ChatGPT (Codex)** | 浏览器登录 / Session 批量导入 | 直连 Codex 后端，支持 GPT-5 / GPT-6 全系、Responses 与文生图 |
| **Claude** | 浏览器登录 / 凭证导入 | 原生 Anthropic 协议、思考流、缓存断点、多工作空间识别与原生 TLS 握手 |
| **Cursor / Grok Build** | 浏览器登录 / Refresh Token / `crsr_` | 零改包双轨原生接管、3.33+ 桌面切号器与文生图 |
| **Kiro** | AWS SSO 登录 / 本机缓存导入 | 主流旗舰编程模型高并发接力、多区域凭证自动合并续期 |
| **Google Antigravity** | 浏览器登录 / 凭证导入 + 切号 | Gemini 与 Claude / GPT 多分桶额度追踪、本地切号与跨家族思考签名隔离 |
| **Google Gemini Web** | 网页会话导入 | 网页端对话推理与原生图片生成桥接 |
| **Grok (xAI)** | 账号登录 / Refresh Token | 长上下文深度推理与 Grok CLI 对接 |
| **GitHub Copilot** | GitHub.com / 企业域名设备码 / 本机 VS Code 导入 | 短效票据自动续期、多轮工具请求节省高级配额、双端点兼容 |

### 国内平台与云端工作台（10 个）

| 平台 | 接入方式 | 能力亮点 |
| :--- | :--- | :--- |
| **豆包 / 豆包工作** | 手机扫码 / 本机桌面端读取 / 网页导入 | 工作模式主力模型（DeepSeek / GLM / Kimi / 豆包）+ 日常免费对话、签到与工具流 |
| **腾讯 WorkBuddy / CodeBuddy** | 浏览器登录 / 本机客户端扫描 / 密钥导入 | 同时支持国内版与国际版、动态模型目录与余量查询 |
| **智谱 ZCode** | 浏览器免贴登录 / `~/.zcode` 导入 | 个人与团队池分离、5 小时 / 7 天窗口额度监控与赠送额度领取 |
| **阿里 Qoder / 千问办公** | 四站浏览器免贴登录 / 本机导入 / PAT | 覆盖国际站、国内站、企业站与千问办公，令牌自动续期 |
| **Kimi Work** | 本机 Kimi 桌面端读取 / 凭证导入 | 会员自动续期、月度额度查看、`-fast` 快速模式与全工具参数清洗 |
| **MiniMax Code** | 国内站 / 国际站网页验证码一键登录 | 5 小时 / 7 天窗口与积分余量监控，直连 MiniMax-M3 系列 |
| **阶跃星辰 StepCode** | 网页登录 / 本机客户端导入 / 密钥粘贴 | 国内 / 国际套餐与按量四档站点全覆盖，到期自动避让换号 |
| **美团妙手 (CatPaw)** | 网页登录 / 本机桌面端读取 / 凭证粘贴 | 积分余量与刷新时间查看、多轮房间自动衔接，支持 LongCat / GLM / DeepSeek |
| **Trae（国内 / 国际）** | 浏览器登录 / 本机客户端导入 | 覆盖 `trae.cn` 与 `trae.ai` 个人及企业席位、积分查询与国内版每日签到 |
| **Tabbit / Amazon Quick** | 本机 Tabbit 浏览器读取 / Quick 两步登录 | 纯内置直连（零外部脚本），支持额度查询、签到与窗口耗尽自动切号 |

> **另支持自定义 API Key 供应商**：内置 OpenRouter、火山方舟、阿里云百炼、智谱 GLM、Kimi、MiniMax、阶跃星辰、硅基流动、本机 Ollama、LM Studio 等预设，兼容任意 OpenAI / Anthropic / Gemini 接口（支持 `sub2api` / `CPA` 凭证包互导）。

### 下游一键接入工具（12 款 + Windows WSL）

- **编辑器 / IDE**：Cursor / Grok Build IDE（零改包原生接管）、Zed、WorkBuddy / CodeBuddy
- **终端编程工具**：Claude Code、Codex CLI、Gemini CLI、OpenCode、Qwen Code、Grok CLI、Kimi CLI、Pi、DeepSeek Harness (`dsh`)
- **Windows WSL**：在 Windows 宿主机打开「接入」页即可自动发现 Ubuntu / Debian / Arch 等 WSL 发行版，一键把配置写进 WSL 家目录并自动打通宿主机网关。
- **其他工具与 SDK**：Cline、Chatbox、Cherry Studio、NextChat、手机扫码接入，以及任意 OpenAI / Anthropic / Gemini SDK。

<div align="center">
  <img src="docs/images/connect.png" width="800" alt="Nexus 一键接入与移动端扫码配置" style="border-radius: 8px;" />
</div>

---

## 🖥️ 无头服务端 `nexusd`（Linux / Docker）

在云服务器、NAS 或无桌面 Linux 开发机上，单二进制 `nexusd` 同时提供推理网关（`:8787`）与内嵌 Web 管理台（`:8788`）：

```bash
# Docker Compose 一键启动（含内嵌 Web 管理控制台）
docker compose -f deploy/docker-compose.server.yml up -d --build

# 或直接使用 nexusd CLI
nexusd serve --bind 127.0.0.1 --port 8787 --admin-port 8788
nexusd admin-token                       # 查看 Web 管理台登录口令
nexusd service install                   # 注册为 Linux systemd / macOS launchd 自启服务
nexusd cursor connect --url http://127.0.0.1:8787 --shim
```

普通 API 调用示例：

```bash
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $NEXUS_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "claude-sonnet-4-5",
    "messages": [{"role": "user", "content": "你好，Nexus！"}]
  }'
```

---

<details>
<summary>🛠️ 从源码构建、本地公证与仓库结构（点击展开）</summary>

### 环境要求
- **Node.js** >= 22
- **Rust** >= 1.85 stable
- **Tauri v2** 系统前置依赖（见 [Tauri Prerequisites](https://v2.tauri.app/start/prerequisites/)）

### 常用命令
```bash
git clone https://github.com/roviix/nexus.git
cd nexus

# 桌面端开发热重载
cd apps/desktop && npm ci && npm run dev

# macOS 本机签名打包并安装到 /Applications（对外公证加 --notarize）
./scripts/build-dmg.sh --install

# 编译无头单文件服务端 nexusd（自动编入 Web 管理台）
./scripts/build-server.sh

# 运行全量检查与测试
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd apps/desktop && npm run build:vite && npm run build:web && npm test
```

### 仓库结构
```text
nexus/
├── Cargo.toml                  # Rust Workspace（30+ 成员 crate，纯内置零外部脚本）
├── crates/
│   ├── nexus-core/             # 领域模型、错误码与时间原语
│   ├── nexus-store/            # 本地 SQLite WAL 数据库与系统安全存储
│   ├── nexus-gateway/          # 五协议统一网关、Cursor 零改包双轨中继、子密钥账本与接力池
│   ├── nexus-server/           # 无头守护进程 nexusd、内嵌 Web 管理台与 CLI
│   ├── nexus-mesh/             # Noise_X 端到端加密共享网络与盲中继 nexus-broker
│   ├── nexus-connect/          # 12 款编程工具配置注入、备份还原与 Windows WSL 自动发现
│   ├── nexus-cursor/           # Grok Build / Cursor 3.33+ 路径定位、加密库读取与零改包接管
│   ├── nexus-switcher/         # 桌面切号本与登录态快照备份还原
│   └── nexus-*/                # 18 个国内外平台原生直连驱动
├── apps/desktop/               # Tauri v2 桌面客户端（src/）与内嵌 Web 管理台（web-admin/）
├── scripts/                    # install.sh / install.ps1 / build-dmg.sh（含公证）/ 发布脚本
├── deploy/                     # nexusd 与 nexus-broker 的 Docker / Caddy / systemd 模板
└── docs/                       # ARCHITECTURE.md / MESH.md / RELEASE.md / CLOUD_DEPLOYMENT.md
```

</details>

<details>
<summary>❓ 常见问题（点击展开）</summary>

### 1. 我的账号凭证存在哪里？会上传云端吗？
全部登录凭证、请求日志与账本都只存在你本机目录（macOS/Linux 收紧为 `0700` / `0600` 权限，Windows 遵循当前用户目录隔离），**没有云端账号体系，不做任何遥测上报**。即便开启 Nexus Mesh 共享，你的原始凭证也永远留在出借方本机。

### 2. 在 Windows 的 WSL 里用 Claude Code / Codex，需要手动配代理或查 IP 吗？
不需要。只要在 Windows 安装打开 Nexus，进入「接入」页就会自动列出你的 WSL 发行版（如 `WSL · Ubuntu`）。点击「一键接入」后，Nexus 会自动判断你是 WSL 1、镜像网络还是 WSL 2 默认 NAT 网络，必要时自动开启网关 `0.0.0.0` 监听并把可达地址直接写进 WSL 家目录。

### 3. 新版 Grok Build / Cursor 3.33+ 切号为什么会重启编辑器？
Grok Build 3.33 起官方关闭了无重启深链登录入口，并对本地登录态加了加密存储。Nexus 会自动识别版本，切换前先完整备份当前登录态，再优雅退出、清干净旧会话残留并写入目标账号后自动拉起编辑器，几秒内完成且随时可还原。

### 4. macOS 首次打开如果提示“无法验证开发者”怎么办？
如果你下载的是经过 Apple 公证的正式版安装包，双击即可直接打开。如果下载的是未公证的预览/社区测试包，在「系统设置 → 隐私与安全性」里点「仍要打开」，或执行 `xattr -dr com.apple.quarantine /Applications/Nexus.app` 即可；开发者公证发布流程详见 [docs/RELEASE.md](./docs/RELEASE.md)。

</details>

---

## 💬 交流群与反馈

欢迎前往 [GitHub Discussions](https://github.com/roviix/nexus/discussions) 交流工作流与提建议，或扫码加入技术交流群：

<div align="center">
  <img src="docs/images/wechat_qr.jpg" width="220" alt="微信交流群二维码" style="border-radius: 12px; box-shadow: 0 4px 20px rgba(0,0,0,0.15);" />
  <p style="margin-top: 10px; font-size: 13.5px; color: #555;">
    微信扫码添加好友（微信号：<code>ouyzam</code>），备注 <strong>AI 交流</strong> 或 <strong>Nexus</strong> 即可进群。
  </p>
</div>

---

## ⚠️ 免责声明

- Nexus 仅供个人合法学习、技术研究与多设备统一工作流调度使用。
- 本软件通过调用用户自身合法拥有的账户会话或客户端接口工作，请遵守各上游平台服务条款，切勿用于高频滥用或未经授权的商业转售。
- 本项目与 OpenAI、Anthropic、Cursor (Anysphere)、xAI、AWS、Google、GitHub、腾讯、字节跳动、智谱、阿里、月之暗面、MiniMax、阶跃星辰、美团等公司无任何商业隶属或背书关系。
- 基于 [MIT 许可证](./LICENSE) 按“原样”提供，不附带任何明示或暗示担保。
