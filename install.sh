#!/usr/bin/env bash
set -euo pipefail

version=v26.12.0
base=https://github.com/wayvr-org/wayvr/releases/download/$version
raw=https://raw.githubusercontent.com/wayvr-org/wayvr/refs/heads/main/wayvr
app=$HOME/AppImages/wayvr.appimage
icon=$HOME/AppImages/.icons/wayvr
apps=$HOME/.local/share/applications

case $(uname -m) in
  x86_64)       arch=x86_64;  sha=e169d81cca498b7c6e3561e8466dbb6879529a323f99376629326e30f7cc98a8 ;;
  aarch64|arm64) arch=aarch64; sha=eb37c4eaf33d254aa8ac3f128c5b3c296b25ed0c017bc0521894d5ebdd610250 ;;
  *) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;;
esac

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
curl -fsSL -o "$tmp" "$base/WayVR-$version-$arch.AppImage"
echo "$sha  $tmp" | sha256sum -c -

mkdir -p "$(dirname "$app")" "$(dirname "$icon")" "$apps"
mv "$tmp" "$app"
chmod 755 "$app"

[ -f "$icon" ] || curl -fsSL -o "$icon" "$raw/wayvr.png"

for f in wayvr wayvr-session; do
  curl -fsSL -o "$apps/$f.desktop" "$raw/$f.desktop"
  sed -i \
    -e "s|^Exec=wayvr|Exec=$app|" \
    -e "s|^X-XR-Plugin-Exec=wayvr|X-XR-Plugin-Exec=$app|" \
    -e "s|^Icon=wayvr|Icon=$icon|" \
    "$apps/$f.desktop"
done

echo "WayVR $version is now installed, start it from your application launcher!"
echo "To update, visit wayvr.org and install again. Uninstall info: see wayvr.org"
