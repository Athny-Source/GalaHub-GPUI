#!/usr/bin/env bash
#
# build-release.sh — build the GalaHub GPUI app in release mode and install the
# binary where the launcher (scripts/linux/run-galahub.sh) expects it.
#
# It runs `cargo build --release -p galahub-gpui`, then copies the binary to
# ~/.local/bin/galahub-gpui (override with GALAHUB_INSTALL_DIR). The launcher
# also falls back to <repo>/target/release, so the copy is a convenience, not a
# hard requirement.
set -euo pipefail

log() { printf '[build-release] %s\n' "$*" >&2; }

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "${script_dir}/../.." && pwd)"
cd "$repo_root"

export PATH="${HOME}/.cargo/bin:${PATH}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-10}"

log "repo root: ${repo_root}"
log "cargo build --release -p galahub-gpui"
cargo build --release -p galahub-gpui

built="${repo_root}/target/release/galahub-gpui"
if [ ! -x "$built" ]; then
    log "ERROR: expected binary not found at ${built}"
    exit 1
fi

install_dir="${GALAHUB_INSTALL_DIR:-${HOME}/.local/bin}"
mkdir -p "$install_dir"
install -m 0755 "$built" "${install_dir}/galahub-gpui"
log "installed: ${install_dir}/galahub-gpui"
log "done. launch with: scripts/linux/run-galahub.sh"
