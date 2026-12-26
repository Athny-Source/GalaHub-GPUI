#!/usr/bin/env bash
#
# run-galahub.sh — launch the GalaHub GPUI app from a Linux desktop session.
#
# WHY THIS EXISTS
#   GalaHub embeds mpv for playback by handing mpv an X11 window id. GPUI can
#   only provide that on its X11/XWayland backend, so this launcher:
#     * forces the X11 backend by UNSETTING WAYLAND_DISPLAY,
#     * discovers the XWayland DISPLAY and the session's XAUTHORITY,
#     * sets XDG_RUNTIME_DIR,
#   then execs the release binary with whatever args you pass (e.g. --probe).
#
#   On KDE Plasma Wayland the session's xauth file lives at
#   /run/user/$UID/xauth_XXXX (there is usually NO ~/.Xauthority), and a
#   desktop-launched script may not inherit DISPLAY/XAUTHORITY, so we look them
#   up from the systemd user environment and from running session processes.
#
# USAGE
#   scripts/linux/run-galahub.sh [--probe|...]      # all args passed through
#   GALAHUB_BIN=/path/to/galahub-gpui scripts/linux/run-galahub.sh
#
# Everything is logged to stderr so it is visible in a terminal or the journal.
set -euo pipefail

log() { printf '[run-galahub] %s\n' "$*" >&2; }

UID_NUM="$(id -u)"

# --------------------------------------------------------------------------
# 1. XDG_RUNTIME_DIR (systemd/XDG session bus socket lives here)
# --------------------------------------------------------------------------
if [ -z "${XDG_RUNTIME_DIR:-}" ] || [ ! -d "${XDG_RUNTIME_DIR:-/nonexistent}" ]; then
    if [ -d "/run/user/${UID_NUM}" ]; then
        export XDG_RUNTIME_DIR="/run/user/${UID_NUM}"
    fi
fi

# --------------------------------------------------------------------------
# 2. Discover the session environment (DISPLAY + XAUTHORITY).
#    Priority: already-set & usable > systemd user env > session process > glob.
# --------------------------------------------------------------------------
# Read KEY from `systemctl --user show-environment` (KDE exports DISPLAY and
# XAUTHORITY there). Echoes nothing if unavailable.
from_systemd() {
    local key="$1"
    command -v systemctl >/dev/null 2>&1 || return 0
    systemctl --user show-environment 2>/dev/null \
        | sed -n "s/^${key}=//p" | head -n1
}

# Read KEY from the environ of a running GUI session process. Iterates likely
# holders of the real session env (plasmashell, Xwayland, ksmserver, ...).
from_session_proc() {
    local key="$1" p comm
    for comm in plasmashell Xwayland kwin_wayland ksmserver kded6 gnome-shell mutter; do
        while read -r p; do
            [ -n "$p" ] || continue
            # /proc/<pid>/environ is NUL-separated; some procs are unreadable.
            tr '\0' '\n' < "/proc/${p}/environ" 2>/dev/null \
                | sed -n "s/^${key}=//p" | head -n1
        done < <(pgrep -u "${UID_NUM}" -x "$comm" 2>/dev/null)
    done
}

# ---- DISPLAY -------------------------------------------------------------
if [ -z "${DISPLAY:-}" ]; then
    DISPLAY="$(from_systemd DISPLAY || true)"
fi
if [ -z "${DISPLAY:-}" ]; then
    DISPLAY="$(from_session_proc DISPLAY || true)"
fi
# Last resort: KDE's XWayland almost always listens on :0.
: "${DISPLAY:=:0}"
export DISPLAY
log "DISPLAY=${DISPLAY}"

# ---- XAUTHORITY ----------------------------------------------------------
# Keep an already-set value only if the file actually exists & is readable.
if [ -n "${XAUTHORITY:-}" ] && [ ! -r "${XAUTHORITY}" ]; then
    log "XAUTHORITY=${XAUTHORITY} is not readable — rediscovering"
    unset XAUTHORITY
fi
if [ -z "${XAUTHORITY:-}" ]; then
    XAUTHORITY="$(from_systemd XAUTHORITY || true)"
fi
if [ -z "${XAUTHORITY:-}" ] || [ ! -r "${XAUTHORITY:-/nonexistent}" ]; then
    XAUTHORITY="$(from_session_proc XAUTHORITY || true)"
fi
# Glob fallback: newest /run/user/$UID/xauth_* (KDE names them xauth_XXXXXX).
if [ -z "${XAUTHORITY:-}" ] || [ ! -r "${XAUTHORITY:-/nonexistent}" ]; then
    newest="$(ls -1t /run/user/"${UID_NUM}"/xauth_* 2>/dev/null | head -n1 || true)"
    [ -n "${newest:-}" ] && XAUTHORITY="$newest"
fi
# Conventional fallback.
if [ -z "${XAUTHORITY:-}" ] && [ -r "${HOME:-/nonexistent}/.Xauthority" ]; then
    XAUTHORITY="${HOME}/.Xauthority"
fi
if [ -n "${XAUTHORITY:-}" ]; then
    export XAUTHORITY
    log "XAUTHORITY=${XAUTHORITY}"
else
    log "WARNING: no XAUTHORITY found — the X connection may be refused"
fi

# --------------------------------------------------------------------------
# 3. Force the X11 backend: GPUI uses Wayland when WAYLAND_DISPLAY is set, but
#    mpv embedding needs an X11 window id. Clearing it makes winit/GPUI pick X11.
# --------------------------------------------------------------------------
if [ -n "${WAYLAND_DISPLAY:-}" ]; then
    log "unsetting WAYLAND_DISPLAY=${WAYLAND_DISPLAY} (forcing X11/XWayland backend)"
    unset WAYLAND_DISPLAY
fi
# Belt-and-braces: tell winit/Wayland clients to prefer X11 where honoured.
export WINIT_UNIX_BACKEND="${WINIT_UNIX_BACKEND:-x11}"

# --------------------------------------------------------------------------
# 3b. Enable hub.db writes by default (settings, tracking, playlists, the
#     recommender, IPTV playlists, RSS feeds, auto-download). The write gate is
#     a Linux-port safety switch; on the owner's desktop it should be on unless
#     explicitly overridden with GALAHUB_ALLOW_WRITES=0.
# --------------------------------------------------------------------------
export GALAHUB_ALLOW_WRITES="${GALAHUB_ALLOW_WRITES:-1}"

# --------------------------------------------------------------------------
# 4. Locate the binary.
# --------------------------------------------------------------------------
script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "${script_dir}/../.." && pwd)"

find_bin() {
    for cand in \
        "${GALAHUB_BIN:-}" \
        "${HOME}/.local/bin/galahub-gpui" \
        "${repo_root}/target/release/galahub-gpui" \
        "${repo_root}/target/debug/galahub-gpui"
    do
        [ -n "$cand" ] && [ -x "$cand" ] && { printf '%s\n' "$cand"; return 0; }
    done
    return 1
}

if ! BIN="$(find_bin)"; then
    log "ERROR: no galahub-gpui binary found."
    log "  build one with: scripts/linux/build-release.sh"
    log "  or set GALAHUB_BIN=/path/to/galahub-gpui"
    exit 1
fi
log "exec ${BIN} $*"

# exec so the app is PID 1 of this script (signals go straight to it).
exec "$BIN" "$@"
