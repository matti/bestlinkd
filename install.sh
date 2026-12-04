#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BIN_SRC="${1:-$ROOT/target/release/bestlinkd}"
UNIT_DIR="$HOME/.config/systemd/user"
EXT_UUID="bestlinkd@matti.github.io"
EXT_SRC="$ROOT/gnome-extension/$EXT_UUID"
EXT_DST="$HOME/.local/share/gnome-shell/extensions/$EXT_UUID"

if [[ ! -x "$BIN_SRC" ]]; then
    echo "ERROR: binary not found at $BIN_SRC (build first inside Podman)" >&2
    exit 1
fi

echo "==> Installing binary to ~/.local/bin/bestlinkd"
mkdir -p "$HOME/.local/bin"
install -m 0755 "$BIN_SRC" "$HOME/.local/bin/bestlinkd"

echo "==> Installing systemd --user service"
mkdir -p "$UNIT_DIR"
cp "$ROOT/systemd/bestlinkd.service" "$UNIT_DIR/bestlinkd.service"
systemctl --user daemon-reload
systemctl --user enable --now bestlinkd.service

if [[ -d "$EXT_SRC" ]] && command -v gnome-shell >/dev/null 2>&1; then
    echo "==> Installing GNOME Shell extension ($EXT_UUID)"
    mkdir -p "$(dirname "$EXT_DST")"
    rm -rf "$EXT_DST"
    cp -r "$EXT_SRC" "$EXT_DST"
    if gnome-extensions enable "$EXT_UUID" 2>/dev/null; then
        echo "    Extension enabled."
    else
        echo "    Extension copied to $EXT_DST (log out and back in on Wayland to load it, then run: gnome-extensions enable $EXT_UUID)"
    fi
fi

echo ""
echo "Done! Verify with: bestlinkd status"
