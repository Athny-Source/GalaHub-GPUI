# Audit → fix ledger (2026-12-23)

Audit: `deleg_62729e25` (A1 shell, A2 app modules, A3 core modules, A4 cross-cutting) + A0 live walkthrough by the parent.
Fix wave: `deleg_bc11cc4f` (F1–F4) + parent glue. Gate after fixes: `galahub-core` **476 passed / 0 failed / 3 ignored**, `galahub-gpui` **204 passed / 0 failed**, `cargo check --workspace --all-targets` **zero warnings**.

## Fixed

| ID | Sev | Fix |
|----|-----|-----|
| A3-01 | P1 | `organize.rs` char-index slices → byte offsets (`char_indices`, `byte_end_after`); multibyte tests (é, 日本語, emoji) |
| A3-05 | P3 | Windows reserved device names + trailing dot/space sanitised |
| A3-02 | P2 | `plutotv::current_programme` skips empty-title covering slots; bug-pinning test corrected |
| A3-07 | P3 | `--enable-file-urls` only for local inputs (`build_download_args_for_input`); runner + app `job_argv` use it |
| A3-08 | P3 | `mpv_ipc` reader thread + 5 s read timeout + 30 s request timeout |
| A3-04 | P3 | `busy_timeout(5 s)` in `writes::open_rw` and `twitch::open_db` |
| A3-03 | P2 | All hub.db writes behind `writes.rs` gate + backup: gated variants in `iptv` (`iptv_load_url_gated`, `iptv_load_file_gated`, `iptv_remove_source_gated`, `iptv_toggle_fav_*_gated`), `stremio` (`settings_set_gated`, `addons_set_gated`, `addons_disabled_set_gated`, `addon_set_enabled_gated`), `subtitles` (`settings_set_gated`), `nepu` (`SqliteSettingsStore::open_gated`), `arbitration` (`upsert_sample_gated`, `mark_failure_gated`, `penalize_lane_gated`, `probe_and_record_gated`, `apply_failover_gated`); old ungated doors refuse honestly |
| A3-06 | P3 | `subtitles::decode_subtitle_body` 16 MiB output cap (gzip + raw) |
| A2-02 | P2 | Eval pump scoped to the webview's own HWND + children (`WebviewHost::child_hwnd`), bounded; never `hwnd=0` |
| A2-03 | P3 | UI-path `.expect()` in `resolver_host::rank` → honest `Failed` |
| A2-04 | P3 | `probe_top` success is success even when persist fails (`probe_top_recorded` exposes the persist note) |
| A2-05 | P3 | `IpcInbox` cap 256 drop-oldest + `prune_stale` at eval start |
| A2-06 | P3 | `downloads_service::job_argv` single builder used by preview + enqueue (per-job fragment reduction) |
| A2-07 | P3 | `art.rs` held()/held_bytes()/texture_stats() read one LRU source |
| A2-08 / A1-04 | P2 | `movy_status` copy no longer claims "needs the wry resolver host (W2-D)" |
| A1-01 | P1 | Home DOWNLOADS card derives from the real `DownloadsState`/counts |
| A1-02 | P2 | per-lane speed rows (`sources_ui::lane_speed_line`) |
| A1-03 | P2 | `source_note` cleared on rail nav |
| A1-05 | P2 | watch_history written with real mpv position/duration on start/pause/stop (completed ≥95 %) |
| A1-06/07 | P3 | player pill glyphs fit the circle; RESOLVER_LIVE_NOTE reworded |
| A1-08 | P3 | calendar month caret removed (real ‹ › steppers); lists filter to the selected month + "N more … outside" note |
| A1-12 | P3 | player poll loop exits on no-player/end/idle grace and re-arms on play |
| L1 | P1 | duplicated quality suffix collapsed (`titles::collapse_quality`) |
| L2 | P1 | hash stems → "Untitled file", URLs/m3u8/HLS plumbing names → "Video stream", snake-noise filenames prettified (`titles.rs`, 16 tests) |
| L3 | P1 | titles clamp to 2 lines; Library cards no longer overflow |
| L4 | P1 | Discover SOURCES pane shows the same real statuses as the Sources tab; status text clamped inside the pane (L8) |
| L5/L6 | P2/P3 | calendar month scope consistent; chip selected/unselected styling unambiguous |
| L7 | P3 | `watched` green → theme token `watched` (0x2dd4bf, WCAG ≥4.5:1) |
| — | — | twitch favourite add/remove backed up through `writes::open_write_session` |
| — | — | IPTV "+ Add list from URL / from file" enabled through `iptv_load_*_gated` (write gate + backup); honest read-only note when the gate is closed |
| A4 P2 | P2 | PARITY.md Downloads gap paragraph corrected (no longer "1-line stubs") |

