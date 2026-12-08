#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
APP_DIR="$PREFIX/share/applications"
ICON_DIR="$PREFIX/share/icons/hicolor/scalable/apps"
AUTOSTART_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"

echo "Installing Frem to $PREFIX..."

if ! command -v cargo >/dev/null 2>&1; then
    if [ -f "$HOME/.cargo/bin/cargo" ]; then
        export PATH="$HOME/.cargo/bin:$PATH"
    fi
fi

# Prefer system pkg-config so any wrapper in ~/.cargo/bin doesn't shadow it
if [ -z "${PKG_CONFIG:-}" ] && [ -x /usr/bin/pkg-config ]; then
    export PKG_CONFIG=/usr/bin/pkg-config
fi

echo "Building release binary..."
cargo build --release --manifest-path "$DIR/Cargo.toml"

# Stop running legacy LocalShot or previous Frem daemons cleanly
if command -v localshot >/dev/null 2>&1; then
    localshot --quit 2>/dev/null || true
fi
if [ -x "$BIN_DIR/frem" ]; then
    "$BIN_DIR/frem" --quit 2>/dev/null || true
fi
pkill -x localshot 2>/dev/null || true
pkill -x frem 2>/dev/null || true

# Clean up legacy LocalShot installation artifacts
rm -f \
    "$BIN_DIR/localshot" \
    "$APP_DIR/localshot.desktop" \
    "$AUTOSTART_DIR/localshot.desktop" \
    "$ICON_DIR/localshot.svg"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR" "$AUTOSTART_DIR"

install -m 755 "$DIR/target/release/frem" "$BIN_DIR/frem"
install -m 644 "$DIR/assets/icon.svg" "$ICON_DIR/frem.svg"
sed "s|^Exec=frem|Exec=$BIN_DIR/frem|" "$DIR/assets/frem.desktop" > "$APP_DIR/frem.desktop"
chmod 644 "$APP_DIR/frem.desktop"
sed "s|^Exec=frem|Exec=$BIN_DIR/frem|" "$DIR/assets/frem-autostart.desktop" > "$AUTOSTART_DIR/frem.desktop"
chmod 644 "$AUTOSTART_DIR/frem.desktop"

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" 2>/dev/null || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" 2>/dev/null || true
fi

# Start the new Frem daemon in the background
nohup "$BIN_DIR/frem" --daemon >/dev/null 2>&1 &

echo "Frem installed successfully!"
echo "  Binary:    $BIN_DIR/frem"
echo "  Desktop:   $APP_DIR/frem.desktop"
echo "  Autostart: $AUTOSTART_DIR/frem.desktop"
echo "  Icon:      $ICON_DIR/frem.svg"
echo "  Daemon:    started in background"
