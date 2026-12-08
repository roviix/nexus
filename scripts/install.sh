#!/usr/bin/env bash
# Roviix Nexus 一行安装脚本（macOS 桌面端 / Linux 服务端引导）
#
# 用法：
#   curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh -s -- --version v0.10.2
#
# 可选环境变量：
#   NEXUS_VERSION   指定版本（例如 v0.10.2 或 0.10.2）；留空默认安装最新 Release
#   NEXUS_REPO      覆盖 GitHub 仓库（默认 roviix/nexus）
#   NEXUS_MIRROR    下载加速前缀（例如 https://ghfast.top/，拼接在 https://github.com/... 之前）
#   NEXUS_APP_DIR   macOS 安装目录（默认 /Applications）
set -euo pipefail

REPO="${NEXUS_REPO:-roviix/nexus}"
VERSION="${NEXUS_VERSION:-}"
MIRROR="${NEXUS_MIRROR:-}"
APP_DIR="${NEXUS_APP_DIR:-/Applications}"
DRY_RUN=0
NO_LAUNCH=0

usage() {
  cat <<'EOF'
Roviix Nexus 安装脚本

用法：
  install.sh [--version <vX.Y.Z>] [--mirror <url>] [--app-dir <path>] [--no-launch] [--dry-run]

示例：
  curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh
  curl -fsSL https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.sh | sh -s -- --version v0.10.2
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --repo)
      REPO="${2:-}"
      shift 2
      ;;
    --mirror)
      MIRROR="${2:-}"
      shift 2
      ;;
    --app-dir)
      APP_DIR="${2:-}"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --no-launch)
      NO_LAUNCH=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "不认识的参数：$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

say() { printf '%s\n' "$*"; }
err() { printf '错误：%s\n' "$*" >&2; }

need() {
  command -v "$1" >/dev/null 2>&1 || {
    err "找不到命令：$1"
    exit 1
  }
}

download_url() {
  local raw="$1"
  if [ -n "$MIRROR" ]; then
    printf '%s%s' "${MIRROR%/}/" "$raw"
  else
    printf '%s' "$raw"
  fi
}

resolve_version() {
  if [ -n "$VERSION" ]; then
    VERSION="${VERSION#v}"
    return 0
  fi
  local api_url="https://api.github.com/repos/${REPO}/releases/latest"
  local tag=""
  tag="$(curl -fsSL -H 'Accept: application/vnd.github+json' "$api_url" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    | head -n 1 || true)"
  if [ -z "$tag" ]; then
    # 如果最新只有 prerelease，退回读取 releases 列表第一条。
    tag="$(curl -fsSL -H 'Accept: application/vnd.github+json' \
      "https://api.github.com/repos/${REPO}/releases?per_page=1" \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
      | head -n 1 || true)"
  fi
  if [ -z "$tag" ]; then
    err "无法从 GitHub 获取最新版本号（${REPO}）。可手动传入 --version v0.10.2，或检查网络后重试。"
    exit 1
  fi
  VERSION="${tag#v}"
}

