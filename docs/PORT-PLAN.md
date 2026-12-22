# Port plan — Tauri GalaHub → GPUI

Reference (read-only): `E:/MediaHub` — Tauri v2 + React, `src-tauri/src` 54 modules / ~45k lines, 303 commands, `src/components` ~109 TS components.

## What maps cleanly to GPUI

| Tauri piece | GPUI target | Notes |
|---|---|---|
| Pure backend modules (db, posters, subtitles, cinejoy, movy pure logic, downloads arg/queue, torrent, trakt, tmdb, releases, stats, organize, playlists, rss_watch, …) | `galahub-core` | Strip `tauri::State`/`AppHandle`/`emit`; plain params + `Result`; keep unit tests. Biggest, most mechanical part — do first (M1). |
| `mpv.rs` IPC + child-window embedding | `crates/app` MP1/MP2 | Named pipe JSON IPC works unchanged; child HWND via `--wid` on the GPUI window (same approach as Perseus `canvas.rs`). |
| SQLite `hub.db` | `galahub-core::db` | Same file, same schema. Read-only until an explicit write milestone with backup. |
| CSS theme tokens (10 palettes) | `theme.rs` | Copy hex values from `src/styles.css`; parity test. |
| Page layouts / nav | GPUI views | Rewrite, not a translation: rail (220 px, `RAIL_PRIMARY` 8 items) + page area.

## What does NOT map cleanly

- **NEPU / Movy resolvers** depend on an embedded browser engine (hidden WebView2 + injected JS + Cloudflare). GPUI has no webview → embed `wry` (WebView2) as a child window, exactly like Perseus's canvas pane (SRC1). This is the one piece that must be proven by a spike before the source pages.
- **HTML/CSS-heavy React components** (≈109) do not translate line-by-line; each page is a GPUI rewrite against the same core data. Dense grids (poster walls), hover previews, drag/drop are GPUI work.
- **Tauri commands** (`invoke`) become direct Rust calls in-process — no IPC layer needed. Good: 303 commands collapse into plain functions.
- **Tauri event bus** (`emit`/`listen`) becomes channels polled by an app tick (Perseus pattern: 50 ms tick).
- **Tauri plugins** used today (opener/shell etc.) become small core helpers (`explorer.exe`/`xdg-open`).

## Explicit non-goals for now

- Not a feature redesign; parity first (AUDIT1 route matrix).
- Not touching `E:/MediaHub` — the Tauri app keeps shipping while the port grows.
- No migrations of the real DB until a write milestone with a backup + rollback script.
