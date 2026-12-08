<div align="center">

<img src="apps/desktop/src-tauri/icons/128x128@2x.png" width="96" alt="Roviix Nexus Logo" />

# Nexus

**One local gateway for all your AI subscriptions & API keys**

Zero Node / Bun / Python runtime · ~12 MB native app · 18 built-in platforms · 12 coding clients (plus Windows WSL) in one click · Encrypted P2P sharing without a public IP

[![Release](https://img.shields.io/github/v/release/roviix/nexus?include_prereleases&sort=semver&style=flat-square)](https://github.com/roviix/nexus/releases/latest)
[![CI](https://img.shields.io/github/actions/workflows/ci.yml/badge.svg?style=flat-square)](https://github.com/roviix/nexus/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](./LICENSE)
![Platform](https://img.shields.io/badge/Platform-macOS%20%7C%20Windows%20%2B%20WSL%20%7C%20Linux%20(nexusd)-lightgrey?style=flat-square)
[![Website](https://img.shields.io/badge/Docs%20%26%20Web-roviix.github.io%2Fnexus-0f172a?style=flat-square)](https://roviix.github.io/nexus/)

[**📥 Download Latest Release (macOS / Windows)**](https://github.com/roviix/nexus/releases/latest) · [**🌐 Website**](https://roviix.github.io/nexus/) · [**📦 Release & Notarization Guide**](./docs/RELEASE.md) · [中文](./README.md) · **English**

<br/>

<a href="https://github.com/roviix/nexus/releases/latest">
  <img src="docs/images/channels.png" width="850" alt="Roviix Nexus Channels, Sub-Keys, and Encrypted Sharing Dashboard" style="border-radius: 10px; box-shadow: 0 8px 30px rgba(0,0,0,0.25);" />
</a>

</div>

---

## ⚡ One-Line Install

**macOS (Apple Silicon & Intel universal DMG, verifies SHA256 and installs to `/Applications`):**

```bash
curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh
```

**Windows (PowerShell, downloads and verifies the 64-bit installer):**

```powershell
irm https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.ps1 | iex
```

> Need a download mirror? Prefix with `NEXUS_MIRROR=https://your-mirror/` on macOS or `-Mirror` on PowerShell.  
> Running on Linux, Docker, or a remote devbox? See [Headless Server `nexusd`](#-headless-server-nexusd-linux--docker) below.

---

## 💡 Three Steps: `Accounts → Channels → Connect`

If you already pay for ChatGPT, Claude, Cursor, Kiro, GitHub Copilot, or regional coding plans, you shouldn't have to buy separate API keys for **Claude Code**, **Codex CLI**, **Gemini CLI**, **Zed**, or **WSL terminal agents**—or juggle manual logouts whenever one account hits a rate limit.

Nexus runs 100% locally (no cloud login, zero telemetry) around three straightforward steps:

1. **Accounts**: Sign in via browser/QR or import existing local sessions across 18 built-in platforms plus any custom API key provider.
2. **Channels**: Each platform comes with a ready-to-use default channel, or group accounts into custom channels. Nexus stays sticky on the active healthy account to keep prompt caches warm and fails over automatically on 429 or quota exhaustion.
3. **Connect**: Click once to back up and configure any of 12 coding clients—including CLI tools running inside **Windows WSL** distros—pointing to localhost (`127.0.0.1:8787`), with one-click restore anytime.

---

## ✨ Highlights

- **Five Protocols on One Local Port**  
  Speaks **OpenAI Chat**, **OpenAI Responses**, **Anthropic Messages**, **Google Gemini (`/v1beta`)**, and **Ollama (`/api/*`)** from a single local listener—complete with SSE streaming, thinking budgets, prompt caching, cross-protocol tool-call normalization, and image generation.
- **12 Coding Tools + Automatic Windows WSL Discovery**  
  One-click setup, live connectivity test, and snapshot restore for **Cursor / Grok Build IDE**, **Claude Code** (separate Sonnet / Opus / Haiku / Fable model mapping), **Codex CLI**, **Gemini CLI**, **OpenCode**, **Zed**, **Qwen Code**, **Grok CLI**, **WorkBuddy**, **Kimi CLI**, **Pi**, and **DeepSeek Harness**. On Windows, Nexus automatically discovers installed WSL distros (Ubuntu, Debian, Arch, etc.), detects WSL 1 / mirrored / WSL 2 NAT networking, enables `0.0.0.0` listening when NAT requires it, and writes Linux configs straight into WSL.
- **Zero-Patch Cursor / Grok Build Relay + 3.33+ Desktop Switcher**  
  - **Zero-byte-patch takeover**: Uses the official `--test-backend-url` flag—never mutates `Cursor.app` or `Grok Build.app`, survives every IDE update, and supports both native pool relay and running external models (Claude, ChatGPT, Kiro, Gemini, etc.) inside Composer with local terminal/file tools.
  - **Grok Build 3.33+ switcher**: Decrypts `cursor-safe-storage:v1:` tokens natively, automatically uses clean backup → restart → single-transaction write on 3.33+ builds where token deep links are blocked, clears stale session keys, and supports one-click restore and optional machine-ID isolation.
- **Encrypted P2P Sharing Without a Public IP (Nexus Mesh)**  
  Lend idle channels to your other machines or trusted teammates using one-time 16-character pairing codes (10-minute TTL, single-use) over single-port 443 `Noise_X` end-to-end encrypted tunnels. Raw credentials never leave your machine. See [docs/MESH.md](./docs/MESH.md).
- **Scoped Sub-Keys & Local Usage Ledger**  
  Mint `nx-...` sub-keys with channel allowlists, USD spending caps, RPM limits, per-channel rate multipliers, billing receipts, and mobile QR onboarding.
- **Tiny Native Footprint & Menu-Bar Resident**  
  Built purely in Rust + Tauri v2 (~12 MB installer, no Node/Bun/Python sidecars). Stays quietly in the macOS menu bar or Windows system tray when the window is closed.

<div align="center">
  <img src="docs/images/accounts.png" width="800" alt="Nexus Multi-Platform Accounts & Quota Dashboard" style="border-radius: 8px;" />
</div>

---

## 🧩 18 Built-in Platforms & 12 Clients

### Global Platforms (8)

| Platform | Sign-In / Import | Highlights |
| :--- | :--- | :--- |
| **ChatGPT (Codex)** | Browser OAuth / Batch Session JSON | Direct Codex backend, GPT-5 / GPT-6 family, Responses API & image generation |
| **Claude** | Browser OAuth / Token Import | Native Anthropic Messages, Thinking streams, Prompt Caching, multi-org labels, native TLS fingerprint |
| **Cursor / Grok Build** | OAuth / Refresh Token / `crsr_` | Zero-patch dual-track Connect-RPC relay, 3.33+ desktop switcher & image generation |
| **Kiro** | AWS SSO / Local Cache Import | High-concurrency coding models, multi-region credential merge & auto-refresh |
| **Google Antigravity** | OAuth / Token Import + Switcher | Multi-bucket Gemini & Claude/GPT quota tracking, local IDE switcher, cross-family thought isolation |
| **Google Gemini Web** | Web Session Import | Native Gemini web chat & image generation bridge |
| **Grok (xAI)** | xAI Auth / Refresh Token | Long-context reasoning streams & Grok CLI integration |
| **GitHub Copilot** | Device Flow (GitHub.com & Enterprise) / VS Code Import | Auto-refreshing short-lived tokens, multi-turn premium-request savings, Chat + Responses endpoints |

### Regional & Coding Platforms (10)

| Platform | Sign-In / Import | Highlights |
| :--- | :--- | :--- |
| **Doubao / Doubao Work** | Mobile QR / Local Desktop Import / Cookie | Work-mode flagship models (DeepSeek / GLM / Kimi / Doubao) + free daily chat, check-in & tool calls |
| **WorkBuddy / CodeBuddy** | Browser OAuth / Local Scan / API Token | Both CN and Global editions, dynamic model catalogs & quota tracking |
| **ZCode (Zhipu GLM)** | Browser OAuth / `~/.zcode` Import | Separate Personal & Team pools, 5-hour / 7-day quota windows & bonus claims |
| **Qoder / Qianwen** | Browser OAuth (4 regions) / Local Import / PAT | Global, CN, Enterprise & Qianwen editions with automatic refresh |
| **Kimi Work** | Local Kimi Desktop Import / Token Import | Auto-refreshing session, monthly quota view, `-fast` mode & tool schema normalization |
| **MiniMax Code** | Web OTP Login (CN & Global) | 5-hour / 7-day windows & credit tracking, direct MiniMax-M3 models |
| **StepCode (StepFun)** | Web Login / Local Import / Key Paste | CN / Global subscription & pay-as-you-go endpoints with expiry failover |
| **CatPaw (Meituan)** | Web Login / Local Desktop Import / Token | Credit tracking, multi-turn conversation rooms, LongCat / GLM / DeepSeek models |
| **Trae (CN & Global)** | Browser Login / Local Desktop Import | Supports `trae.cn` & `trae.ai` (individual & enterprise), credit tracking & daily check-in |
| **Tabbit & Amazon Quick** | Local Tabbit Browser Import / Quick 2-Step Login | Pure native drivers (no external scripts) with quota tracking and automatic failover |

> **Plus Custom API Key Providers**: One-click presets for OpenRouter, Volcano Engine, Alibaba Bailian, Zhipu GLM, Kimi, MiniMax, StepFun, SiliconFlow, local Ollama, and LM Studio—plus `sub2api` / `CPA` credential bundle import & export.

### Downstream Clients (12 + Windows WSL)

- **IDEs & Editors**: Cursor / Grok Build IDE (zero-patch takeover), Zed, WorkBuddy / CodeBuddy
- **CLI Agents**: Claude Code, Codex CLI, Gemini CLI, OpenCode, Qwen Code, Grok CLI, Kimi CLI, Pi, DeepSeek Harness (`dsh`)
- **Windows WSL**: Auto-discovers Ubuntu / Debian / Arch distros right inside the **Connect** tab, writes POSIX configs into WSL, and configures reachable Windows host gateway addresses automatically.
- **SDKs & Apps**: Cline, Chatbox, Cherry Studio, NextChat, Mobile QR onboarding, and standard OpenAI / Anthropic / Gemini SDKs.

<div align="center">
  <img src="docs/images/connect.png" width="800" alt="Nexus One-Click Client Connect & Mobile QR" style="border-radius: 8px;" />
</div>

---

## 🖥️ Headless Server `nexusd` (Linux / Docker)

Run the gateway (`:8787`) and embedded Web Admin (`:8788`) as a single binary on Linux servers, NAS devices, or remote devboxes:

```bash
# Docker Compose (builds the embedded Web Admin automatically)
docker compose -f deploy/docker-compose.server.yml up -d --build

# Or run nexusd directly
nexusd serve --bind 127.0.0.1 --port 8787 --admin-port 8788
nexusd admin-token                       # Print Web Admin login token
nexusd service install                   # Register systemd (Linux) or launchd (macOS) service
nexusd cursor connect --url http://127.0.0.1:8787 --shim
```

Quick API check:

```bash
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $NEXUS_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "claude-sonnet-4-5",
    "messages": [{"role": "user", "content": "Hello, Nexus!"}]
  }'
```

---

<details>
<summary>🛠️ Building from Source, Notarization & Repo Layout (Click to expand)</summary>

### Prerequisites
- **Node.js** >= 22
- **Rust** >= 1.85 stable
- **Tauri v2** system dependencies ([Tauri Prerequisites](https://v2.tauri.app/start/prerequisites/))

### Commands
```bash
git clone https://github.com/roviix/nexus.git
cd nexus

# Desktop hot-reload dev
cd apps/desktop && npm ci && npm run dev

# Build, sign & install macOS app locally (add --notarize for Apple notarization)
./scripts/build-dmg.sh --install

# Build single-binary headless server (embeds Web Admin)
./scripts/build-server.sh

# Full quality gates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd apps/desktop && npm run build:vite && npm run build:web && npm test
```

### Repository Layout
```text
nexus/
├── Cargo.toml                  # Rust workspace (30+ crates, zero external script runtimes)
├── crates/
│   ├── nexus-core/             # Pure domain models, error codes & time helpers
│   ├── nexus-store/            # Local SQLite WAL store & OS-backed secret storage
│   ├── nexus-gateway/          # 5-dialect gateway, dual-track Cursor relay, sub-keys & pools
│   ├── nexus-server/           # Headless daemon nexusd, embedded Web Admin & CLI
│   ├── nexus-mesh/             # Noise_X E2EE P2P sharing & blind relay nexus-broker
│   ├── nexus-connect/          # 12-client config injection, backups & Windows WSL discovery
│   ├── nexus-cursor/           # Grok Build / Cursor 3.33+ discovery, safeStorage & zero-patch relay
│   ├── nexus-switcher/         # Desktop account switcher & pre-switch snapshot backups
│   └── nexus-*/                # 18 native upstream platform drivers
├── apps/desktop/               # Tauri v2 desktop app (src/) & embedded Web Admin (web-admin/)
├── scripts/                    # install.sh / install.ps1 / build-dmg.sh (notarization) / release tools
├── deploy/                     # Docker, Caddy & systemd templates for nexusd & nexus-broker
└── docs/                       # ARCHITECTURE.md / MESH.md / RELEASE.md / CLOUD_DEPLOYMENT.md
```

</details>

<details>
<summary>❓ Frequently Asked Questions (Click to expand)</summary>

### 1. Where are my credentials stored? Is anything sent to the cloud?
All credentials, tokens, and request logs stay strictly on your local disk (`0700` / `0600` permissions on macOS/Linux; user-scoped `%APPDATA%` on Windows). **No cloud account, zero telemetry.** Even with Nexus Mesh enabled, raw upstream credentials never leave the lender's machine.

### 2. How does Windows WSL support work?
Install and open Nexus on Windows, then open **Connect**. If WSL distros (e.g. Ubuntu or Debian) are installed, Nexus shows an environment switcher (`Windows` / `WSL · Ubuntu`) right above the tool tabs. Clicking **Connect** automatically detects WSL 1, mirrored mode, or WSL 2 NAT, switches the Windows gateway to `0.0.0.0` when needed, and writes the reachable gateway URL into your WSL Linux home directory.

### 3. Why does switching accounts restart Grok Build / Cursor 3.33+?
Starting in version 3.33, Grok Build blocks token-bearing login deep links (`carries-tokens`) and encrypts stored tokens with Electron `safeStorage`. Nexus detects 3.33+ upfront, backs up the current login, gracefully restarts the editor after cleanly replacing auth and stale session keys in one transaction, and restores cleanly anytime.

### 4. What if macOS warns about an unverified developer on a preview build?
Official notarized builds open directly without Gatekeeper warnings. For unsigned/preview builds, allow it once in **System Settings → Privacy & Security → Open Anyway**, or run `xattr -dr com.apple.quarantine /Applications/Nexus.app`. See [docs/RELEASE.md](./docs/RELEASE.md) for local and GitHub Actions notarization setup.

</details>

---

## 💬 Community

Join [GitHub Discussions](https://github.com/roviix/nexus/discussions) or connect with other Nexus users:

<div align="center">
  <img src="docs/images/wechat_qr.jpg" width="220" alt="WeChat Community QR Code" style="border-radius: 12px; box-shadow: 0 4px 20px rgba(0,0,0,0.15);" />
  <p style="margin-top: 10px; font-size: 13.5px; color: #555;">
    Scan on WeChat (ID: <code>ouyzam</code>) with note <strong>AI</strong> or <strong>Nexus</strong> to join the community group.
  </p>
</div>

---

## ⚠️ Disclaimer

- Nexus is intended solely for personal learning, technical research, and legitimate multi-device workflow management.
- This software operates using sessions or API interfaces belonging to accounts you legitimately own. Users are responsible for complying with upstream Terms of Service; do not use it for automated abuse or unauthorized commercial resale.
- This project is independent and not affiliated with or endorsed by OpenAI, Anthropic, Cursor (Anysphere), xAI, AWS, Google, GitHub, Tencent, ByteDance, Zhipu AI, Alibaba, Moonshot AI, MiniMax, StepFun, or Meituan.
- Distributed "AS IS" under the [MIT License](./LICENSE), without warranty of any kind.
