#!/usr/bin/env bash
# 打一份 macOS DMG（本机签名 / 可选苹果公证）。
#
#   scripts/build-dmg.sh                       # 本机架构构建 + 签名 + 校验
#   scripts/build-dmg.sh --install             # 构建完装进 /Applications（先优雅退出旧进程）
#   scripts/build-dmg.sh --notarize            # Developer ID 签名 + 苹果公证 + 装订票据 + Gatekeeper 校验
#   scripts/build-dmg.sh --universal --notarize # 打 Apple Silicon + Intel 通用公证分发包
#   scripts/build-dmg.sh --open                # 构建完在访达里选中 dmg
#   NEXUS_NO_SIGN=1 scripts/build-dmg.sh       # 不签名（只为排障）
#
# 公证凭据（--notarize 时按以下优先级三选一）：
#   1. APPLE_NOTARY_PROFILE（推荐：用 `xcrun notarytool store-credentials` 存进本机钥匙串的名字）
#   2. APPLE_API_KEY + APPLE_API_ISSUER + (APPLE_API_KEY_PATH 或 APPLE_API_KEY_P8_BASE64)
#   3. APPLE_ID + APPLE_PASSWORD（App 专用密码）+ APPLE_TEAM_ID
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
desktop="$(cd "$here/.." && pwd)"
app="$desktop/apps/desktop"
install=0
open_after=0
notarize=0
universal=0
for arg in "$@"; do
  case "$arg" in
    --install) install=1 ;;
    --open) open_after=1 ;;
    --notarize) notarize=1 ;;
    --universal) universal=1 ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "不认识的参数：$arg" >&2; exit 2 ;;
  esac
done

need() { command -v "$1" >/dev/null 2>&1 || { echo "缺 $1" >&2; exit 2; }; }
need node
need npm
need cargo
if [ "$notarize" = 1 ]; then
  need xcrun
  need codesign
  need spctl
fi

# 磁盘：看 cargo 真正写的那卷（CARGO_TARGET_DIR 或 desktop/target，含 symlink），
# 不是仓库所在盘。release 增量一般要 2–3 GB 余量，低于 4 GB 先提醒。
target_dir="${CARGO_TARGET_DIR:-$desktop/target}"
mkdir -p "$target_dir"
target_vol=$(cd "$target_dir" && pwd -P)
avail_kb=$(df -k "$target_vol" | awk 'NR==2 {print $4}')
if [ "$avail_kb" -lt $((4 * 1024 * 1024)) ]; then
  echo "构建盘（${target_vol}）只剩 $((avail_kb / 1024 / 1024)) GB，release 构建可能中途失败；先清 target/debug 或把 CARGO_TARGET_DIR 指到空盘再来。" >&2
  exit 3
fi

[ -d "$app/node_modules" ] || (cd "$app" && npm install)

# 清理临时解码的 App Store Connect .p8 密钥文件。
tmp_notary_key=""
cleanup() {
  if [ -n "$tmp_notary_key" ] && [ -f "$tmp_notary_key" ]; then
    rm -f "$tmp_notary_key"
  fi
}
trap cleanup EXIT

# 签名身份。Tauri 的 bundler 读 APPLE_SIGNING_IDENTITY 决定要不要 codesign。
identity=""
if [ "${NEXUS_NO_SIGN:-}" = "1" ]; then
  if [ "$notarize" = 1 ]; then
    echo "错误：--notarize 不能与 NEXUS_NO_SIGN=1 同时使用。" >&2
    exit 2
  fi
  echo "· NEXUS_NO_SIGN=1：不签名（这份包拿不到「App 管理」权限）"
else
  identity="$("$here/macos-signing-identity.sh")"
  export APPLE_SIGNING_IDENTITY="$identity"
  echo "· 签名身份：$identity"
fi

