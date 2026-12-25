# GalaHub on Linux — port notes

GalaHub is being ported from the Windows/Tauri original (`E:/MediaHub`) to a
native GPUI app. This document covers running the **GPUI build** on Linux
(developed on Nobara 44 / Fedora, KDE Plasma **Wayland** session).

> Scope: these notes describe the current state of the port. Read the "What
> works / what is still missing" section before filing a bug — several features
> are intentionally not wired yet on Linux.

---

## 1. System dependencies

Runtime + build deps, installed once:

```bash
sudo dnf install -y \
    webkit2gtk4.1-devel gtk3-devel libX11-devel libxcb-devel \
    vulkan-devel vulkan-loader-devel \
    libxkbcommon libxkbcommon-x11 wayland-devel \
    fontconfig-devel freetype-devel alsa-lib-devel pipewire-devel \
    clang mold cmake \
    mpv yt-dlp ffmpeg
```

Why each group:

| Package(s) | Needed for |
|---|---|
| `webkit2gtk4.1-devel`, `gtk3-devel` | `wry` still compiles on Linux for the shared crate; the Linux resolver itself uses a CDP-driven Chromium instead (see §6) |
| `libX11-devel`, `libxcb-devel` | X11 window embedding for mpv playback (`--wid=<xid>`) |
| `vulkan-*-devel`, `libxkbcommon*`, `wayland-devel`, `fontconfig/freetype-devel` | GPUI's renderer / windowing / text stack |
| `alsa-lib-devel`, `pipewire-devel` | audio output backends |
| `clang`, `mold`, `cmake` | building native deps (rusqlite bundled, etc.) |
| `mpv` | playback (system package; the app spawns `mpv`) |
| `yt-dlp`, `ffmpeg` | downloads (yt-dlp resolves `ffmpeg`/`ffprobe` on `PATH`) |

`yt-dlp` and `node` must be on `PATH` (yt-dlp is invoked with
`--js-runtimes node`; without a JS runtime some sites fall back to a slower
extractor, and a missing one only produces a yt-dlp warning, not a failure).

Rust **nightly** is required (`rust-toolchain.toml` pins `channel = "nightly"`).

---

## 2. Build

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_BUILD_JOBS=10        # optional

# Release build + install the binary to ~/.local/bin/galahub-gpui
scripts/linux/build-release.sh

