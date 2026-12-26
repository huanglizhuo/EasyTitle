#!/bin/bash
# Render assets/icon.svg into assets/AppIcon.icns and extension/icons/*.png.
# Re-run after editing the SVG; package-macos.sh copies the committed outputs directly.
set -euo pipefail

cd "$(dirname "$0")/.."
svg="assets/icon.svg"

render() {
    local size="$1" dest="$2"
    if command -v rsvg-convert >/dev/null 2>&1; then
        rsvg-convert -w "$size" -h "$size" -o "$dest" "$svg"
    elif command -v magick >/dev/null 2>&1; then
        magick -background none -density 384 "$svg" -resize "${size}x${size}" "$dest"
    else
        printf '错误：需要 rsvg-convert 或 magick 来渲染 SVG\n' >&2
        exit 1
    fi
}

mkdir -p extension/icons
for size in 16 32 48 128; do
    render "$size" "extension/icons/icon-${size}.png"
done

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
iconset="$tmp/AppIcon.iconset"
mkdir -p "$iconset"
render 16 "$iconset/icon_16x16.png"
render 32 "$iconset/icon_16x16@2x.png"
render 32 "$iconset/icon_32x32.png"
render 64 "$iconset/icon_32x32@2x.png"
render 128 "$iconset/icon_128x128.png"
render 256 "$iconset/icon_128x128@2x.png"
render 256 "$iconset/icon_256x256.png"
render 512 "$iconset/icon_256x256@2x.png"
render 512 "$iconset/icon_512x512.png"
render 1024 "$iconset/icon_512x512@2x.png"
iconutil -c icns "$iconset" -o assets/AppIcon.icns
printf '已生成 assets/AppIcon.icns 与 extension/icons/*.png\n'