## Open (known, documented)

- **A2-01 / A4 P2 — resolve blocks the UI thread.** `ResolverWebviews` are `!Send` (WebView2 on the UI thread), `ResolverService` is straight-line sync → dozens of blocking evals per resolve. Documented as a KNOWN-LIMITATION block in `resolver_host.rs`; the fix is a shell-side stepped/async resolve state machine (next milestone).
- **Live WebView2 resolver path unverified** (HWND-scoped pump, Cloudflare walls, mpv gets no source headers — `play_path` takes only a path; needs a header-aware loadfile pass).
- ~~`vendor/mpv/mpv.exe` missing~~ — **fixed:** mpv v0.42.0-269-gafd386480 (shinchiro 20261210 build) + d3dcompiler_43.dll in `vendor/mpv/`; `tools/` has yt-dlp, ffmpeg, ffprobe.
- ~~No clippy~~ — **fixed:** `rustup component add clippy` for the pinned nightly; `cargo clippy --workspace --all-targets` → 0 errors, 115 style warnings (collapsible_if 40, doc indentation 20, type_complexity 6, field_reassign 5, minor lints); triaged — none functional (the only two logic-shaped lints are benign: iptv.rs referer/referrer branches set different fields; discover.rs `!(mib_s > 0.0)` is the intended NaN-safe check).
- **Concept gaps (intentional):** TV/Anime have no hero banner; Sources has no per-card toggles / "Fastest lanes" panel; Settings has no theme picker (honest read-only).

## Live verification round (2026-12-23 22:05) — after vendoring mpv

Fixed live-only bugs (not visible to static audit):
- `mpv_ipc::pipe_name()` used a single-backslash prefix → mpv created pipe `pipe\galahub-mpv-N`, client failed `os error 3`. Fixed to `\\.\pipe\...` + bare name to mpv.
- mpv IPC reader-thread transport deadlocked after the first reply (write blocked forever = UI freeze on PLAY). Replaced with single-handle `PeekNamedPipe` polling inside the bounded read timeout.
- Logical→physical px mix-up in `video_rect` / `content_rect` call sites (300% DPI) → embedded video was 1/3 size in a corner; fixed both.
- Library card ▶ + Home Continue ▶ bypassed the resolver for non-direct rows (`nepu:<id>` handed to mpv). New `play_target()` routes direct vs resolve; `titles::search_query` strips quality tags; Home shows the note bar.

Verified working live: embedded mpv video plays full-size inside the window, honest "writes are disabled" note, "playback ended" transition, app responsive throughout.
Verified mechanically live: async resolve shows "Resolving … via Cinejoy → Movy → NEPU…", does not block the UI, and returns the real per-source failure list (`cinejoy: HTTP 502 · movy: numeric tmdb id required · nepu: cloudflare-challenge page not ready after 90s`).

Still open / next:
- **NEPU Cloudflare challenge in the hidden WebView2 host never clears** (needs visible/interactive host or a different challenge strategy).
- **Movy needs a numeric TMDB id** — library rows store `nepu:<id>` only, so title-only resolves always skip Movy; pass a resolved TMDB id when available.
- **Cinejoy returned HTTP 502** at test time (may be upstream/transient — re-test).
- mpv still receives no source `Referer`/`User-Agent` headers from a resolved stream (`play_path` takes a path only).


