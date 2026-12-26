#!/bin/bash
# Build and package dist/EasyTitle.app for macOS (Apple Silicon) with an ad-hoc signature.
# Idempotent: safe to re-run; reuses verified tarballs in .local/.
# Vendors pinned self-contained ffmpeg and llama-server (plus its dylibs); models download on demand.
# Bash 3.2 compatible.
set -euo pipefail

cd "$(dirname "$0")/.."

app_name="EasyTitle"
app="$PWD/dist/${app_name}.app"
executable="EasyTitle"
rust_bin="tr-desktop"
profile="release"

crisp_url="https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/crispasr-macos-arm64.tar.gz"
crisp_sha256="025cdb693e4ddfde8e2fb8a43bf07320572039992a4e4071a5481a42afbffd19"
crisp_tarball="$PWD/.local/crisp.tar.gz"
crisp_bin="$PWD/.local/bin"

ff_version="9.1"
ff_url="https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffmpeg.zip"
ff_sha256="1f66e9a690a7f1c9e60b012379f8869c11818d1797f45b21dbb2f2564ba61ae1"
ff_zip="$PWD/.local/ffmpeg-${ff_version}.zip"

llama_tag="b13683"
llama_url="https://github.com/ggml-org/llama.cpp/releases/download/${llama_tag}/llama-${llama_tag}-bin-macos-arm64.tar.gz"
llama_sha256="6883f442716abeedd0aedb4cf896a27d2ac20d01a5c0b2acd3bfa02104e240c7"
llama_tarball="$PWD/.local/llama-${llama_tag}-macos-arm64.tar.gz"

llama_dylibs=(
    libggml-base.1.dylib
    libggml-blas.1.dylib
    libggml-cpu.1.dylib
    libggml-metal.1.dylib
    libggml-rpc.1.dylib
    libggml.1.dylib
    libllama-common.1.dylib
    libllama-server-impl.dylib
    libllama.1.dylib
    libmtmd.1.dylib
)

log() { printf '%s\n' "$*"; }
die() { printf '错误：%s\n' "$*" >&2; exit 1; }
usage() {
    printf '用法：bash scripts/package-macos.sh [--debug]\n'
    printf '  默认执行 cargo build --release --locked --workspace。\n'
    printf '  --debug 使用 debug 配置快速本机构建。\n'
    printf '  产物为 dist/EasyTitle.app（临时签名），内置 ffmpeg、llama-server 与 CrispASR。\n'
}
sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }
fetch_verified() {
    local url="$1" sha="$2" dest="$3" label="$4"
    if [ -f "$dest" ] && [ "$(sha256_of "$dest")" = "$sha" ]; then
        log "复用已校验的 ${label} 压缩包"
        return
    fi
    log "下载 ${label} ..."
    curl --fail --location --retry 3 --output "$dest" "$url" \
        || die "${label} 下载失败"
    [ "$(sha256_of "$dest")" = "$sha" ] || die "${label} SHA-256 校验失败"
}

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
for tool in cargo codesign curl shasum tar ditto; do
    command -v "$tool" >/dev/null 2>&1 || die "缺少 $tool"
done

mkdir -p "$crisp_bin"
fetch_verified "$crisp_url" "$crisp_sha256" "$crisp_tarball" "CrispASR v0.8.60"
tar -xzf "$crisp_tarball" --strip-components=1 -C "$crisp_bin" || die "CrispASR 解压失败"
for payload in crispasr libc2pa_c.dylib LICENSE THIRD_PARTY_NOTICES.txt; do
    [ -f "$crisp_bin/$payload" ] || die "CrispASR 缺少 $payload"
done

# Static FFmpeg (pinned 9.1 arm64 build). Extract to a clean dir so stale binaries never linger.
ff_extract="$(mktemp -d "$PWD/.local/ff-extract.XXXXXX")" || die "无法创建临时目录"
fetch_verified "$ff_url" "$ff_sha256" "$ff_zip" "FFmpeg ${ff_version}"
ditto -xk "$ff_zip" "$ff_extract" || die "FFmpeg 解压失败"
[ -x "$ff_extract/ffmpeg" ] || die "FFmpeg 压缩包中缺少 ffmpeg"
cp "$ff_extract/ffmpeg" "$crisp_bin/ffmpeg"
chmod 755 "$crisp_bin/ffmpeg"
rm -rf "$ff_extract"
"$crisp_bin/ffmpeg" -hide_banner -version >/dev/null 2>&1 || die "内置 ffmpeg 无法运行"

# llama-server runtime: copy install-named regular files flat so @loader_path resolves them.
fetch_verified "$llama_url" "$llama_sha256" "$llama_tarball" "llama.cpp ${llama_tag}"
llama_extract="$(mktemp -d "$PWD/.local/llama-extract.XXXXXX")" || die "无法创建临时目录"
tar -xzf "$llama_tarball" -C "$llama_extract" || die "llama.cpp 解压失败"
llama_root="$llama_extract/llama-${llama_tag}"
[ -f "$llama_root/llama-server" ] && [ -f "$llama_root/LICENSE" ] || die "llama.cpp 包结构不符合预期"
cp "$llama_root/llama-server" "$crisp_bin/llama-server"
chmod 755 "$crisp_bin/llama-server"
for lib in "${llama_dylibs[@]}"; do
    [ -f "$llama_root/$lib" ] || die "llama.cpp 缺少 $lib"
    cp -L "$llama_root/$lib" "$crisp_bin/$lib"
