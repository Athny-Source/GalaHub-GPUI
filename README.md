# GalaHub-GPUI

Native GPUI (Rust, Zed's GPUI via `gpui-kit` 1.0) rework of **GalaHub** — the owner's personal media hub.
The Tauri v2 + React app stays the shipping app at `E:/MediaHub`; this repo is the automated, milestone-by-milestone port to a single native Rust stack shared in spirit with Perseus and Homonoia.

## Layout

- `crates/core` — `galahub-core`: UI-agnostic Rust (paths, SQLite hub.db, downloads, source resolvers). Ported from `E:/MediaHub/src-tauri/src` with its tests.
- `crates/app` — `galahub-gpui`: the GPUI window (rail + pages, Ember theme tokens).
- `docs/PORT-PLAN.md` — port order, what maps 1:1 and what does not.
- `AUTOLOOP.md` — the autonomous dev loop procedure + queue (run by a cron job).
- `ROADMAP.md`, `WORKLOG.md` — state across sessions.

## Build / run (Windows, git-bash, nightly toolchain)

```bash
export RUSTUP_HOME="E:/Perseus/spikes/_rustup" RUSTUP_TOOLCHAIN="nightly-x86_64-pc-windows-msvc"
export PATH="/e/Perseus/spikes/_rustup/toolchains/nightly-x86_64-pc-windows-msvc/bin:$PATH"
cargo test -p galahub-core
cargo run -p galahub-gpui
```

(The PATH prefix matters: the rustup `rustc` proxy otherwise resolves a stable toolchain and fails on gpui's `-Z` flags.)

The app reads `%APPDATA%/media-hub/hub.db` **read-only** (override with `GALAHUB_DB`). It never writes the owner's database in M0–M1.

## Build / run (Linux, nightly toolchain)

The `linux` branch is the native Linux port (no WebView2: NEPU/Twitch/IPTV browse
through a CDP-driven Chromium resolver host — see `docs/LINUX.md` for the full
architecture, pacing notes and known upstream caveats).

```bash
# nightly toolchain (stable fails in gpui-macros: `-Z` flag)
rustup toolchain install nightly && rustup override set nightly
cargo test -p galahub-core && cargo test -p galahub-gpui
cargo build --release -p galahub-gpui && install -Dm755 target/release/galahub-gpui ~/.local/bin/galahub-gpui
scripts/linux/run-galahub.sh          # launch
```

Linux state lives under XDG: `$XDG_DATA_HOME/media-hub` (else `~/.local/share/media-hub`)
with `hub.db`; the resolver browser profile is `resolver-profile/` beside it.
Requires a Chromium-family browser for the resolver (Helium/Chromium, see docs/LINUX.md)
and `mpv` for playback.

## Honesty rule

No mock data, no invented stats: an unsupported page shows an explicit "not ported yet" card; an unreadable DB shows the error and the path.
