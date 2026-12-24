#!/bin/bash
# End-to-end smoke test using synthetic speech. Requires macOS voices and both models.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked -p tr-core --bin tr-sub
cli="$PWD/target/debug/tr-sub"
work="$(mktemp -d "${TMPDIR:-/tmp}/easytitle.XXXXXXXX")"
echo "测试文件保存在 $work"
cd "$work"
say -v Samantha -r 155 -o en.aiff "Welcome to the mountains. Today, we're going to explore a beautiful lake. Please remember to bring some water."
say -v Tingting -r 155 -o zh.aiff '大家好，欢迎来到上海。今天我们要一起去参观博物馆。'
say -v Kyoko -r 155 -o ja.aiff 'こんにちは。今日は東京の美しい公園を紹介します。'
ffmpeg -v error -f lavfi -i color=c=0x174341:s=640x360:r=24 -i en.aiff \
    -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest '山间漫步 English.mp4'

srt="$("$cli" '山间漫步 English.mp4' --source auto --target zh --mode bilingual)"
vtt="$("$cli" '山间漫步 English.mp4' --source auto --mode original --format vtt)"
txt="$("$cli" zh.aiff --source zh --target en --format txt)"
jp="$("$cli" ja.aiff --source ja --target zh)"
# A delayed track used to lose the first two seconds when extracted to PCM.
ffmpeg -v error -f lavfi -i color=c=0x174341:s=640x360:r=24 -itsoffset 2 -i en.aiff \
    -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest delayed.mp4
delayed="$("$cli" delayed.mp4 --source en --target en --mode translated)"
ffprobe -v error -select_streams s:0 -show_entries packet=pts_time -of csv=p=0 "$delayed" |
    awk 'NR == 1 {if ($1 < 1.85 || $1 > 2.15) exit 1} END {if (!NR) exit 1}'
grep -iq 'lake' "$srt"
grep -q '湖' "$srt"
grep -q '^WEBVTT' "$vtt"
grep -iq 'water' "$vtt"
grep -iq 'Shanghai' "$txt"
grep -q '东京' "$jp"
for sub in "$srt" "$vtt" "$jp"; do
    ffprobe -v error -select_streams s:0 -show_entries packet=pts_time,duration_time -of csv=p=0 "$sub" |
        awk -F, 'NF >= 2 {if ($1+0 < end-0.001 || $2+0 <= 0) exit 1; end=$1+$2; n++} END {if (!n) exit 1}'
done
printf '通过\n'
printf '%s\n' "$srt" "$vtt" "$txt" "$jp" "$delayed"