done
cp "$llama_root/LICENSE" "$crisp_bin/LICENSE-llama.cpp.txt"
rm -rf "$llama_extract"
"$crisp_bin/llama-server" --version >/dev/null 2>&1 || die "内置 llama-server 无法运行"

# Build the workspace.
if [ "$profile" = "release" ]; then
    log "构建（release --locked --workspace）..."
    cargo build --release --locked --workspace
else
    log "构建（debug --workspace）..."
    cargo build --workspace
fi
bin="$PWD/target/$profile/$rust_bin"
[ -x "$bin" ] || die "未找到 $bin"
host_bin="$PWD/target/$profile/easytitle-host"
[ -x "$host_bin" ] || die "未找到 $host_bin"

# Assemble the bundle: helpers and their dylibs sit next to the executable.
macos="$app/Contents/MacOS"
resources="$app/Contents/Resources"
rm -rf "$app"
mkdir -p "$macos" "$resources"
cp "$bin" "$macos/$executable"
cp "$host_bin" "$macos/easytitle-host"
cp "$crisp_bin/crispasr" "$crisp_bin/libc2pa_c.dylib" \
    "$crisp_bin/ffmpeg" "$crisp_bin/llama-server" "$macos/"
for lib in "${llama_dylibs[@]}"; do
    cp "$crisp_bin/$lib" "$macos/"
done
chmod 755 "$macos/$executable" "$macos/easytitle-host" "$macos/crispasr" "$macos/ffmpeg" "$macos/llama-server"

cp "$crisp_bin/LICENSE" "$resources/CRISPASR-LICENSE.txt"
cp "$crisp_bin/THIRD_PARTY_NOTICES.txt" "$resources/CRISPASR-THIRD_PARTY_NOTICES.txt"
cp "$crisp_bin/LICENSE-llama.cpp.txt" "$resources/LICENSE-llama.cpp.txt"
[ -f "$PWD/licenses/GPL-3.0.txt" ] || die "缺少 licenses/GPL-3.0.txt"
cp "$PWD/licenses/GPL-3.0.txt" "$resources/LICENSE-ffmpeg-GPL-3.0.txt"
[ -f "$PWD/assets/AppIcon.icns" ] || die "缺少 assets/AppIcon.icns"
cp "$PWD/assets/AppIcon.icns" "$resources/AppIcon.icns"
# The extension, for the app to copy out for Chrome. Its tests stay behind.
ditto "$PWD/extension" "$resources/extension"
rm -rf "$resources/extension/test"
find "$resources/extension" -name '.*' -delete
[ -f "$resources/extension/manifest.json" ] || die "缺少 extension/manifest.json"
cat > "$resources/THIRD_PARTY_NOTICES.txt" <<EOF
Bundled command-line tools and libraries
========================================

1. FFmpeg ${ff_version} (static arm64 executable, invoked as a separate process)
   - Copyright (c) the FFmpeg developers
   - License: GNU General Public License version 3 (see LICENSE-ffmpeg-GPL-3.0.txt).
     This build includes GPL components (e.g. libx264, libx265). EasyTitle invokes
     ffmpeg solely as an external command-line process and is not linked against it.
   - Source code: https://ffmpeg.org/releases/ffmpeg-${ff_version}.tar.xz
     mirror: https://git.ffmpeg.org/ffmpeg.git (tag n${ff_version})
   - Build configuration and patches: https://ffmpeg.martin-riedl.de/

2. llama.cpp ${llama_tag} (llama-server and libllama/libggml/libmtmd dylibs)
   - Copyright (c) 2023-2026 The ggml authors
   - License: MIT (full text in LICENSE-llama.cpp.txt and below)
   - Source code: https://github.com/ggml-org/llama.cpp/tree/${llama_tag}
EOF
printf '\n--- llama.cpp MIT License ---\n\n' >> "$resources/THIRD_PARTY_NOTICES.txt"
cat "$resources/LICENSE-llama.cpp.txt" >> "$resources/THIRD_PARTY_NOTICES.txt"

cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh-CN</string>
    <key>CFBundleDisplayName</key>
    <string>EasyTitle</string>
    <key>CFBundleExecutable</key>
    <string>EasyTitle</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.easytitle.app</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>EasyTitle</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>0.1.0</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.3</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST
printf 'APPL????' > "$app/Contents/PkgInfo"

# Ad-hoc signature: every nested executable/dylib first, then the bundle, then verify.
codesign --force --sign - "$macos"/*.dylib >/dev/null
codesign --force --sign - \
    "$macos/$executable" "$macos/easytitle-host" "$macos/crispasr" \
    "$macos/ffmpeg" "$macos/llama-server" >/dev/null
codesign --force --sign - "$app" >/dev/null
codesign --verify --deep --strict "$app" || die "签名校验失败"

# Smoke-check bundled helpers inside the signed bundle.
"$macos/ffmpeg" -hide_banner -version >/dev/null 2>&1 || die "包内 ffmpeg 校验失败"
"$macos/llama-server" --version >/dev/null 2>&1 || die "包内 llama-server 校验失败"

log "完成：$app"
log "启动：open \"$app\""