# …or a plain debug build
cargo build -p galahub-gpui
```

`build-release.sh` runs `cargo build --release -p galahub-gpui` and copies the
result to `~/.local/bin/galahub-gpui` (override the destination with
`GALAHUB_INSTALL_DIR`). The launcher will also find `target/release/` and
`target/debug/` directly, so the copy is a convenience, not a requirement.

Run the test suites:

```bash
cargo test -p galahub-core
cargo test -p galahub-gpui
```

---

## 3. Run

**Always launch through the launcher**, not the binary directly:

```bash
scripts/linux/run-galahub.sh            # normal launch
scripts/linux/run-galahub.sh --probe 5  # args are passed straight through
```

The launcher does four things a desktop session needs and a bare
`./galahub-gpui` does not:

1. Discovers **`DISPLAY`** (the XWayland display, usually `:0`).
2. Discovers **`XAUTHORITY`** — on KDE Plasma Wayland this is
   `/run/user/$UID/xauth_XXXXXX`; **there is no `~/.Xauthority`** on this
   machine, and a desktop-launched process does not inherit the session env, so
   the launcher reads it from `systemctl --user show-environment`, then from a
   running session process's `/proc/<pid>/environ`, then globs
   `/run/user/$UID/xauth_*`.
3. **Unsets `WAYLAND_DISPLAY`** so GPUI/winit uses the X11 (XWayland) backend.
4. Sets `XDG_RUNTIME_DIR` and `exec`s the binary.

Override the binary with `GALAHUB_BIN=/path/to/galahub-gpui` if needed.

### Desktop entry / application menu

```bash
scripts/linux/install-desktop.sh
```

This writes `~/.local/share/applications/galahub.desktop` (Exec → the launcher)
plus a scalable icon under `~/.local/share/icons/hicolor/`. GalaHub then appears
in the application menu / KRunner. The `Exec` path points at the launcher inside
this repo; if you move the repo, re-run the script.

---

## 4. Why X11 (XWayland) is required

Playback embeds mpv **inside** the app window by handing mpv an X11 window id
(`mpv --wid=<xid>`). GPUI can only produce such an id when it is itself an X11
client. On a pure Wayland surface there is no X11 id, so mpv cannot be embedded.
Therefore the app must run with the **X11/XWayland** backend, which is why the
launcher clears `WAYLAND_DISPLAY`. (This matches the Windows build, which
embeds mpv via a child `HWND`.)

---

## 5. Data directory

On Linux the per-user data lives under the XDG data dir:

```
$XDG_DATA_HOME/media-hub/   # else ~/.local/share/media-hub/
├── hub.db                  # SQLite store (created on first launch)
├── downloads/              # completed downloads land here
├── subs/                   # subtitles
└── gpui-prefs.json         # UI preferences
```

`GALAHUB_DB` overrides the `hub.db` path. The Windows build used
`%APPDATA%/media-hub`.

---

## 6. What works vs. what is still missing

**Works on Linux today**

- App window launches (X11/XWayland backend), navigation, theming.
- `hub.db` is bootstrapped and read (settings, library, posters cache).
- Home CPU/RAM/network readouts — real `/proc` counters.
- Downloads: queue, concurrency, pause/resume/cancel/retry, progress parsing,
  SponsorBlock flags, disk-space guard (guard is a no-op on Linux — see below).
- Downloads shell out to the **system** `yt-dlp`; `ffmpeg`/`ffprobe` resolve on
  `PATH`. Pause/cancel kill the yt-dlp process **group** on Linux (the Unix
  counterpart of Windows' `taskkill /T /F`).
- mpv playback embedding via X11 (`mpv_window` X11 path); the system `mpv` is
  used (`GALAHUB_MPV` overrides it).
- Opening a finished file uses `xdg-open`.

**Still missing / in progress on Linux**

- **Source resolvers — implemented via a CDP-driven Chromium** (`crates/app/src/webview_linux.rs`),
  not WebKitGTK: the Linux `WebviewHost` launches a Chromium-family browser
  (`$GALAHUB_BROWSER`, else `/opt/helium/helium` → `/usr/bin/chromium` →
  `/usr/bin/chromium-browser` → `google-chrome` → `brave-browser` → `microsoft-edge`,
  else `PATH`) as a **separate headed-but-off-screen process**, sharing one
  persistent profile at `~/.local/share/media-hub/resolver-profile` (so the
  Cloudflare clearance survives across runs and hosts), and drives it over the
  DevTools Protocol (websocket). `init_script` is injected with
  `Page.addScriptToEvaluateOnNewDocument`, `window.ipc` is a `Runtime.addBinding`
  bridge, and `eval`/`eval_with_callback` are `Runtime.evaluate` round-trips. A
  leftover browser on the profile is **adopted** when its DevTools port answers
  (or killed and relaunched when it doesn't).
  - **Verified live on this machine**: NEPU catalog browse (Discover/Movies/Anime
    load real rows + posters) and the full Cinejoy → Movy → NEPU resolve of a
    movie to a playable 1080p HLS URL with Referer headers (`cargo test -p
    galahub-gpui live_ -- --ignored --nocapture`, see `live_nepu_loads_and_init_script_runs`
    and `live_resolver_resolve_movie_over_cdp` in `shell.rs`).
  - Movy's two-host path and Cinejoy run through the same hosts; only the NEPU
    path is live-verified. A missing Chromium-family browser yields an honest
    error note (set `GALAHUB_BROWSER`).
- **Disk-space guard.** `system::free_bytes_for` returns `None` on Linux (no
  live probe ported), so the pre-download free-space check is skipped. A full
  disk will surface as a yt-dlp write error rather than an up-front refusal.
- `--windows-filenames` is still passed to yt-dlp (filename hygiene parity with
  the Windows build); harmless on Linux, just conservative about characters.

Anything not listed as "works" should be treated as unverified on Linux.

---

## 7. Manual test checklist

Run through this after building. Tick each item only when it actually behaves.

- [ ] `scripts/linux/run-galahub.sh` opens the GalaHub window; the launcher log
      prints the discovered `DISPLAY` and `XAUTHORITY`.
- [ ] `scripts/linux/run-galahub.sh --probe 5` shows the mpv child window and
      exits after ~5 s (MP2 manual visual check).
- [ ] With the window open, `wmctrl -l` (run as
      `DISPLAY=:0 XAUTHORITY=/run/user/$(id -u)/xauth_* wmctrl -l`) lists a
      `GalaHub` window.
- [ ] The app reads/writes `~/.local/share/media-hub/hub.db` (first run creates
      it; the log prints `[hub.db] ready at …`).
- [ ] Home page shows a real CPU % / RAM reading (not `--`).
- [ ] Downloads tab: enqueue a direct media URL (e.g. a plain `.mp4`/`.m3u8`);
      progress % and speed update; the file appears under
      `~/.local/share/media-hub/downloads/`.
- [ ] Pause an in-flight download, then resume — it continues (`--continue`),
      and no orphaned `yt-dlp`/`ffmpeg` processes remain after pause/cancel
      (`pgrep -a yt-dlp`).
- [ ] Play a finished local file → the video paints **inside** the app window
      (proves X11 `--wid` embedding); `xdg-open` on "reveal file" works.
- [ ] Direct-URL playback (a direct stream URL) starts in the embedded player.
- [ ] Discover/Movies/Anime load the live NEPU catalog (cards + posters); a
      hidden off-screen `Helium`/`Chromium` resolver window exists while the app
      runs (not visible on screen, not in the task list).
- [ ] PLAY on a catalog card resolves and starts playback in the embedded
      player (or shows the per-source honest failure list).
- [ ] `scripts/linux/install-desktop.sh` then launching GalaHub from the
      application menu / KRunner opens the same window.

---

## 8. Troubleshooting

- **"cannot open display" / window never appears.** `DISPLAY`/`XAUTHORITY` were
  not found. Run the launcher from a terminal in the session and read its stderr
  log; set `DISPLAY=:0 XAUTHORITY=/run/user/$(id -u)/xauth_*` manually to test.
- **`mpv not found` note.** Install it (`sudo dnf install mpv`) or set
  `GALAHUB_MPV=/path/to/mpv`.
- **`yt-dlp not found` in the Downloads tab.** Install it
  (`sudo dnf install yt-dlp`) — the app resolves it on `PATH`.
- **Resolver errors / "no Chromium-family browser found".** The Linux resolver
  needs a Chromium-family browser (`/opt/helium/helium`, `chromium`,
  `google-chrome`, …). Set `GALAHUB_BROWSER=/path/to/browser`. If a previously
  killed run left a browser holding the resolver profile, the next launch
  adopts it when its DevTools port answers, otherwise kills and relaunches it.
- **`webview-linux` log lines.** They go to stderr (visible in the launcher /
  terminal output); a resolver failure is also shown as a note in the UI.
- **Video plays in a separate window instead of embedded.** You are on the
  Wayland backend — make sure you launched via the launcher (which unsets
  `WAYLAND_DISPLAY`).
