# Roviix Nexus 发布、签名与苹果公证指南

本手册说明如何对外发布 macOS（Apple Silicon + Intel 通用公证 DMG）与 Windows 安装包，并让用户通过一行安装脚本开箱即用。

---

## 一、本机一键打苹果公证 DMG（最快路径）

如果这台 Mac 的钥匙串里已经有有效的 **`Developer ID Application`** 证书（可用 `security find-identity -v -p codesigning` 确认），只需两步即可产出对外分发、零 Gatekeeper 拦截的公证 DMG：

### 1. 一次性保存公证凭据到本机钥匙串（只需做一次）

方式 A（推荐，使用 **App Store Connect API Key**，不会因改 Apple ID 密码而过期）：
1. 登录 [App Store Connect → 用户和访问 → 集成 → App Store Connect API](https://appstoreconnect.apple.com/access/integrations/api)，新建一把 **Developer** 权限的 API 密钥，下载 `.p8` 文件，记下 **Key ID** 与 **Issuer ID**。
2. 存入钥匙串：

```bash
xcrun notarytool store-credentials "nexus-notary" \
  --key /path/to/AuthKey_XXXXXXXXXX.p8 \
  --key-id XXXXXXXXXX \
  --issuer xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx
```

方式 B（使用 Apple ID + App 专用密码）：
1. 在 [account.apple.com](https://account.apple.com/) → 登录和安全 → App 专用密码，生成一把密码。
2. 存入钥匙串（Team ID 可从证书括号里看到，如 `YOUR_TEAM_ID`）：

```bash
xcrun notarytool store-credentials "nexus-notary" \
  --apple-id you@example.com \
  --team-id YOUR_TEAM_ID \
  --password xxxx-xxxx-xxxx-xxxx
```

### 2. 构建、签名、公证并装订票据

```bash
# 当前 Mac 架构公证包（增量编译约 1～2 分钟）
APPLE_NOTARY_PROFILE=nexus-notary ./scripts/build-dmg.sh --notarize

# 对外发布用的 Apple Silicon + Intel 双架构通用公证包
APPLE_NOTARY_PROFILE=nexus-notary ./scripts/build-dmg.sh --universal --notarize
```

脚本会自动完成：
1. 使用 `Developer ID Application` 证书与 Hardened Runtime（`--options runtime --timestamp`）签名 `Nexus.app`；
2. 签名 `.dmg` 镜像并提交 Apple Notary 等待审核完成（通常 1～3 分钟）；
3. 用 `xcrun stapler staple` 把离线公证票据同时装订进 `.dmg` 与 `Nexus.app`；
4. 用 `xcrun stapler validate` 和 `spctl --assess` 校验 Gatekeeper 放行状态。

---

## 二、GitHub Actions 自动发布与公证（推 `v*` 标签触发）

仓库的 [.github/workflows/release.yml](../.github/workflows/release.yml) 在推送 `v*` 标签（如 `git tag v0.10.3 && git push origin v0.10.3`）时自动完成：
- macOS universal（arm64 + x86_64）签名、公证、DMG 装订与 `latest.json` 生成；
- Windows x64 NSIS 安装包构建与签名；
- 生成 `SHA256SUMS` / `MD5SUMS` / `release.json` / `latest.json` 并上传至 GitHub Release。

### 需要在 GitHub 仓库配置的 Secrets / Variables

打开 GitHub 仓库 → **Settings → Secrets and variables → Actions**：

| 类别 | 名称 | 说明 |
| :--- | :--- | :--- |
| **Updater（必填）** | Variable `TAURI_UPDATER_PUBLIC_KEY` | 应用内更新校验公钥（`tauri.conf.json` 同款） |
| **Updater（必填）** | Secret `TAURI_SIGNING_PRIVATE_KEY` | 更新包 minisign 私钥 |
| **Updater（必填）** | Secret `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | 更新包私钥口令 |
| **macOS 证书** | Secret `APPLE_CERTIFICATE` | 导出的 `Developer ID Application` `.p12` 证书的 Base64 字符串（见下方命令） |
| **macOS 证书** | Secret `APPLE_CERTIFICATE_PASSWORD` | 导出 `.p12` 时设置的密码 |
| **macOS 证书** | Secret `APPLE_SIGNING_IDENTITY` | 证书完整名称，如 `Developer ID Application: Your Name (YOUR_TEAM_ID)` |
| **macOS 公证（方式 A，推荐）** | Secret `APPLE_API_KEY` | App Store Connect API Key ID |
| **macOS 公证（方式 A，推荐）** | Secret `APPLE_API_ISSUER` | App Store Connect Issuer ID（UUID） |
| **macOS 公证（方式 A，推荐）** | Secret `APPLE_API_KEY_P8_BASE64` | `.p8` 密钥文件 Base64：`base64 -i AuthKey_XXX.p8 \| pbcopy` |
| **macOS 公证（方式 B，备选）** | Secret `APPLE_ID` / `APPLE_PASSWORD` / `APPLE_TEAM_ID` | 若未配置方式 A，则自动退回 Apple ID + App 专用密码 + Team ID |
| **Windows 签名（可选）** | Secret `WINDOWS_CERTIFICATE_BASE64` / `WINDOWS_CERTIFICATE_PASSWORD` | Windows Authenticode `.pfx` 证书的 Base64 与密码 |

导出本机 `Developer ID Application` 证书为 Base64：
1. 打开 macOS **钥匙串访问 → 登录 → 我的证书**，展开 `Developer ID Application: ...`，同时选中证书和下面的私钥 → 右键「导出 2 项」→ 保存为 `developer-id.p12` 并设置导出密码。
2. 转为单行 Base64 复制到剪贴板：

```bash
base64 -i developer-id.p12 | tr -d '\n' | pbcopy
```

3. 粘贴到 GitHub Secret `APPLE_CERTIFICATE`，导出后删除临时 `developer-id.p12` 文件。

---

## 三、对外一行安装脚本

发布到 GitHub Releases 后，用户无需手动找安装包，直接一行命令即可自动校验 SHA256 并完成安装：

- **macOS**：
  ```bash
  curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh
  ```
- **Windows（PowerShell）**：
  ```powershell
  irm https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.ps1 | iex
  ```
- **国内网络镜像加速**（按需指定 `NEXUS_MIRROR`）：
  ```bash
  NEXUS_MIRROR=https://ghfast.top/ curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh
  ```
