#!/usr/bin/env bash
# Regenerate packaging/macos/AppIcon.icns from icon.svg (needs rsvg-convert:
# `brew install librsvg`). The .icns is committed, so bundling doesn't need this.
set -euo pipefail
cd "$(dirname "$0")/../packaging/macos"

work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
set_dir="$work/AppIcon.iconset"
mkdir "$set_dir"
for s in 16 32 128 256 512; do
  rsvg-convert -w "$s" -h "$s" icon.svg -o "$set_dir/icon_${s}x${s}.png"
  rsvg-convert -w $((s * 2)) -h $((s * 2)) icon.svg -o "$set_dir/icon_${s}x${s}@2x.png"
done
iconutil -c icns "$set_dir" -o AppIcon.icns
echo "wrote $(pwd)/AppIcon.icns"
