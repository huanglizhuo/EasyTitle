#!/bin/bash
# Build and package dist/轻幕.app for macOS (Apple Silicon) with an ad-hoc signature.
# Idempotent: safe to re-run; reuses the verified CrispASR tarball in .local/.
# ffmpeg and llama-server are runtime dependencies provided by the host, not vendored.
# Bash 3.2 compatible.
set -euo pipefail

cd "$(dirname "$0")/.."

app_name="轻幕"
app="$PWD/dist/${app_name}.app"
executable="tr-desktop"
profile="release"

crisp_url="https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/crispasr-macos-arm64.tar.gz"
crisp_sha256="025cdb693e4ddfde8e2fb8a43bf07320572039992a4e4071a5481a42afbffd19"
crisp_tarball="$PWD/.local/crisp.tar.gz"
crisp_bin="$PWD/.local/bin"

log() { printf '%s\n' "$*"; }
die() { printf '错误：%s\n' "$*" >&2; exit 1; }
usage() {
    printf '用法：bash scripts/package-macos.sh [--debug]\n'
    printf '  默认执行 cargo build --release --locked --workspace。\n'
    printf '  --debug 使用 debug 配置快速本机构建。\n'
    printf '  产物为 dist/轻幕.app（临时签名），依赖本机 ffmpeg 与 llama-server。\n'
}
sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }

while [ $# -gt 0 ]; do
    case "$1" in
        --debug) profile="debug" ;;
        -h|--help) usage; exit 0 ;;
        *) die "未知参数：$1" ;;
    esac
    shift
done

[ "$(uname -s)" = "Darwin" ] || die "仅支持 macOS"
[ "$(uname -m)" = "arm64" ] || die "仅支持 Apple Silicon（arm64）"
for tool in cargo codesign curl shasum tar ffmpeg llama-server; do
    command -v "$tool" >/dev/null 2>&1 \
        || die "缺少 $tool（ffmpeg 与 llama-server 需外部安装，不随应用分发）"
done

# CrispASR v0.8.60: reuse the local tarball only when it matches the pinned digest.
mkdir -p "$crisp_bin"
if [ -f "$crisp_tarball" ] && [ "$(sha256_of "$crisp_tarball")" = "$crisp_sha256" ]; then
    log "复用已校验的 CrispASR 压缩包"
else
    log "下载 CrispASR v0.8.60 ..."
    curl --fail --location --retry 3 --output "$crisp_tarball" "$crisp_url" \
        || die "CrispASR 下载失败"
fi
[ "$(sha256_of "$crisp_tarball")" = "$crisp_sha256" ] || die "CrispASR SHA-256 校验失败"
tar -xzf "$crisp_tarball" --strip-components=1 -C "$crisp_bin" || die "CrispASR 解压失败"
for payload in crispasr libc2pa_c.dylib LICENSE THIRD_PARTY_NOTICES.txt; do
    [ -f "$crisp_bin/$payload" ] || die "CrispASR 缺少 $payload"
done

# Build the workspace.
if [ "$profile" = "release" ]; then
    log "构建（release --locked --workspace）..."
    cargo build --release --locked --workspace
else
    log "构建（debug --workspace）..."
    cargo build --workspace
fi
bin="$PWD/target/$profile/$executable"
[ -x "$bin" ] || die "未找到 $bin"

# Assemble the bundle: helpers sit next to the executable, notices go to Resources.
macos="$app/Contents/MacOS"
resources="$app/Contents/Resources"
rm -rf "$app"
mkdir -p "$macos" "$resources"
cp "$bin" "$crisp_bin/crispasr" "$crisp_bin/libc2pa_c.dylib" "$macos/"
cp "$crisp_bin/LICENSE" "$crisp_bin/THIRD_PARTY_NOTICES.txt" "$resources/"
chmod 755 "$macos/$executable" "$macos/crispasr"

cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh-CN</string>
    <key>CFBundleDisplayName</key>
    <string>轻幕</string>
    <key>CFBundleExecutable</key>
    <string>tr-desktop</string>
    <key>CFBundleIdentifier</key>
    <string>com.qingmu.lightsub</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>轻幕</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>0.1.0</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST
printf 'APPL????' > "$app/Contents/PkgInfo"

# Ad-hoc signature: nested code first, then the bundle, then verify.
codesign --force --sign - "$macos/crispasr" "$macos/libc2pa_c.dylib" >/dev/null
codesign --force --sign - "$app" >/dev/null
codesign --verify --deep --strict "$app" || die "签名校验失败"

log "完成：$app"
log "启动：open \"$app\""
