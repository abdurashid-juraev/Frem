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
        export PATH="$PATH:$HOME/.cargo/bin"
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

# Clean up legacy LocalShot installation artifacts (never touch localshot-keys signing keys)
rm -f \
    "$BIN_DIR/localshot" \
    "$APP_DIR/localshot.desktop" \
    "$AUTOSTART_DIR/localshot.desktop" \
    "$ICON_DIR/localshot.svg" \
    "$PREFIX/share/icons/localshot.svg" \
    "$HOME/Desktop/LocalShot.desktop" \
    "$HOME/Desktop/localshot.desktop"
rm -rf \
    "${XDG_CONFIG_HOME:-$HOME/.config}/localshot" \
    "${XDG_CACHE_HOME:-$HOME/.cache}/localshot"
rmdir "$HOME/Videos/LocalShot" 2>/dev/null || true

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

# Migrate legacy LocalShot GNOME entries and register Frem shortcuts on GNOME sessions
if [[ "${XDG_CURRENT_DESKTOP:-}" == *GNOME* ]] && command -v gsettings >/dev/null 2>&1; then
    if command -v dconf >/dev/null 2>&1; then
        dconf reset -f /org/gnome/desktop/notifications/application/localshot/ 2>/dev/null || true
        for legacy_kb in localshot localshot-area localshot-full localshot-record; do
            dconf reset -f "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/${legacy_kb}/" 2>/dev/null || true
        done
    fi

    if command -v python3 >/dev/null 2>&1; then
        FREM_BIN="$BIN_DIR/frem" python3 - <<'PY' || true
import ast
import os
import subprocess

frem_bin = os.environ["FREM_BIN"]
base = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings"
schema_list = "org.gnome.settings-daemon.plugins.media-keys"
schema_item = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding"

def gset(args):
    subprocess.run(["gsettings", *args], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

raw = subprocess.check_output(
    ["gsettings", "get", schema_list, "custom-keybindings"],
    text=True,
).strip()

if raw.startswith("@as"):
    current = []
else:
    try:
        current = list(ast.literal_eval(raw))
    except Exception:
        current = []

# Remove stale localshot/frem entries while preserving unrelated user custom shortcuts
kept = []
for path in current:
    if any(tag in path for tag in ("/localshot", "/frem")):
        continue
    cmd_proc = subprocess.run(
        ["gsettings", "get", f"{schema_item}:{path}", "command"],
        capture_output=True,
        text=True,
    )
    if "localshot" in cmd_proc.stdout.lower():
        if os.path.exists("/usr/bin/dconf"):
            subprocess.run(["dconf", "reset", "-f", path], check=False)
        continue
    kept.append(path)

# Also clean any orphaned customN dconf entries pointing to localshot, and keep valid non-localshot customN entries
if os.path.exists("/usr/bin/dconf"):
    dump = subprocess.run(["dconf", "list", f"{base}/"], capture_output=True, text=True)
    for sub in dump.stdout.splitlines():
        sub_path = f"{base}/{sub}"
        if not sub_path.endswith("/"):
            continue
        if any(tag in sub_path for tag in ("/localshot", "/frem")):
            continue
        cmd_proc = subprocess.run(
            ["gsettings", "get", f"{schema_item}:{sub_path}", "command"],
            capture_output=True,
            text=True,
        )
        cmd_val = cmd_proc.stdout.strip().strip("'")
        if "localshot" in cmd_val.lower():
            subprocess.run(["dconf", "reset", "-f", sub_path], check=False)
        elif cmd_val and sub_path not in kept:
            kept.append(sub_path)

# Remove ghost 'localshot' entry from GNOME notification settings app list
notif_proc = subprocess.run(
    ["gsettings", "get", "org.gnome.desktop.notifications", "application-children"],
    capture_output=True,
    text=True,
)
if notif_proc.returncode == 0 and "localshot" in notif_proc.stdout:
    try:
        apps = [a for a in ast.literal_eval(notif_proc.stdout.strip()) if a != "localshot"]
        gset(["set", "org.gnome.desktop.notifications", "application-children", repr(apps)])
    except Exception:
        pass

frem_entries = [
    (f"{base}/frem-area/", "Frem Area", f"{frem_bin} --area", "Print"),
    (f"{base}/frem-full/", "Frem Full Screen", f"{frem_bin} --full", "<Shift>Print"),
    (f"{base}/frem-record/", "Frem Record Area", f"{frem_bin} --record-area", "<Control><Alt>r"),
]

for path, name, cmd, binding in frem_entries:
    kept.append(path)
    gset(["set", f"{schema_item}:{path}", "name", name])
    gset(["set", f"{schema_item}:{path}", "command", cmd])
    gset(["set", f"{schema_item}:{path}", "binding", binding])

# Free built-in GNOME Print / Shift+Print conflicts so Frem receives them cleanly
gset(["set", "org.gnome.shell.keybindings", "show-screenshot-ui", "[]"])
gset(["set", "org.gnome.shell.keybindings", "screenshot", "[]"])
gset(["set", schema_list, "custom-keybindings", repr(kept)])
PY
    fi
fi

# Start the new Frem daemon fully detached in its own session
if command -v setsid >/dev/null 2>&1; then
    setsid -f "$BIN_DIR/frem" --daemon >/dev/null 2>&1 </dev/null
else
    nohup "$BIN_DIR/frem" --daemon >/dev/null 2>&1 </dev/null &
fi

echo "Frem installed successfully!"
echo "  Binary:    $BIN_DIR/frem"
echo "  Desktop:   $APP_DIR/frem.desktop"
echo "  Autostart: $AUTOSTART_DIR/frem.desktop"
echo "  Icon:      $ICON_DIR/frem.svg"
echo "  Daemon:    started in background"