# 公证前预检：确认证书是 Developer ID Application，且至少提供了一组 notarytool 凭据。
notary_args=()
if [ "$notarize" = 1 ]; then
  case "$identity" in
    "Developer ID Application:"*) ;;
    *)
      echo "错误：苹果公证必须使用「Developer ID Application」证书，当前身份是：$identity" >&2
      echo "请在钥匙串导入 Developer ID Application 证书，或设置 NEXUS_SIGNING_IDENTITY。" >&2
      exit 2
      ;;
  esac
  if [ -n "${APPLE_NOTARY_PROFILE:-}" ]; then
    notary_args=(--keychain-profile "$APPLE_NOTARY_PROFILE")
    echo "· 公证凭据：钥匙串配置 $APPLE_NOTARY_PROFILE"
  elif [ -n "${APPLE_API_KEY:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ] && { [ -n "${APPLE_API_KEY_PATH:-}" ] || [ -n "${APPLE_API_KEY_P8_BASE64:-}" ]; }; then
    key_path="${APPLE_API_KEY_PATH:-}"
    if [ -z "$key_path" ]; then
      tmp_notary_key="$(mktemp "${TMPDIR:-/tmp}/nexus-notary-key.XXXXXX.p8")"
      chmod 600 "$tmp_notary_key"
      printf '%s' "$APPLE_API_KEY_P8_BASE64" | base64 --decode > "$tmp_notary_key"
      key_path="$tmp_notary_key"
    fi
    if [ ! -f "$key_path" ]; then
      echo "错误：找不到 App Store Connect API 密钥文件：$key_path" >&2
      exit 2
    fi
    notary_args=(--key "$key_path" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER")
    echo "· 公证凭据：App Store Connect API Key ($APPLE_API_KEY)"
  elif [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_PASSWORD:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ]; then
    notary_args=(--apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID")
    echo "· 公证凭据：Apple ID ($APPLE_ID / Team $APPLE_TEAM_ID)"
  else
    echo "错误：开启了 --notarize，但没有找到公证凭据。" >&2
    echo "推荐执行一次以下命令把凭据存进本机钥匙串：" >&2
    echo "  xcrun notarytool store-credentials \"nexus-notary\" --apple-id <邮箱> --team-id C745B5N97F --password <App专用密码>" >&2
    echo "然后运行：APPLE_NOTARY_PROFILE=nexus-notary scripts/build-dmg.sh --notarize" >&2
    exit 2
  fi
fi

# 上一版 DMG 还挂着（双击打开过）会让 bundle_dmg.sh 撞同名卷而失败，先卸掉；
# 中断过的构建会留下 rw.*.dmg 临时镜像，一并清掉。
if [ -d /Volumes/Nexus ]; then
  echo "· 卸载残留的 /Volumes/Nexus"
  hdiutil detach /Volumes/Nexus -force >/dev/null 2>&1 || true
fi
rm -f "$desktop"/target/release/bundle/macos/rw.*.dmg
rm -f "$desktop"/target/universal-apple-darwin/release/bundle/macos/rw.*.dmg

# 要 app 和 dmg 两种：只要 dmg 的话 Tauri 打完会把中间的 Nexus.app 清掉，
# 后面的签名校验、公证装订和 --install 都要用它。
# 若由本脚本负责最后统一对 DMG 做公证并装订票据，先屏蔽 Tauri 内置的旧式自动公证，避免重复提交两次。
build_cmd=(npm run build -- --bundles app dmg)
bundle_base="$desktop/target/release/bundle"
if [ "$universal" = 1 ]; then
  build_cmd=(npm run build -- --target universal-apple-darwin --bundles app dmg)
  bundle_base="$desktop/target/universal-apple-darwin/release/bundle"
fi

echo "▶ tauri build ${build_cmd[*]}（$(date '+%H:%M:%S')）"
(
  cd "$app"
  unset APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID APPLE_API_KEY APPLE_API_ISSUER APPLE_API_KEY_PATH
  "${build_cmd[@]}"
)

dmg=$(ls -t "$bundle_base"/dmg/*.dmg 2>/dev/null | head -1 || true)
bundle="$bundle_base/macos/Nexus.app"
if [ -z "$dmg" ] || [ ! -d "$bundle" ]; then
  echo "没找到 dmg / app 产物，看上面的构建输出。" >&2
  exit 1
fi

echo
echo "✔ $dmg"
echo "  $(du -h "$dmg" | cut -f1)，$(date -r "$dmg" '+%Y-%m-%d %H:%M:%S')"

if [ -n "$identity" ]; then
  echo "▶ 校验签名"
  if ! codesign --verify --deep --strict --verbose=2 "$bundle" 2>&1 | sed 's/^/  /'; then
    echo "签名校验没过：这份包装上去会拿不到「App 管理」权限。" >&2
    exit 1
  fi
  echo "  designated requirement："
  codesign -d -r- "$bundle" 2>&1 | sed -n 's/^designated => /    /p'
  echo "  （requirement 不带 cdhash、绑到证书 / Team ID，才是跨版本稳定的）"
else
  echo "  未签名：首次打开若被 Gatekeeper 拦，右键 → 打开，或 xattr -dr com.apple.quarantine /Applications/Nexus.app"
fi

if [ "$notarize" = 1 ]; then
  echo "▶ 签名 DMG 并提交苹果公证（notarytool）"
  codesign --force --sign "$identity" --timestamp "$dmg"
  xcrun notarytool submit "$dmg" "${notary_args[@]}" --wait
  echo "▶ 装订公证票据（stapler）"
  xcrun stapler staple "$dmg"
  xcrun stapler staple "$bundle"
  echo "▶ Gatekeeper 校验"
  xcrun stapler validate "$dmg"
  xcrun stapler validate "$bundle"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
  spctl --assess --type execute --verbose=2 "$bundle"
  echo "✔ 公证与票据装订全部通过（可安全对外分发，零 Gatekeeper 拦截）"
fi

if [ "$install" = 1 ]; then
  echo "▶ 安装到 /Applications"
  if pgrep -f 'Nexus.app/Contents/MacOS/' >/dev/null 2>&1; then
    echo "  退出正在跑的 Nexus"
    osascript -e 'tell application "Nexus" to quit' >/dev/null 2>&1 || true
    for _ in $(seq 1 20); do
      pgrep -f 'Nexus.app/Contents/MacOS/' >/dev/null 2>&1 || break
      sleep 1
    done
    pkill -f 'Nexus.app/Contents/MacOS/' >/dev/null 2>&1 || true
  fi
  # ditto 保留签名与扩展属性；先拷到旁边再整体换，别在半路留一个损坏的包。
  staging="/Applications/.Nexus.app.new"
  rm -rf "$staging"
  ditto "$bundle" "$staging"
  rm -rf /Applications/Nexus.app
  mv "$staging" /Applications/Nexus.app
  xattr -dr com.apple.quarantine /Applications/Nexus.app 2>/dev/null || true
  codesign --verify --deep --strict /Applications/Nexus.app
  echo "  ✔ /Applications/Nexus.app（$(defaults read /Applications/Nexus.app/Contents/Info.plist CFBundleShortVersionString 2>/dev/null || echo '?')）"
  echo "  打开：open -a Nexus"
fi

if [ "$open_after" = 1 ]; then
  open -R "$dmg"
fi
