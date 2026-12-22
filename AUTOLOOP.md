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
- [ ] **P6 `movy.rs` pure half** — port `mvm1` decrypt, lane parsing, `guard_ad_url`, `same_origin`, `LaneError`; the WebView2 seed path waits for M4. Keep tests.
- [ ] **P7 `downloads.rs` core** — port yt-dlp arg construction (`validate_ytdlp_input`, `--` positional, `-N` fragment budget `fragments_for_job`, remux/embed flags, no `--limit-rate`), temp manifest naming/sweep, `looks_rate_limited`. Pure parts + tests first; process spawn + queue state machine in the next slice.
- [ ] **P8 `downloads.rs` runner** — job queue state machine (queued/running/paused/cancelled/failed/done), spawn yt-dlp via `std::process::Command` with `CREATE_NO_WINDOW` + `taskkill /T` on cancel, `catch_unwind` isolation; progress via callback/channel (no tauri events). Tests with a fake `Command` builder or a stub binary.

### M2 — UI pages (GPUI, `crates/app`)
- [ ] **U1 themes** — port all 10 palettes from `E:/MediaHub/src/styles.css` + the `THEMES` list in `src/theme.ts` into `theme.rs` (`Theme::from_id`, token table test proving parity with the CSS hex values). Add a Settings palette picker only when the picker is real.
- [ ] **U2 Library page** — search filter, sort (added/played/title), selection detail, poster thumbnails + hover backdrop via core `posters` (cache file read + background fetch off the UI thread). Empty/error states honest.
- [ ] **U3 Home page** — real "Recently watched" from `watch_history` + real CPU/RAM stats (win32 `GetSystemTimes`/`GlobalMemoryStatusEx`, no fake GPU/FPS). Nothing invented.
- [ ] **U4 Settings page (read first)** — render the real `settings` table values (key/value list with honest raw values); writes behind an explicit env flag `GALAHUB_ALLOW_WRITES=1` + a documented backup step (`copy hub.db hub.db.bak-<ts>`), never by default.
- [ ] **U5 Downloads page** — reads the core download queue state; add/remove jobs only when P8 is in.

### M3 — player (mpv)
- [ ] **MP1 mpv ipc client** — port `mpv.rs` (named-pipe JSON IPC on Windows, property get/set, `loadfile`, time-pos/duration/pause/volume getters). Tests against a fake pipe or transcript.
- [ ] **MP2 child-window embedding** — create a win32 child HWND inside the GPUI window (like Perseus `canvas.rs`), `SetParent` mpv's `--wid`, rect follow on resize, hide on stop. Manual visual check allowed via a `--probe` flag that opens, waits N seconds and exits.
- [ ] **MP3 player bar** — overlay controls (play/pause/seek/volume/fullscreen) wired to MP1; honest "no file playing" idle state.

### M4 — sources behind WebView2
- [ ] **SRC1 wry webview host** — port the Perseus `canvas.rs` pattern: hidden/revealed `wry::WebView` child on the GPUI main thread; capability boundary = no shell/fs.
- [ ] **SRC2 NEPU resolver** — port `nepu.rs` JS injection + capture + `__nepuStop` teardown; selector iteration (no concat), bounded caches, stable manifest filename.
- [ ] **SRC3 Movy seed** — port the WebView2 seed + lane resolve using SRC1.
- [ ] **SRC4 Cinejoy page + Movy page + NEPU page** — thin UI over the core commands.
- [ ] **SRC5 Stremio / IPTV / Twitch / Pluto / Archive.org** — port each backend module to core, then its page. One per iteration.

### M5 — parity
- [ ] **AUDIT1 route matrix** — table: every Tauri page/command → GPUI status (ported / deferred / dropped with reason) in `docs/PARITY.md`.
- [ ] **AUDIT2 manual checklist** — port `E:/MediaHub/docs/MANUAL-TEST-CHECKLIST.md` to GPUI, tick only what was actually clicked.
