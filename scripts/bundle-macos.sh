#!/usr/bin/env bash
# Build diskwarden.app (menu-bar app; the same binary is also the CLI).
#
#   scripts/bundle-macos.sh            # → target/release/diskwarden.app
#   scripts/bundle-macos.sh --install  # also copy to ~/Applications and point
#                                      # the launchd agents (tick + tray) at it
#
# Signing is ad hoc by default. Set SIGN_IDENTITY="Developer ID Application: …"
# to sign for distribution (hardened runtime + timestamp, ready to notarize).
set -euo pipefail
cd "$(dirname "$0")/.."

[[ "$(uname)" == Darwin ]] || { echo "macOS only" >&2; exit 1; }
install=false
[[ "${1:-}" == --install ]] && install=true

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release --locked -p diskwarden

app=target/release/diskwarden.app
[[ -d "$app" ]] && rm -r target/release/diskwarden.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/diskwarden "$app/Contents/MacOS/diskwarden"
cp packaging/macos/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
sed "s/__VERSION__/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
plutil -lint -s "$app/Contents/Info.plist"

identity="${SIGN_IDENTITY:--}"
if [[ "$identity" == - ]]; then
  codesign --force --sign - "$app"
else
  codesign --force --sign "$identity" --options runtime --timestamp "$app"
fi
codesign --verify --strict "$app"
echo "built $(pwd)/$app ($version, signed: $identity)"

$install || exit 0

dest="$HOME/Applications/diskwarden.app"
mkdir -p "$HOME/Applications"
ditto "$app" "$dest"
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$dest"
# Re-register the launchd agents from inside the bundle so the tray runs as
# the app (own notification identity) and both agents use this build.
"$dest/Contents/MacOS/diskwarden" install
echo "installed $dest"
echo "CLI: put it on PATH with"
echo "  ln -sf \"$dest/Contents/MacOS/diskwarden\" ~/.local/bin/diskwarden"
