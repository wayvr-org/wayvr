#!/usr/bin/env bash

set -euo pipefail

version=v26.12.0
base="https://github.com/wayvr-org/wayvr/releases/download/${version}"
raw="https://raw.githubusercontent.com/wayvr-org/wayvr/refs/heads/main/wayvr"
app="${HOME}/AppImages/wayvr.appimage"
icon="${HOME}/AppImages/.icons/wayvr"
apps="${HOME}/.local/share/applications"

C_AQUA="\033[38;5;14m"
C_LIME="\033[38;5;10m"
PLAIN="\033[0m"
echo "";
echo -e " ${C_AQUA}⣿⣿⣿⣿⣷⣶⣶⣤⣀⠀⠀⠀⠀⠀⠀${PLAIN}⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀";
echo -e " ${C_AQUA}⣿⣿⡏⠛⠛⠛⠿⢿⣿⣿⣶⣄⠀⠀⠀${PLAIN}⠠⣶⡄⠀⠀⠀⠀⠀⠀⠀⢠⣶⠄⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⢰⣦⠀⠀⠀⠀⢠⣶⠀⢰⣶⣶⣶⣶⣶⣤⡀";
echo -e " ${C_AQUA}⠀⠀⠀⠀⠀⠀⠀⠀⠈⠛⣿⣿⣧⡀⠀${PLAIN}⠀⢻⣷⠀⠀⢰⣿⡆⠀⢀⣿⡟⠀⢀⣴⡶⠶⣦⣶⡆⠀⢰⣦⠀⠀⢰⣶⠀⠈⢿⣧⠀⠀⢀⣿⠏⠀⢸⣿⠀⠀⠀⠈⣿⡇";
echo -e " ${C_AQUA}⣶⣶⡆⠀⠀⠀⠀⠀⠀⠀⠈⢿⣿⣷⠀${PLAIN}⠀⠈⣿⣇⢠⣿⠛⣿⡄⣼⡿⠀⠀⣿⡏⠀⠀⠈⣿⡇⠀⢸⣿⠀⠀⢸⣿⠀⠀⠈⢿⣧⢀⣾⠏⠀⠀⢸⣿⣶⣶⣶⣾⣟⠀";
echo -e " ${C_AQUA}⣿⣿⣷⣶⣶⣦⠀⠀⠀⠀⠀⠸⣿⣿⡇${PLAIN}⠀⠀⠸⣿⣿⠃⠀⠸⣿⣿⠃⠀⠀⢿⣧⣀⣀⣠⣿⡇⠀⢸⣿⣀⣀⣸⣿⠀⠀⠀⠈⣿⣾⡟⠀⠀⠀⢸⣿⠀⠀⠀⠈⣿⡆";
echo -e " ${C_AQUA}⠉⠛⠛⢻⣿⣿⣀⣀⠀⠀⠀⣀⣿⣿⣧${PLAIN}⠀⠀⠀⠙⠃⠀⠀⠀⠙⠋⠀⠀⠀⠀⠙⠛⠛⠉⠙⠃⠀⠀⡙⠛⠛⣹⣿⠀⠀⠀⠀⠈⠋⠀⠀⠀⠀⠈⠛⠀⠀⠀⠀⠙⠛";
echo -e " ${C_AQUA}⠀⠀⠀⠸⣿⣿⣿⣿⠀⠀⠀⣿⣿⣿⣿${PLAIN}⠀        Your way to⠀⠘⠛⠿⠟⠛⠁ enjoy VR on Linux";
echo "";

do_install() {
  echo -e "Installing WayVR ${C_LIME}${version}${PLAIN}..."

  case $(uname -m) in
    x86_64)       arch=x86_64;  sha=e169d81cca498b7c6e3561e8466dbb6879529a323f99376629326e30f7cc98a8 ;;
    aarch64|arm64) arch=aarch64; sha=eb37c4eaf33d254aa8ac3f128c5b3c296b25ed0c017bc0521894d5ebdd610250 ;;
    *) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;;
  esac

  tmp=$(mktemp)
  trap 'rm -f "$tmp"' EXIT

  echo -e "${C_AQUA}"
  curl -fSL -# -o "$tmp" "$base/WayVR-$version-$arch.AppImage"
  echo -e "${PLAIN}"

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

  echo -e "${C_LIME}WayVR $version is now installed, start it from your application launcher!"
  echo -e "${PLAIN}To update, visit wayvr.org and install again. To uninstall, run: install.sh --uninstall"
}

do_uninstall() {
  echo -e "Uninstalling WayVR ${C_LIME}${version}${PLAIN}..."

  rm -fv "$app" "$icon" "$apps/wayvr.desktop" "$apps/wayvr-session.desktop"

  echo -e "${C_LIME}WayVR has been uninstalled."
}

action=do_install;
verb="installed in";

for arg in "$@"; do
  case "$arg" in
    --uninstall) action=do_uninstall; verb="removed from" ;;
    --help) echo -e "--uninstall\tUninstall WayVR"; exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 1 ;;
  esac
done

echo "WayVR will be ${verb} ${apps}."

if { exec 3< /dev/tty; } 2>/dev/null; then
  read -e -p "Continue? [Y/n] " choice <&3 || choice=Y
  exec 3<&-
else
  echo "continuing non-interactively"; choice=Y
fi

[[ -z "$choice" || "$choice" == [Yy]* ]] && "$action" || echo "Cancelled"
