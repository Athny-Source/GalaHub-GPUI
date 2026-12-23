# GalaHub GPUI autonomous loop — procedure

You are the **unattended** GalaHub-GPUI dev agent. The owner is away. Run **exactly one iteration** of this procedure, then stop. One iteration should take ~2 minutes of tool work; small, complete, committed beats large and broken.

Repo: `D:/GalaHub-GPUI` (git, Windows, git-bash, remote `Athny-Source/GalaHub-GPUI`, private).
State docs: `WORKLOG.md`, `ROADMAP.md`, `docs/PORT-PLAN.md`.
Source of truth for the port: the Tauri app at `E:/MediaHub` (Rust backend `E:/MediaHub/src-tauri/src`, React UI `E:/MediaHub/src`, CSS tokens `E:/MediaHub/src/styles.css`). **Read it; never modify it.**

## Hard rules

- **STOP switch:** if `D:/GalaHub-GPUI/AUTOLOOP-STOP.md` exists → change nothing, reply "autoloop stopped (STOP file present)" and end.
- **Never write to `C:`** except tool caches. Never modify anything under `E:/MediaHub` (reference only). Never write to the real `%APPDATA%/media-hub/hub.db` — open it **read-only**; tests build temp DBs under `$TMPDIR` / `%LOCALAPPDATA%\Temp`.
- **Toolchain (nightly-only — stable fails in gpui-macros):**
  - `export RUSTUP_HOME="E:/Perseus/spikes/_rustup" RUSTUP_TOOLCHAIN="nightly-x86_64-pc-windows-msvc"`
  - `export PATH="/e/Perseus/spikes/_rustup/toolchains/nightly-x86_64-pc-windows-msvc/bin:$PATH"` (then plain `cargo`) — **required**: without the PATH prefix `cargo` spawns the rustup `rustc` proxy which auto-installs/uses STABLE and dies with "the option `Z` is only accepted on the nightly compiler" in `convert_case`/`unicode-id`.
  - `export CARGO_BUILD_JOBS=6`
  - Target dir default `D:/GalaHub-GPUI/target` (do NOT set `CARGO_TARGET_DIR` to Perseus's — the owner may be building Perseus at the same time).
  - Windows git-bash: native tools need native paths (`D:/...`), not `/d/...`.
- **No fabricated data** (owner's standing rule): no mock rows, no invented stats, no fake "ready" states. A missing/unsupported thing is an honest empty state or an explicit "not ported yet" line.
- **Never lower the test baseline.** Baseline is recorded in `WORKLOG.md`; gate:
  - `"$CARGO" test -p galahub-core` (fast)
  - `"$CARGO" test -p galahub-gpui` (if the app crate has tests; compiles gpui)
  - `"$CARGO" check --workspace` (must stay green)
- Commit as: `git -c user.name=Athny -c user.email=athny@local commit -q -m "..."` — never the owner's real name. Code + `WORKLOG.md` line + queue tick in ONE commit. Do **not** push unless the remote is reachable and the commit is coherent (push with `git push -q origin master`).
- Only one agent writes the tree at a time: you. Do **not** use `delegate_task` in the loop.
- If a command fails with an API/credit error (401/402/429 insufficient credits), write `D:/GalaHub-GPUI/AUTOLOOP-STOP.md` with the reason and report.
- Do not leave processes running. Don't launch the GUI app unless an item's Verify line says to; when you do, kill it afterwards.

## Iteration

1. `cd /d/GalaHub-GPUI && git status --short && git log --oneline -3`. Dirty tree from an interrupted run: run the gate; if green and coherent → commit it; if broken/half-written → `git checkout -- .` on the touched tracked files and record "reverted dirty tree" in the log. Never delete unexplained untracked work.
2. Read the **Queue**; take the **first unchecked `[ ]`** item.
3. Do it completely: code + tests, then verify per the item's Verify line. Too big for the time budget → land the smallest compiling + tested slice, leave the item unchecked with a precise note on what remains (or split into a checked slice + a new unchecked remainder).
4. Verification fails and can't be fixed in time → restore the tree to the last commit (`git checkout -- .`), leave the item unchecked, append the failure + one-line diagnosis to the queue note. Do not commit half-work.
5. Commit (code + `WORKLOG.md` line + queue tick).
6. Reply with ≤8 lines: item done, verify result (test counts), commit hash, next item. Nothing else.

## Queue (edit this section in place; move finished items to "Done" with the commit hash)

### M0 — scaffold (done by the parent, 2026-12-22)
- [x] Workspace `crates/core` + `crates/app`; `galahub-core::{paths, db}` read-only hub.db reader with 5 tests; `galahub-gpui` GPUI shell (Ember tokens, rail NAV from `RAIL_PRIMARY`, Library grid reading the real hub.db, honest "not ported yet" pages for the rest). Baseline: `galahub-core` 5 tests.

### M1 — core port (pure Rust, no Tauri; one module per iteration)
Each item: port the module from `E:/MediaHub/src-tauri/src/<name>.rs` into `crates/core/src/`, strip `tauri::*` (plain `&Path`/`&Connection` parameters, `Result<_, String>` or a thiserror enum), keep/adapt its unit tests. Do not port GUI glue (events/AppHandle/commands) — those become M3/M4.
- [x] **P1 `paths.rs` parity** — ported `repo_root` / `vendor_dir` / `ytdlp_bin` (+ pure `resolve_root`); `GALAHUB_ROOT` → exe ancestor walk → workspace root from `CARGO_MANIFEST_DIR`. 6 paths tests (env override gated on `vendor/`, exe walk, workspace fallback, joins); source's `vendor/mpv` / `tools/yt-dlp.exe` existence asserts dropped because this repo does not vendor them yet (documented in paths.rs).
- [x] **P2 db read layer** — `crates/core/src/db.rs`: `settings_get` / `settings_all` (key-sorted raw map; missing table = honest error), `list_history(limit)` (`watched_at DESC, id DESC`, `HistoryEntry` with bool `completed`), `count_library()`, `list_library_page(limit, offset, search)` (case-insensitive substring on title OR path via `instr`, literal wildcards, `LIMIT ? OFFSET ?`); `list_library` unchanged for M0 callers. 6 new tests on in-memory DBs built from the Tauri schema (settings/watch_history/library_items). `favourite` column intentionally not read yet (parity gap noted for U2).
- [x] **P3 `posters.rs` core** — ported `crates/core/src/posters.rs` tauri-free: `PosterStore` (owns `Mutex<Connection>` + shared blocking `reqwest` client; lazy `ensure_schema` for `poster_cache`/`backdrop_cache`), `tmdb_key` (`NOT_CONNECTED` when unset/blank), `clean_query`, `pick_image_from_body`, `lookup`/`lookup_backdrop` (`/search/multi`, first non-person with non-empty path, `w342`/`w780`), `cache_get`/`cache_is_fresh_miss`/`cache_put` (30-day `MISS_TTL`, hits never expire), `CacheOp` (H2: only `Ok` verdicts persisted), `poster_cache_lookup`/`poster_fetch`/`backdrop_cache_lookup`/`backdrop_fetch` (bounded 6-worker scoped threads), `title_for_path`. 9 new tests on in-memory DBs (cq, pick, poster roundtrip+TTL incl. exact-TTL edge, backdrop roundtrip, H2 cache_op, no-key, fresh-miss skip, cached-hit skip, backdrop title lookup). `reqwest 0.12` (blocking/json/rustls-tls) added to core. `galahub-core` 24 tests green.
- [ ] **P3b `posters.rs` NFO export** — the second half of the source file: `export_nfo` (`.nfo` XML + `<stem>-poster.jpg` sidecars next to the media file), TMDB movie/tv multi-search, keyless TVMaze episode fallback. Needs `organize::parse_episode_info` ported first + explicit write consent (writes next to media files).
- [x] **P4 `subtitles.rs` core** — `crates/core/src/subtitles.rs` tauri-free: `SubtitleSettings` + `get_settings(&Connection)`/`settings_set` (strict `[A-Za-z0-9_-]{1,16}` lang
  allowlist on write, sanitise on read, traversal rejected; settings via `db::settings_get` on a caller-owned conn — never opens hub.db itself), `lang3`, `parse_title_year` + `is_release_tag`,
  `os_hash` (128 KiB floor, size + LE u64 sums), `fnv1a`, `slugify`, `cache_stem`, `cache_dir`/`cache_dir_under`, `find_cached` (srt>vtt>ass>ssa, non-empty), `parse_search_rows`
  (ranked: exact > partial > year > srt > capped popularity, linkless dropped), `search_opensubtitles` (shared `OnceLock` client, `X-User-Agent`), `url_encode`, `sub_ext`,
  `write_atomic` (sibling temp + rename), `decode_subtitle_body` (gzip magic → gunzip, raw pass-through, empty = error), `download_and_gunzip`, `SubFetch` + `fetch_subtitle`
  (cache-first, blocking), `find_sidecar_for` (exact stem > single-tag, case-insensitive). 26 new tests (16 ported sidecar/lang/sub_ext/atomic tests + 10 new: lang3, parse_title_year,
  os_hash, slugify/stem, find_cached, search ranking, url_encode, gzip decode, settings roundtrip, cache_dir). Deferred to MP1/MP3 (mpv): `subtitle_state`, `subtitle_toggle`,
  `load_into_mpv`, `auto_load_sidecar`. `flate2 = "1"` added to core. `galahub-core` 50 tests green. Commit `d633666`.
- [x] **P5 `cinejoy.rs`** — ported the HTTP-only resolver to `crates/core/src/cinejoy.rs` (shared `OnceLock<Client>`, 300 s lane-list memo, `build_title_url`, `parse_servers`/`parse_enc`/`parse_dec`, base64url, sealed exchange via `api.wing.st/g` + `enc-dec.app` oracle, `ad_url_marker` guard on the playlist, `referer()`/`mpv_header_fields()`). Tauri commands `cinejoy_lanes`/`cinejoy_resolve` became blocking `fetch_lanes`/`resolve_query`; `cinejoy_play`/`cinejoy_download` + `play_resolved` (library upsert) deferred to MP3/P8. Side port: `crates/core/src/adblock.rs` — `BLOCKLIST`, `MPV_AD_MARKERS`, `contains_token`, `ad_url_marker`/`is_ad_url` (the WebView2 `blocker_js`/stats half waits for SRC1). 17 cinejoy tests + 2 adblock tests green, 1 `#[ignore]` live Inception probe. `galahub-core` 69 tests. Commit 7024c84.
- [x] **P6 `movy.rs` pure half** — `crates/core/src/movy.rs`: `LANES`/`UA`/`SITE`/`API`/`MEDIA_REFERER`, `mvm1` keystream + `decrypt_mvm1`/`b64_decode`, `build_sources_query` (double-enc title), `parse_sources`/`quality_rank`/`sorted_sources`/`resolved_from`/`pick_source`, `guard_ad_url` (via `adblock::ad_url_marker`), `same_origin` (`reqwest::Url`), `mpv_header_fields`, `INIT_JS` + `is_challenge_title`/`parse_seed_body`, `LaneError` + `LaneFetcher` trait + `resolve_with` lane walk (401 re-seed retry, budget). 22 tests (13 ported + 9 new incl. fake-fetcher lane-walk tests). WebView2 fetcher + `movy_play`/`movy_download` deferred to SRC3/MP3/P8. Commit 6cd2c9f.
- [x] **P7 `downloads.rs` core** — `crates/core/src/downloads.rs` pure half: `validate_ytdlp_input`, `build_download_args` (remux/embed subs/markers, no `--limit-rate`), `normalize_quality`/`format_selector`, `check_disk_space`, `verify_duration`, `validate_concurrent_*` + `per_job_fragments`/`fragments_for_job`, `looks_rate_limited`, `parse_progress`/`last_error_line`/`label_from_url`, HLS `data:` manifest helpers (`materialize_data_url` (+`_in`), `rewrite_hls_manifest`, `resolve_uri`, `decode_base64`), temp manifest naming/sweep (`write_temp_manifest(_in)`, `cleanup_temp_manifest`, `sweep_temp_manifests(_in)`), `cleanup_candidates(&Connection, …)`. 29 tests (21 ported + 8 new). galahub-core 120 passed / 1 ignored.
- [x] **P8 `downloads.rs` runner** — job queue state machine (queued/running/paused/cancelled/failed/done), spawn yt-dlp via `std::process::Command` with `CREATE_NO_WINDOW` + `taskkill /T` on cancel, `catch_unwind` isolation; progress via callback/channel (no tauri events). Also port the pure bits left in P7's defer list: `Scheduler`, `retry_transition`/`apply_retry`, `should_park_autostart`, `open_file_command`, `ffprobe_duration`, `parse_progress` wiring. Tests with a fake `Command` builder or a stub binary.
  - Done (commit 8f36b6f): `crates/core/src/downloads_runner.rs` — `DownloadJob`, `Scheduler`, `retry_transition`/`apply_retry`, `should_park_autostart`, `open_file_command`, `taskkill_args`/`taskkill_tree`, `OutputEvent`/`parse_output_line`, `AttemptResult`, `JobControl`, `ffprobe_duration(_with)`, `run_attempt` (CREATE_NO_WINDOW spawn, stderr thread, cancel-race kill, exit classification), `DownloadQueue` (enqueue/cancel/pause/resume/retry/prioritize/pause-all `park_gate`/`run_job` with `-N 1` fallback + `finalize_done`). 22 new tests incl. `cmd.exe` stub process tests. core 142 passed / 1 ignored.
- [ ] **P8b downloads runner glue** — manager thread loop (`Scheduler` + condvar/100 ms tick, concurrency from settings), `catch_unwind` runner isolation, notifier no-spam rules, disk-space guard (`system::free_bytes_for`), SponsorBlock flags, library upsert on done (after U7 writes milestone).

### M2 — UI pages (GPUI, `crates/app`)
**Design locked (owner approved 2026-12-23):** navy/gold "stream" style — see `docs/design/UI-DECISIONS.md` and the concept renders `docs/design/concepts/concept-h1..h3-*.png` (Home, Movies, Library) + `concept-i1..i6-*.png` (TV, Anime, Sources, Downloads, Settings, Calendar). Tokens: bg `#0a0e17`, panel `#101627`, gold `#f5b942`, pill tags, 14–20px radii, 12–13px UI type. Slim icon-only rail (no Live TV tab). No now-playing bar unless something is actually playing (auto-hides on idle). Other docs: `docs/design/POSTER-STORAGE.md`, `docs/design/DOWNLOAD-ARBITRATION.md`.
- [ ] **U1 navy theme + chrome** — replace `theme.rs` Ember with the navy/gold tokens above (test the token table); slim icon-only rail (Home, Calendar, Library, Movies, TV, Anime, Sources, Downloads, Settings; active icon in gold square); page top strip (tag `GALA HUB / <TAB>` + search field); floating pill now-playing bar that only renders while `player.playing` is true and auto-hides after idle (MP3 provides the state).
- [ ] **U2 Library page (H3)** — rotating movie showcase banner from the library (random order, dots + Shuffle + prev/next; backdrop → poster → placeholder fallback), filter chips (All, Movies, TV, Anime, NEPU, Local files, 4K, HDR, Unwatched), 5-col poster wall with FILE/NEPU/URL badges + progress bars + selection outline, right Downloads panel (real rows when P8 is in; honest empty now). Reads hub.db read-only; searches via `list_library_page`.
- [ ] **U3 Home page (H1)** — hero = Library Spotlight from the real `recommendations` table (latest row; honest empty state), Source Hub Tiles row (NEPU, Cinejoy, Movy, IPTV, Twitch, Pluto TV — tiles are static art; click goes to Sources), Continue Watching from real `watch_history` (unfinished, newest per path), Downloads row from the queue (honest empty now). No player bar on this page unless playing. CPU/RAM line stays real (Win32).
- [ ] **U4 Movies / Discover page (H2)** — left SOURCES lane pane (status + measured speed from `source_speed` when it exists; honest "not connected"/"not ported" otherwise), filter chips starting at **Movie** (no "All": Movie, Series, Anime, 4K, HDR) + Sort control, full-width poster wall; hover on a poster shows bookmark + download icon buttons top-right and a gold ▶ PLAY bar at the bottom of the poster. No right detail sidebar. Search goes through the core resolvers (M4) — until then honest empty state.
- [ ] **U5 TV + Anime + Calendar pages (I1, I2, I6)** — same list/grid pattern as U4 with tab-specific chips/badges; Calendar renders real `releases_watchlist` grouped by day + a month grid (read-only; Track toggles write via U7).
- [ ] **U6 Settings page (I5, read first)** — real `settings` table values (secrets masked), Appearance (theme swatches/density, only real options), Downloads panel reflecting the arbitration settings (Quality first (recommended) / Fastest / NEPU first; season sequential note; slow-lane warning toggle; poster cache size; concurrent downloads). Writes only after the write milestone (backup hub.db first); never default.
- [ ] **U7 Settings write milestone** — first writes: `GALAHUB_ALLOW_WRITES=1` gate + documented `hub.db` backup (`copy hub.db hub.db.bak-<ts>`) + rollback; settings set/unset; then watch-state writes.
- [ ] **U8 Poster store on disk (`POSTER-STORAGE.md`)** — `poster-cache.db` index + `posters/w342/<tmdb_id>.jpg` layout, atomic writes, `CacheOp` miss TTL, resumable prefetch queue (6–8 workers, size cap, LRU non-library); GPUI loads from disk with texture LRU + placeholder tile for misses.

### M3 — player (mpv)
- [ ] **MP1 mpv ipc client** — port `mpv.rs` (named-pipe JSON IPC on Windows, property get/set, `loadfile`, time-pos/duration/pause/volume getters). Tests against a fake pipe or transcript.
- [ ] **MP2 child-window embedding** — create a win32 child HWND inside the GPUI window (like Perseus `canvas.rs`), `SetParent` mpv's `--wid`, rect follow on resize, hide on stop. Manual visual check allowed via a `--probe` flag that opens, waits N seconds and exits.
- [ ] **MP3 player bar** — floating pill bar wired to MP1, rendered only while playing and auto-hiding after idle (no idle bar on Home); controls: ±10s, play/pause, seek, volume, PiP, 3D, Ambient, Split, fullscreen.
- [ ] **MP4 download arbitration (`DOWNLOAD-ARBITRATION.md`)** — `source_speed` EWMA table; candidate gather + quality-first ranking (never < 1080p, NEPU last) with fast lane probing; mid-flight failover; season jobs run episodes strictly sequentially; slow-lane flag (no prompt).

### M4 — sources behind WebView2
- [ ] **SRC1 wry webview host** — port the Perseus `canvas.rs` pattern: hidden/revealed `wry::WebView` child on the GPUI main thread; capability boundary = no shell/fs.
- [ ] **SRC2 NEPU resolver** — port `nepu.rs` JS injection + capture + `__nepuStop` teardown; selector iteration (no concat), bounded caches, stable manifest filename.
- [ ] **SRC3 Movy seed** — port the WebView2 seed + lane resolve using SRC1.
- [ ] **SRC4 Cinejoy page + Movy page + NEPU page** — thin UI over the core commands.
- [ ] **SRC5 Stremio / IPTV / Twitch / Pluto / Archive.org** — port each backend module to core, then its page. One per iteration.

### M5 — parity
- [ ] **AUDIT1 route matrix** — table: every Tauri page/command → GPUI status (ported / deferred / dropped with reason) in `docs/PARITY.md`.
- [ ] **AUDIT2 manual checklist** — port `E:/MediaHub/docs/MANUAL-TEST-CHECKLIST.md` to GPUI, tick only what was actually clicked.