## Resolver + playback fixes (2026-12-23 23:xx)

Fixed the 22:05 live failures; re-verified live.
- **NEPU Cloudflare cleared.** Root cause was GPUI-port gaps: hosts built hidden + with **no `init_script`** (`nepu::INIT_JS`/`movy::INIT_JS` never injected → `__nepuReady` undefined) and a hidden WebView2 suspends rendering. Now built with `WebviewHost::build_offscreen` (visible popup at (-32000,-32000), throttling disabled) + the source `INIT_JS`. Live: `[resolve] PLAYABLE … via nepu (1080p) from nepu/nepu-resolver` (3×).
- **Source headers forwarded to mpv:** `PlayerSession::load_with_headers` sets `http-header-fields` before `loadfile`; live-confirmed on the running mpv.
- **Audio-only, no video → fixed:** best-effort `poll()` + `video_active`-gated child visibility + `WS_VISIBLE` child creation + 150 s startup grace + 2-idle-tick end. Live: `GalaHubMpvChildView` visible during NEPU playback (was hidden).
- **Posters:** one-shot startup fill downloads recommendation posters + hub cache rows into the U8a store; live: 11 files.
- **Home:** Source Hubs removed; "PICKED FOR YOU" added from `db::recommendations`.
- **Cinejoy** resolves live again (oracle intermittent); **Movy** TMDB-id wiring landed but not live-verified.
- Gate: core 490/3 ignored, app 217, zero warnings.
- Still open: live Movy resolve; Cinejoy `enc-dec.app` oracle flakiness; the OS capture path does not include the DXGI-composited mpv child in a per-window grab (full-screen/vision captures showed the picture, a window-handle grab did not).

## TV/Anime catalog browsers + source copy + Calendar/Home art (2026-12-24, live-verified)

Owner follow-up ("still needs work"); the TV/Anime tabs were library-only dead ends. This round (all live-verified with window captures):
- **TV & Anime = live NEPU catalog browsers.** New `catalog.rs` view-model + a `Library` / `NEPU catalog` toggle per tab; the catalog browse runs off the UI thread over the shared off-screen WebView2 host + `ResolverPump` (`ResolverService::nepu_browse`), rendering a poster wall with real art and a per-card ▶ PLAY (`ResolverService::nepu_play_from_page` browses the card's page → first stream, or first episode for a series → `resolve_with`).
  - Live: `[catalog] TV https://nepu.us/shows -> 20 row(s)`, `[catalog] Anime https://nepu.us/anime -> 20 row(s)`; both grids show 20 cards with real posters (SUB/DUB anime titles on the Anime tab); a card PLAY resolved `[catalog] PLAYABLE Twenty Twenty Six (2026): https://nepu.us/ajax/hls?… (Full HD · Full HD)`. Play test run muted; no panics.
- **Source-status copy updated** (`sources_ui.rs`, shared by the Discover pane + Sources hub + source pages): NEPU "verified live (1080p)", Cinejoy "HTTP API resolve · verified live", Movy "wired (TMDB id lookup + off-screen host) — no live resolve yet"; Pluto/others keep "not probed yet". Live-confirmed on the Discover SOURCES pane.
- **Calendar posters** (`releases::release_poster_url` + startup prefetch): release rows now render the real TMDB poster (was a gradient tile). Live: 4/4 rows show posters.
- **Home Spotlight hero** (`home::pick_hero`): skips `Untitled file`/`Video stream` newest picks for a titled one. Live hero = "Avengers: Doomsday".
- Gate: `cargo check --workspace --all-targets` 0 warnings; core **491 passed / 3 ignored**; app **229 passed**.
- Still open: live Movy resolve; Cinejoy oracle flakiness; catalog paging ("load more") not wired.