install_macos() {
  need curl
  need hdiutil
  need ditto
  need shasum

  resolve_version
  local tag="v${VERSION}"
  local dmg_name="Nexus_${VERSION}_macOS_universal.dmg"
  local base="https://github.com/${REPO}/releases/download/${tag}"
  local dmg_url
  local sums_url
  dmg_url="$(download_url "${base}/${dmg_name}")"
  sums_url="$(download_url "${base}/SHA256SUMS")"

  say "Roviix Nexus macOS 安装器"
  say "  版本：${tag}（Apple Silicon + Intel 通用包）"
  say "  安装路径：${APP_DIR}/Nexus.app"
  say "  下载地址：${dmg_url}"

  if [ "$DRY_RUN" = 1 ]; then
    say "（dry-run 模式：未实际下载与写入）"
    exit 0
  fi

  local tmp
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/nexus-install.XXXXXX")"
  local mnt="${tmp}/mnt"
  mkdir -p "$mnt"

  cleanup() {
    if mount | grep -Fq "on ${mnt} "; then
      hdiutil detach "$mnt" -quiet >/dev/null 2>&1 || hdiutil detach "$mnt" -force -quiet >/dev/null 2>&1 || true
    fi
    rm -rf "$tmp"
  }
  trap cleanup EXIT

  say "▶ 正在下载安装包..."
  curl -fL --progress-bar "$dmg_url" -o "${tmp}/${dmg_name}"

  if curl -fsSL "$sums_url" -o "${tmp}/SHA256SUMS" 2>/dev/null; then
    local expected
    expected="$(awk -v f="$dmg_name" '$2 == f || $2 == ("*" f) { print $1; exit }' "${tmp}/SHA256SUMS")"
    if [ -n "$expected" ]; then
      local actual
      actual="$(shasum -a 256 "${tmp}/${dmg_name}" | awk '{print $1}')"
      if [ "$expected" != "$actual" ]; then
        err "SHA256 校验失败！预期 ${expected}，实际 ${actual}。"
        exit 1
      fi
      say "✔ SHA256 校验通过"
    fi
  else
    say "· 未找到 SHA256SUMS，跳过校验"
  fi

  say "▶ 挂载镜像并安装到 ${APP_DIR}/Nexus.app..."
  hdiutil attach "${tmp}/${dmg_name}" -nobrowse -readonly -mountpoint "$mnt" -quiet

  local src_app="${mnt}/Nexus.app"
  if [ ! -d "$src_app" ]; then
    err "镜像里没有找到 Nexus.app。"
    exit 1
  fi

  if pgrep -f 'Nexus.app/Contents/MacOS/' >/dev/null 2>&1; then
    say "· 正在退出旧版 Nexus..."
    osascript -e 'tell application "Nexus" to quit' >/dev/null 2>&1 || true
    local i
    for i in $(seq 1 15); do
      pgrep -f 'Nexus.app/Contents/MacOS/' >/dev/null 2>&1 || break
      sleep 1
    done
    pkill -f 'Nexus.app/Contents/MacOS/' >/dev/null 2>&1 || true
  fi

  local target_app="${APP_DIR}/Nexus.app"
  local staging="${APP_DIR}/.Nexus.app.installing"

  if [ -w "$APP_DIR" ]; then
    rm -rf "$staging"
    ditto "$src_app" "$staging"
    rm -rf "$target_app"
    mv "$staging" "$target_app"
  else
    say "· 需要管理员权限写入 ${APP_DIR}"
    sudo rm -rf "$staging"
    sudo ditto "$src_app" "$staging"
    sudo rm -rf "$target_app"
    sudo mv "$staging" "$target_app"
  fi

  if spctl --assess --type execute "$target_app" >/dev/null 2>&1; then
    say "✔ 已通过 Apple 公证与系统安全校验"
  else
    say "· 提示：当前安装包尚未经过苹果商业公证；若首次双击提示“无法验证开发者”，"
    say "  可在「系统设置 → 隐私与安全性」点「仍要打开」，或执行："
    say "  xattr -dr com.apple.quarantine \"${target_app}\""
  fi

  say ""
  say "✔ Roviix Nexus ${tag} 安装完成！"
  if [ "$NO_LAUNCH" = 0 ]; then
    open -a "$target_app" >/dev/null 2>&1 || true
  else
    say "  启动命令：open -a Nexus"
  fi
}

install_linux() {
  say "检测到 Linux 环境：Nexus 在 Linux 服务器 / 无桌面环境下推荐运行单二进制无头服务端 nexusd（含内置 Web 管理台）。"
  say ""
  say "推荐启动方式（二选一）："
  say "  1) Docker Compose 一键部署："
  say "     git clone https://github.com/${REPO}.git && cd nexus"
  say "     docker compose -f deploy/docker-compose.server.yml up -d --build"
  say ""
  say "  2) 本机源码编译单文件 nexusd（需 Rust >= 1.85 与 Node >= 22）："
  say "     git clone https://github.com/${REPO}.git && cd nexus"
  say "     ./scripts/build-server.sh"
  say "     ./target/release/nexusd serve --bind 127.0.0.1 --port 8787 --admin-port 8788"
  say ""
  say "如果在 Windows WSL 里使用，只需在 Windows 宿主机安装 Nexus 桌面端，打开「接入」页即可自动发现本 WSL 发行版并一键写入配置。"
}

OS="$(uname -s)"
case "$OS" in
  Darwin) install_macos ;;
  Linux) install_linux ;;
  *)
    err "暂不支持的系统：${OS}。Windows 请使用 PowerShell 安装脚本：scripts/install.ps1"
    exit 1
    ;;
esac
