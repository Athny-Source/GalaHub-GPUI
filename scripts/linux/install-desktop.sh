#!/usr/bin/env bash
#
# install-desktop.sh — install a freedesktop .desktop entry (and an icon) so
# GalaHub appears in the application menu / KRunner.
#
# The entry's Exec points at scripts/linux/run-galahub.sh, which sets up the
# X11/XWayland environment (DISPLAY, XAUTHORITY, unset WAYLAND_DISPLAY) that the
# app needs for mpv embedding. A desktop launcher does NOT inherit the session's
# DISPLAY/XAUTHORITY, so the .desktop MUST go through the launcher script rather
# than the binary directly.
#
# Idempotent: re-running overwrites the same files.
set -euo pipefail

log() { printf '[install-desktop] %s\n' "$*" >&2; }

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "${script_dir}/../.." && pwd)"
launcher="${script_dir}/run-galahub.sh"

if [ ! -x "$launcher" ]; then
    chmod +x "$launcher" 2>/dev/null || true
fi
if [ ! -f "$launcher" ]; then
    log "ERROR: launcher not found at ${launcher}"
    exit 1
fi

apps_dir="${XDG_DATA_HOME:-${HOME}/.local/share}/applications"
icon_dir="${XDG_DATA_HOME:-${HOME}/.local/share}/icons/hicolor/scalable/apps"
mkdir -p "$apps_dir" "$icon_dir"

# --- icon (simple scalable placeholder; replace with real art if available) ---
cat > "${icon_dir}/galahub.svg" <<'SVG'
<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
  <rect width="128" height="128" rx="24" fill="#1b1030"/>
  <path d="M40 96V40l24 20 24-20v56" fill="none" stroke="#e0a3ff" stroke-width="8"
        stroke-linecap="round" stroke-linejoin="round"/>
  <circle cx="64" cy="100" r="7" fill="#ffd166"/>
</svg>
SVG

# --- desktop entry ---
desktop_file="${apps_dir}/galahub.desktop"
cat > "$desktop_file" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=GalaHub
GenericName=Media Hub
Comment=Media hub (downloads, library, playback) — X11/XWayland backend
Exec=${launcher} %U
Icon=galahub
Terminal=false
Categories=AudioVideo;Player;Video;
Keywords=media;video;downloads;library;
StartupNotify=true
StartupWMClass=galahub-gpui
EOF
chmod 0644 "$desktop_file"

# Refresh caches if the tools exist (harmless if they don't).
command -v update-desktop-database >/dev/null 2>&1 && \
    update-desktop-database "$apps_dir" >/dev/null 2>&1 || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && \
    gtk-update-icon-cache -f -t "${XDG_DATA_HOME:-${HOME}/.local/share}/icons/hicolor" >/dev/null 2>&1 || true

log "installed: ${desktop_file}"
log "icon:      ${icon_dir}/galahub.svg"
log "Exec:      ${launcher} %U"
log "GalaHub should now appear in your application menu / KRunner."
