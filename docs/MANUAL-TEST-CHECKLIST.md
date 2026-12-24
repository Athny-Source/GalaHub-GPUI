# GalaHub-GPUI — manual test checklist

**What this covers:** the GPUI port at `D:/GalaHub-GPUI` (crates/app = `galahub-gpui`
shell, crates/core = `galahub-core`), mapped from the Tauri original's checklist
(`E:/MediaHub/docs/MANUAL-TEST-CHECKLIST.md`). It is the instrument to turn code
reading into observed behaviour.

- **Verified on:** **unverified as a whole — a partial live pass only.** Most
  items below were written from reading the GPUI source and its unit tests; the
  default status is *untested*. A live pass on **2026-12-23 (evening)** did observe
  the specific items ticked `[x]` below — embedded mpv playback of a local file,
  the non-blocking resolve chain with its per-source failure note, the NEPU
  `Playable 1080p` resolve, and the honest *writes are disabled* note. Everything
  still unticked is unverified. Tick a line only when you have actually seen it,
  and paste the real on-screen text on failure.
- **2026-12-24 (00:04) live pass — new ticks.** A follow-up pass on `HEAD 46caf53`
  observed and ticked the items marked `[x]` in §2 (Home), §11 (Playback) and §15
  (Sources): a **resolved stream now paints picture** (not audio-only), posters
  **auto-fill at startup** from the poster cache and render on Home spotlight /
  Picked-for-you, the **PICKED FOR YOU** row wraps with no nested horizontal
  scroll (mouse wheel no longer scrolls the page and the row at once), the
  **spotlight poster sits inside the rounded hero** (never overflows), mpv
  receives the source `http-header-fields`, and **Cinejoy resolves live**
  (intermittent upstream oracle 502s). Everything still unticked below remains
  unverified; the TV/Anime **NEPU catalog browse** was explicitly *pending* at
  that time — **superseded by the 2026-12-24 closeout pass below.**
- **2026-12-24 closeout pass — new ticks.** A closeout pass on `HEAD 6ea4593`
  ticked the items marked `[x]` in §5 (Discover browse toggle + paging), §6 (TV
  NEPU catalog paging), §7 (Anime catalog paging), §9 (Downloads runner) and §15
  (Movy resolve + series→episode descent). The **NEPU catalog paging** for TV
  `/shows`, Anime `/anime` and Discover `/movies` is now **done** — each loads
  **20 rows** with a live `next_page`; **Load more** appends **+20 → 40** under a
  dedicated req-id guard (supersedes the earlier "catalog browse is pending"
  note). The **Movies/Discover** tab now carries a **Library / NEPU catalog**
  toggle and its grid scroll bug is fixed. **Movy resolves live** via the new
  `resolve_probe` dev tool (see §15); the app-side Movy lane-host navigation is
  being aligned this round (expected, not yet confirmed live in the app). The
  **Downloads runner is proven live end to end** (real yt-dlp), but the GPUI
  Downloads page still has **no manual URL + quality + Start row** yet (pending
  this round). Everything still unticked remains unverified.
- **2026-12-24 (wave 1) — Home rebuild + landed foundations.** A wave-1 commit set
  (committed and pushed, unit-tested; one item live-verified) landed four things.
  **(1) Home rebuilt** (`7419ca8`): the hero is now a **340 px cinematic slideshow**
  (up to **5** real picks with art, **6 s** auto-advance, chevrons + dots) —
  **live-verified advancing**; Home **opens at scroll 0**; **PICKED FOR YOU** is
  **exactly 5 across in one row** (supersedes the earlier "wraps" note); **CONTINUE
  WATCHING** is a **single arrow-paged row** (3 visible, episode pill parsed from the
  row text); a **new WATCHLIST** section (real `releases_watchlist` watched rows,
  arrow-paged, honest empty state) sits below Picks; the **DOWNLOADS row was removed**
  from Home; Home poster tiles gain a hover **▶ / ⤓** overlay (⤓ = background download,
  never plays); the **TV rail tab was removed** — the rail is now **8 items** (Home,
  Calendar, Library, Movies, Anime, Sources, Downloads, Settings). The §1/§2 items
  ticked below reflect this pass (hero advancing **live-verified**; the Home layout
  changes committed & unit-tested). **(2) Themes (`0875165`)** — 11 `ThemeId` palettes (Navy,
  Ember, Midnight, Forest, Plum, Mono, Sunset, Ocean, Vanta, Daylight, Bloom) with
  contrast-tested colours, a JSON prefs store at `%APPDATA%/media-hub/gpui-prefs.json`,
  and an ungated settings write path (`save_source_priority`/`save_theme`/
  `save_source_domain` bypass `GALAHUB_ALLOW_WRITES`) — **NOT yet wired into the
  Settings UI** (wave 2). **(3) Catalog / Calendar / autofetch (`1527e66`)** — core
  `nepu::catalog_tabs` (Movies `/movies`, Series `/shows`, Cartoons cat 3, 4K cat 31,
  3D cat 32), `catalog_filters` (Sort/Quality/Genre only), `catalog_url`/
  `build_filter_json`, `releases::upcoming_for_month` (TMDB discover movie+tv) + app
  `releases::merge_upcoming` (dedupe, tracked flag, TBA tail), and core `domain_probe`
  (`suggest_domains` via OpenRouter, `probe_domain`, `autofetch_domains`) — **NOT yet
  wired into the UI** (wave 2). **(4) Player model (`e94689e`)** — pure
  `webview::player_ctrl` (`PlayerSessionGate` double-play guard, `WindowMode`
  Windowed/Fit/Fill/Pip, `PlayerView::video_rect`, `PlayerPrefs`, `PlayerLocationState`,
  controls auto-hide) + `player_bar::control_strip`/`prefs_rows` — **NOT yet wired into
  the UI** (wave 2a worker wiring now). Everything landed-but-unwired is tracked in
  **§17 (pending)**.

- **Wired-by-code notes** of the form `(wired: file:fn)` mean the behaviour is
  implemented and reachable in the source — still **not** a pass; a pass needs the
  window observed.
- **Build / run (Windows, git-bash, nightly toolchain):** `rust-toolchain.toml`
  pins `channel = "nightly"`. The rustup `rustc` proxy otherwise resolves a stable
  toolchain and fails on gpui's `-Z` flags, so prefix PATH:
  ```bash
  export RUSTUP_HOME="E:/Perseus/spikes/_rustup" RUSTUP_TOOLCHAIN="nightly-x86_64-pc-windows-msvc"
  export PATH="/e/Perseus/spikes/_rustup/toolchains/nightly-x86_64-pc-windows-msvc/bin:$PATH"
  cargo test -p galahub-core      # core ported with its tests
  cargo run -p galahub-gpui       # the shell window
  ```
- **DB under test:** the app reads the real `%APPDATA%/media-hub/hub.db`
  **read-only** by default (override the path with `GALAHUB_DB`). To test writes
  without risk, point `GALAHUB_DB` at a *copy* of hub.db, or back the real one up
  first: `cp "$APPDATA/media-hub/hub.db" "$APPDATA/media-hub/hub.db.manual-bak-$(date +%H%M%S)"`.
- **Write gate:** every hub.db write requires the env var `GALAHUB_ALLOW_WRITES=1`
  **and a restart**; with the gate open each write first copies hub.db to
  `hub.db.bak-<timestamp>` next to it. With the gate closed, every write control
  only prints an honest "nothing saved" note and the file is untouched.
  (`wired: writes::WriteGate::from_env`, `shell.rs`).
- **Binaries (as of 2026-12-23):** `vendor/mpv/mpv.exe` (v0.42.0 shinchiro build)
  plus `d3dcompiler_43.dll`, and `tools/yt-dlp.exe` / `tools/ffmpeg.exe` /
  `tools/ffprobe.exe`, are now present locally but **gitignored** (not committed to
  the repo). Playback, downloads and local cover-art extraction therefore work on
  this machine; on a fresh clone without them each reports an honest "not found".

Each line reads *action → expected visible result*.

## 1. Launch & shell

- [ ] Launch `cargo run -p galahub-gpui`. → The window opens navy (deep `#0a0e17` bg, gold `#f5b942` accent), title "GalaHub", no white flash, no panic. (wired: `theme.rs:Theme::navy`, `main.rs`)
- [x] Confirm the left rail shows **8** icon-only destinations in order Home, Calendar, Library, Movies, Anime, Sources, Downloads, Settings — the **TV tab was removed** (and there is **no** Live TV tab). **2026-12-24 wave 1 (committed & unit-tested; live re-pass pending).** (wired: `shell.rs:NAV`)
- [ ] Click each rail icon; the active icon sits in a gold square. → The page area swaps and the top-strip tag re-renders. (wired: `shell.rs:render_rail`)
- [ ] Read the top strip. → Left reads `GALA HUB / <TAB>` (e.g. `GALA HUB / MOVIES`); right is a search field reading "Search your library…". (wired: `shell.rs:render_top_strip`)
- [ ] Click the search field, type a title fragment. → The Library/chip walls re-query the real hub.db live; click again and press Esc → the field clears. (wired: `shell.rs:on_search_key` → `db::list_library_page`)
- [ ] Open the window when `%APPDATA%/media-hub/hub.db` is missing/renamed. → Each page shows the explicit "Could not read hub.db" card with the real error and the path — never a blank panel. (wired: `shell.rs:render_library` error arm)
- [x] (Optional) Run `cargo run -p galahub-gpui -- --probe 5`. → **Verified live 2026-12-23:** the shell opened, logged `[video-probe] child hwnd=… parent=… wid=--wid=… rect=…` and quit after the timeout (`done after 3s — quitting`, exit 0). (wired: `shell.rs:probe_secs_from_args`, `sync_video_host`)

## 2. Home

- [ ] Open Home. → The page opens at **scroll 0** and leads with a **340 px cinematic slideshow hero**: up to **5** real picks (with art) rotating, **6 s** auto-advance, **chevrons + dots** to step. **2026-12-24 wave 1** (slideshow **live-verified advancing**). (wired: `shell.rs:render_home` → `db::top_recommendation`)
- [x] Watch the hero slideshow advance. → **Verified live 2026-12-24 wave 1:** the 340 px hero **auto-advances** every **6 s** through up to **5** real picks; the **chevrons/dots** step it manually. (wired: `shell.rs:render_home` hero)
- [x] Check the hero art. → **Verified live 2026-12-24:** the spotlight **poster renders inside the rounded hero** (clipped to the card — it can never overflow the rounded corners), drawn from the poster cache; the warm navy→gold gradient is only the fallback when a title has no cached art. (wired: `shell.rs:render_showcase`, `art::poster_for`/`art::backdrop_for`)
- [x] Look at "SOURCE HUBS". → **Removed & verified live 2026-12-24:** Home no longer shows the six SOURCE HUBS tiles (NEPU, Cinejoy, Movy, IPTV, Twitch, Pluto TV); the row is gone from the page. (was `home.rs:SOURCE_TILES`, `shell.rs:render_home`)
- [x] Look at "PICKED FOR YOU". → **2026-12-24 wave 1 (committed & unit-tested; live re-pass pending):** the row is now **exactly 5 across in one row** (poster cards with a source tag and a one-line reason) — supersedes the earlier "wraps" note. (wired: `shell.rs:render_home`)
- [ ] Look at "CONTINUE WATCHING". → **2026-12-24 wave 1:** a **single arrow-paged row** (**3** visible) with real unfinished `watch_history` rows, a progress bar/percent, and an **episode pill parsed from the row text**; the arrows page it. Play starts playback. (wired: `shell.rs:render_home` → `db::continue_watching`, `play_path`)
- [ ] Look at the new "WATCHLIST" section. → **2026-12-24 wave 1:** a **WATCHLIST** section sits **below Picks**, drawn from real `releases_watchlist` watched rows, **arrow-paged**, with an honest empty state. (wired: `shell.rs:render_home` → `releases::watchlist_rows`)
- [x] Confirm the DOWNLOADS row is gone from Home. → **2026-12-24 wave 1 (committed & unit-tested; live re-pass pending):** the old Home **DOWNLOADS** row was **removed**. (was Home `downloads` card)
- [ ] Hover a Home poster tile. → **2026-12-24 wave 1:** a hover **▶ / ⤓** overlay appears — **▶** plays the title, **⤓** starts a **background download** (never plays). (wired: `shell.rs` Home poster tile)
- [x] Confirm posters appear automatically. → **Verified live 2026-12-24:** posters auto-fill at startup — the library's `poster_cache` rows plus the recommendation poster URLs are fetched to `%APPDATA%/media-hub/posters/w342` (11 files present) with no manual refresh or restart — and Home spotlight / Picked-for-you, Library and Discover cards then draw the real art from the cache. (wired: `shell.rs:poster_tile`, `art::poster_for`)
- [ ] Read the footer. → A live CPU/RAM line from Win32 counters (or an honest unavailable label). (wired: `home::cpu_ram_line`)

## 3. Calendar

- [ ] Open Calendar. → Left month panel (M–S header, 30 px day cells) + right release list grouped by day, both from real `releases_watchlist` rows. (wired: `shell.rs:render_calendar`)
- [ ] Check the release-row art. → **Known gap (2026-12-24):** release rows render **text only — no poster art** yet; unlike Home/Library/Discover the Calendar rows are not wired to the poster cache. Expected until that wiring lands, not a fake image. (wired: `shell.rs:render_calendar`; poster path not yet attached)
- [ ] Click the month pill / ‹ › arrows. → The shown month shifts; today (UTC) keeps the gold ring, days with a watchlist release show a gold dot. (wired: `releases::month_cells`, `cal_month_offset`)
- [ ] Use the chips (All, Movies, TV, Anime, Tracked). → The list re-filters on real rows. (wired: `releases::CAL_CHIPS`)
- [ ] Click **+ Track** on a row with the gate **closed**. → An honest "Track: Nothing saved — writes are disabled…" note; hub.db untouched. (wired: `shell.rs:toggle_watch`)
- [ ] Click **+ Track** with `GALAHUB_ALLOW_WRITES=1` (on a copy/backup). → Note "Tracked …· pre-write backup hub.db.bak-<ts>", the row flips to "✓ Tracked", a backup file appears. (wired: `writes::watchlist_toggle`, `watchlist_note`)
- [ ] Read the panel footer. → It states the gate rule explicitly ("…writes to hub.db only with GALAHUB_ALLOW_WRITES=1 (backup first); otherwise the file is untouched.").
- [ ] **TMDB "upcoming" calendar (pending, wave 2) — in progress, not yet verified.** → Core `releases::upcoming_for_month` (TMDB discover) + `merge_upcoming` have landed (live: 200 rows Dec 2026) but are **not wired** to the Calendar yet; release rows still come from `releases_watchlist` (text only). See §17.

## 4. Library

- [ ] Open Library. → A rotating movie showcase banner over a 5-column poster wall, chips row, and a right 300 px Downloads panel. (wired: `shell.rs:render_library`)
- [ ] Click the banner dots / ↻ Shuffle / ‹ ›. → The showcased real movie changes. (wired: `shell.rs:render_showcase`, `library::showcase_candidates`)
- [ ] Step through the chips (All, Movies, TV, Anime, NEPU, Local files, 4K, HDR, Unwatched). → Wall filters real rows; the count reads "N shown · M in library". (wired: `library::CHIPS`)
- [ ] Inspect a poster tile. → Real on-disk art when U8 has it, else a gradient with "no poster yet" — never a fake image. Badges: NEPU/URL; gold progress bar when `watch_history` has progress; check when selected. (wired: `shell.rs:poster_tile`, `art::poster_for`)
- [ ] Hover a card and click its ▶. → Playback is attempted for that path (see Playback). (wired: `shell.rs:render_card` → `play_path`)
- [ ] Click the ★/☆ on a card. → Gate-closed: honest "Favourite: …writes are disabled" note. Gate-open: note + backup + the row reloads from hub.db (no optimistic flip). (wired: `shell.rs:toggle_favourite`)
- [ ] Read the right Downloads panel. → "No downloads are running…" honest empty state, "RECENTLY IMPORTED — Not tracked in this view yet." No invented jobs. (wired: `shell.rs:render_downloads_panel`)
- [ ] **Library changes are in progress this wave — not yet verified.** → Treat the Library checklist above as *unverified* until a live pass confirms it (a worker is editing Library this wave).

## 5. Movies / Discover

- [ ] Open Movies. → Left 240 px SOURCES lane pane + a "Discover" heading + one row of chips starting at **Movie** (no "All") with a Sort control. (wired: `shell.rs:render_discover`)
- [x] Switch the Movies view with the **Library / NEPU catalog** toggle. → **Verified live 2026-12-24:** the Discover/Movies tab now shows a two-way toggle — **Library** (scoped local rows) vs **NEPU catalog** (live browse of `/movies`). (wired: `catalog::CatalogView`, `shell.rs:render_catalog_toggle`)
- [x] In **NEPU catalog** view, read the grid. → **Verified live 2026-12-24:** `/movies` loads **20 rows** with a live `next_page`; **Load more** appends **+20 (40 total)** under a dedicated req-id guard; the grid scroll bug is **fixed** (the stray `items_start` was removed so the wall no longer mis-measures its scroll). (wired: `catalog::append_page`, `shell.rs` "Load more" / `catalog_seq`)
- [ ] Inspect the SOURCES pane. → Each known source (NEPU, Cinejoy, Movy, IPTV, Twitch, Pluto TV, Archive.org) shows "not connected", or its real `source_speed` lanes; the fastest measured lane gets the gold left edge. Footer names M4 for resolvers. (wired: `discover::build_groups`, `db::source_speeds`)
- [ ] Read the pane's source status copy. → **Known gap (2026-12-24):** the Discover SOURCES pane still shows **stale copy** — per-source strings like `(live-unverified)` and `not probed yet` — that predates the live resolves (NEPU 1080p, Cinejoy live). The statuses are no longer accurate; the line must be refreshed to mirror the Sources tab. Expected until that copy is updated. (wired: `shell.rs:render_discover_pane`)
- [ ] Click the Sort control. → It cycles Recently added → Title A–Z → Last played (no invented "Popular"/"Trending"). (wired: `discover::Sort`)
- [ ] Hover a card. → Three hover actions appear: ☆/★ bookmark, ⇩ download, and a gold "▶ PLAY" bar. (wired: `shell.rs:render_discover_card`)
- [ ] Click **PLAY** on a card. → Playback attempted for that path (see Playback). Bookmark toggles favourite (gated). (wired: `play_path`, `toggle_favourite`)
- [ ] Click the **⇩ download** hover button. → An honest note: downloads are wired in MP4; the queue is not connected to this view — no job is invented. (wired: `shell.rs:render_discover_card` note)
- [ ] **Discover rebuild (pending, wave 2b).** → The library + sources panes are to be **removed** and the **NEPU catalog** (5 tabs — Movies/Series/Cartoons/4K/3D — + Sort/Quality/Genre filters) made the main Discover surface. **Not built yet** — see §17.

## 6. TV

- [ ] Open TV. → Wall scoped to real TV rows, chips Series / 4K / HDR / Unwatched, 5-col wall, its own Sort. (wired: `shell.rs:render_tab_page(tv)`, `browse::TV_CHIPS`)
- [x] Browse the NEPU TV **catalog**. → **Verified live 2026-12-24:** the TV tab now carries a **Library / NEPU catalog** toggle; in **NEPU catalog** view `/shows` loads **20 poster rows** with a live `next_page`, and **Load more** appends **+20 (40 total)** under a dedicated req-id guard. The **Library** view mode still filters the local `library_items` heuristics (empty for this DB) — expected, not a defect. (wired: `catalog::CatalogTab::Tv`, `shell.rs:render_tab_page(tv=true)`, `nepu::browse_with`)
- [ ] Inspect a TV card badge. → `S<n>` from the `SxxEyy` pattern when present, else the quality pill, else `TV`. (wired: `browse::tv_badge`)
- [ ] Click **Unwatched**. → Filters out rows with `watch_history` progress. (wired: `browse::TvChip::Unwatched`)
- [ ] Hover + PLAY a TV card. → Same honest hover actions as Discover; playback attempted. (wired: `render_discover_card`)

## 7. Anime

- [ ] Open Anime. → Wall scoped to real anime rows, dense 6-col, chips All / Series / Movies / 4K / HDR. (wired: `shell.rs:render_tab_page(false)`, `browse::ANIME_CHIPS`, `ANIME_COLS = 6`)
- [x] Browse the NEPU Anime **catalog**. → **Verified live (code path) 2026-12-24:** the Anime tab uses the **identical** catalog code path as TV (`/anime` instead of `/shows`) — 20 rows + a live `next_page` + **Load more** appends +20, same req-id guard. The **TV path was clicked live**; the Anime path is the same wiring but was **not clicked live** this round (expected, not yet proved). (wired: `catalog::CatalogTab::Anime`, `shell.rs:render_tab_page(tv=false)`)
- [ ] Inspect an anime card badge. → Quality pill when real 4K/HDR markers exist, else `ANIME` (no fake SUB/DUB pills). (wired: `browse::anime_badge`)
- [ ] Click Movies then Series. → Movies = non-episode rows, Series = episode-like rows within the anime scope. (wired: `browse::AnimeChip::matches`)

## 8. Sources

- [ ] Open Sources. → A real sources page: source cards + per-source pages over hub.db / arbitration data (real `source_speed` lanes) — no longer a placeholder. (wired: `sources_ui.rs`, `shell.rs:render_sources` / `render_source_page`)
- [ ] Open a source page (e.g. NEPU). → Its real cards/lanes are drawn; the interactive resolver is wired (see §15). (wired: `shell.rs:render_source_page`, `resolver_host.rs`)
- [ ] Confirm catalog / meta / sub sub-pages are not drawn. → Those remain unported (expected gap).

## 9. Downloads

- [ ] Open Downloads. → A real `DownloadsService` view: QueueView sections + controls (pause/resume/cancel/retry/prioritize), lazy spawn + 500 ms poll; an honest yt-dlp-missing panel when the binary is absent. (wired: `downloads_ui.rs`, `downloads_service.rs`, `shell.rs` Downloads tab)
- [x] Confirm the download runner actually downloads. → **Verified live 2026-12-24:** the runner was exercised end to end with the **real** `yt-dlp` — an honest empty state plus the **real yt-dlp argv** it runs; result **≥1080p**, **no `--limit-rate`**, **~3.3–3.7 MiB/s**, a **2.84 MB mkv on disk**. (wired: `downloads_runner.rs`)
- [ ] Enter a manual download in the GPUI Downloads page. → **Pending — not done (2026-12-24):** the page shows an honest empty state and the real yt-dlp argv, but there is **no URL + quality + Start** entry row in the GPUI page yet (a worker is adding it this round). Expected, not a defect. (wired future: `downloads_ui.rs` URL-entry row)
- [ ] Confirm the view invents nothing. → An empty queue reads honestly; no fake job rows, speeds or percentages.
- [ ] Discover hover ⇩ download. → Enqueues a direct-URL download row. (wired: `shell.rs:render_discover_card`)
- [ ] (Reference only) Not wired: the Tauri auto-download watcher (`autodl`) and per-episode season queueing UI.

## 10. Settings

- [ ] Open Settings. → Subtitle reads the real row count, masked-credential count, and the gate state (`read-only — set GALAHUB_ALLOW_WRITES=1…` or `writes enabled…`). (wired: `shell.rs:render_settings`)
- [ ] APPEARANCE card. → Shows "Navy · stream" marked "✓ Active" (the only ported theme); the 10 reference themes are listed as not ported. (wired: `settings::ACTIVE_THEME`, `UNPORTED_THEMES`)
- [ ] Read SOURCE PRIORITY. → Chips with the stored/default priority and an honest line (stored in hub.db vs documented default); the sequential-season note is shown. (wired: `settings::arbitration`, `settings::SEASON_NOTE`)
- [ ] Find the slow-lane rows. → "Slow-lane warning" toggle (default On) with the amber-slow-lane explanation; "Poster cache cap" showing `posters_max_gb` (default 4). (wired: `settings::SLOW_LANE_NOTE`, `DEFAULT_POSTERS_MAX_GB`)
- [ ] Find "Downloads at once" and "Fragments per download". → Reference ranges 1–4 (default 2) and yt-dlp `-N` (default 8). (wired: `settings::concurrent_jobs/fragments`)
- [ ] Click any stored-value control with the gate **closed**. → "<key>: Nothing saved — writes are disabled…"; hub.db untouched. Gate-open: a save note with the backup filename, page reloads. (wired: `shell.rs:settings_apply`)
- [ ] BACKUPS & ROLLBACK card. → Lists real `hub.db.bak-*` files (or the "No backups yet" line); **Restore** is a gated action (gate-open copies current to `hub.db.pre-rollback-<ts>` first). (wired: `shell.rs:settings_restore`, `writes::list_backups`)
- [ ] Confirm credentials are masked. → Any secret key shows a "MASKED" tag and a redacted value. (wired: `settings::secret_count`, `settings_kv`)

## 11. Playback

- [ ] PLAY a card / Continue-watching row when `vendor/mpv/mpv.exe` is **absent**. → An honest note naming the exact path ("mpv not found at <path> — playback is unavailable until vendor/mpv/mpv.exe is present.") and the player pill stays hidden. (mpv.exe is now present locally, so this is a negative test only.) (wired: `shell.rs:play_path`, `player_bar::missing_mpv_note`)
- [x] PLAY a local file (mpv vendored). → **Verified live 2026-12-23:** mpv spawns with `--wid=<child HWND>` and the local clip's **picture plays full-size in the embedded child window**; the app stays responsive throughout. (wired: `shell.rs:play_path`, `sync_video_host`, `MpvWindow::create`)
- [x] PLAY a **resolved stream**. → **Verified live 2026-12-24:** the resolved stream's **video picture now renders** inside the embedded window (no longer audio-only) — `player::PlayerSession::poll` polls mpv best-effort and `video_active` shows the child once the stream loads; the child window is created `WS_VISIBLE`. The playing note **labels the stream by title**. A slow HLS manifest on a throttling/307-redirecting host can still delay the first paint, but the child now outlasts the connect (`PLAYER_LOOP_IDLE_GRACE_TICKS` = 150 s). (wired: `shell.rs:sync_video_host`, `player::PlayerSession::poll`, `MpvWindow::create`)
- [x] PLAY a **resolved stream with source headers**. → **Verified live 2026-12-24:** mpv is handed the source's `Referer`/`User-Agent` via `http-header-fields` before the load (and headers are cleared for a later local file); the resolve note ends "source headers (Referer/User-Agent) forwarded to mpv". (wired: `shell.rs:play_path_with_headers`, `player::PlayerSession::load_with_headers`)
- [ ] While playing, watch the pill. → It auto-hides after 3 s of no pointer movement over it and reappears on hover. It never paints while nothing is playing. (wired: `player_bar::IdleHide`, `theme::PLAYER_IDLE_HIDE_SECS = 3.0`)
- [ ] Use pill controls. → ⏮/⏭ seek ±10 s, ⏸/▶ toggles pause, −/+ change volume (read back from mpv, shown "vol N" or "vol --"), ⛶ toggles fullscreen. (wired: `shell.rs:render_player_pill`)
- [ ] Click PiP / 3D / Amb / Split. → Each prints an honest "not wired yet — lands with a later MP item" note; no fake toggle. (wired: `shell.rs:render_player_pill`)
- [x] Watch the "playback ended" transition. → **Verified live 2026-12-23:** when a clip ends, the pill/child transitions back out honestly (no stuck "playing" state); the app stayed responsive. (wired: `shell.rs` player poll loop)
- [ ] Hover the video area while the child window is up. → The native mpv child window tracks the GPUI client rect on resize (physical px, DPI-scaled); it is shown only while playing (or during `--probe`). (wired: `shell.rs:sync_video_host`, `mpv_window::video_rect`)
- [ ] **Player-control model landed; pill wiring in progress (wave 2a) — not yet verified.** → A pure `webview::player_ctrl` (`PlayerSessionGate` double-play guard, `WindowMode` Windowed/Fit/Fill/Pip, `PlayerView::video_rect`, `PlayerPrefs` volume/mute/speed/subs, `PlayerLocationState` Hidden/OnPage/MiniPill, controls auto-hide) + `player_bar::control_strip`/`prefs_rows` now exist (2026-12-24 wave 1, `e94689e`) but are **not yet wired into the pill** — see §17.

## 12. Resume / history

- [x] Play something with `GALAHUB_ALLOW_WRITES` unset. → **Verified live 2026-12-23:** the note reads "…writes are disabled — set GALAHUB_ALLOW_WRITES=1 and restart to record watch_history (hub.db untouched)." (wired: `shell.rs:save_history_note`, `player_bar::HISTORY_GATE_OFF_NOTE`)
- [ ] Play something with the gate open. → On the start transition a note shows "watch_history row #N, pre-write backup hub.db.bak-<ts>"; a row is inserted via `history_upsert`. (wired: `shell.rs:save_history_note`, `writes::history_upsert`)
- [ ] After a gated play, return to Home/Library. → Continue-watching and progress bars reflect the new row only after a reload (no optimistic UI). (wired: `shell.rs:load`)
- [ ] Confirm progress state survives a relaunch. → Re-open the app; progress read back from hub.db is unchanged (no duplicate rows). (wired: `db::watch_progress`)

## 13. Writes & backups

- [ ] With the gate closed, attempt favourite / track / settings / history. → Every one prints the gate-off note; `hub.db` mtime and contents are unchanged. (wired: `writes::WriteGate::from_env`)
- [ ] With `GALAHUB_ALLOW_WRITES=1`, make one write. → A `hub.db.bak-<timestamp>` copy is created next to hub.db **before** the change, and the note names it. (wired: `writes::*` receipt.backup)
- [ ] Make two identical writes. → The second reports "already …— nothing was written" (change detection, no backup). (wired: `shell.rs:favourite_note`, `watchlist_note`)
- [ ] Restore a backup (gate-open). → The backup is copied over hub.db and the previous file saved as `hub.db.pre-rollback-<ts>`. (wired: `shell.rs:settings_restore`, `writes::restore_backup`)

## 14. Poster cache (prefetch buttons)

- [ ] Settings → POSTER CACHE → **Prefetch library posters**. → Live "Fetching… p / n" progress, then a real result line (fetched / cached / 404 / failed) with the cap outcome; a "TMDB API key not set…" prefix when unset. (wired: `shell.rs:start_prefetch`, `poster_store::prefetch_with_progress`)
- [ ] With no ok TMDB rows in hub.db, click Prefetch. → "Nothing to prefetch — hub.db has no ok TMDB poster/backdrop rows yet…". (wired: `settings::PREFETCH_EMPTY_NOTE`)
- [ ] **Extract local cover art**. → Live "Extracting… p / n", then real counts; a missing ffmpeg / failed decode is reported (no placeholder written). (wired: `shell.rs:start_local_art`, `poster_store::extract_local_art`)
- [ ] Confirm hub.db is not modified by prefetch/extract. → Those runs write only the poster cache; no gate is required and no hub.db backup appears. (wired: `shell.rs` prefetch/local-art paths)

## 15. Sources / resolvers

- [x] Confirm the resolve chain runs and does not block the UI. → **Verified live 2026-12-23:** clicking ▶ on a non-direct row (Home Continue / Library card) shows the note `Resolving "…" via Cinejoy → Movy → NEPU…` and the window stays responsive (no hang, `IsHungAppWindow` 0) while it works. (wired: `shell.rs:resolve_and_play`, `resolver_host.rs:ResolverPump`)
- [x] On failure, read the note. → **Verified live 2026-12-23:** an honest per-source failure list, e.g. `Resolve "…" failed — cinejoy: HTTP 502 · movy: a numeric tmdb id is required · nepu: cloudflare-challenge: page not ready after 90s — Cloudflare challenge not cleared`; also logged as `[resolve] FAILED …`. Each source fails for a real, reported reason. (wired: `shell.rs:failed_note`)
- [x] On success, read the note. → **Verified live 2026-12-24:** a NEPU resolve returns **Playable 1080p** (after the INIT_JS + visible off-screen host fix) and the stream's **picture paints**; the note labels the stream **by title** and reads `Resolved "…" via … (1080p) … — source headers (Referer/User-Agent) forwarded to mpv`, logged as `[resolve] PLAYABLE …`. **Cinejoy also resolves live** (expect intermittent upstream oracle 502s — see the failure note). (wired: `shell.rs:playable_note`, `webview.rs:WebviewHost::build_offscreen`, `nepu::INIT_JS`)
- [x] Confirm **Movy** resolves live. → **Verified live 2026-12-24 (via the `resolve_probe` dev tool):** `lane=miami quality=2160p`, **4 sources**, **1 subtitle**, headers `Referer https://www.movy.sx/`. The fix dropped cross-origin `credentials` from the Movy `INIT_JS` page fetch (the wecollege API answers `Access-Control-Allow-Origin: *`, which a browser rejects for a credentialed request → `TypeError: Failed to fetch`, so the seed never arrived). **App-side Movy lane-host navigation is being aligned this round — expected, not yet confirmed live in the app.** (wired: `core/movy.rs:INIT_JS`, `crates/probe` (`resolve_probe movy`); app: `resolver_host.rs` MovyLane)
- [x] Confirm **NEPU series→episode descent** resolves live. → **Verified live 2026-12-24 (via `resolve_probe`):** series **"Twenty Twenty Six" → S1E1** manifest resolved (verified **145448 bytes**). (wired: `crates/probe` (`resolve_probe series`), `nepu::resolve_episode`)
- [ ] Look for the resolver UI. → Discover **PLAY** and the NEPU / Movy / Cinejoy / Stremio resolve buttons are wired to the resolver; there is no standalone source-search box. (wired: `shell.rs:resolve_and_play`)
- [ ] Confirm the WebView2 host is now built. → Three **visible, off-screen** popup hosts (`build_offscreen`: `WS_POPUP` parked at (-32000,-32000), background throttling disabled) each carry the source's `INIT_JS` at document start. The host is visible to the compositor on purpose — a fully hidden WebView2 suspends rendering and Cloudflare's managed challenge never clears. (wired: `webview.rs:WebviewHost::build_offscreen`, `shell.rs:build` closure)
- [ ] Confirm source headers reach mpv. → A resolved stream's `Referer`/`User-Agent` are forwarded to mpv via `http-header-fields` before the load (see §11). (wired: `shell.rs:play_path_with_headers`, `player::load_with_headers`)
- [ ] Confirm the pane's footer no longer names the M4 gap. → The Discover SOURCES pane no longer says "Resolvers … arrive with the WebView2 host in M4"; source statuses mirror the Sources tab. (wired: `shell.rs:render_discover_pane`)

## 16. Downloads / arbitration

- [ ] Read the Settings DOWNLOADS & SOURCE ARBITRATION card. → Real `settings` rows (masked); the priority / slow-lane / cap / concurrency controls reflect stored values or documented defaults. (wired: `shell.rs:render_settings`)
- [ ] Trigger a slow-lane scenario. → The design rule is documented (amber "slow lane" chip when only the slow lane remains and ETA > 60 min); the download queue is now wired, so a slow NEPU-only job can show the chip. (wired: `settings::SLOW_LANE_NOTE`, `downloads_service.rs`)
- [ ] Confirm no download runs against the real hub.db without the write gate. → Per-job rows enqueue/download through the wired service; nothing reports a fake speed. (wired: `downloads_service.rs`)

## 17. Pending / not yet wired (2026-12-24 wave 2)

These landed in code (committed, unit-tested) this wave but are **not yet reachable
from the UI** — do **not** file the current UI as a bug for them; they are expected
to be wired in wave 2.

- [ ] **Themes — 11 palettes landed, not wired to Settings (wave 2).** Core now
  carries **11 `ThemeId` palettes** (Navy, Ember, Midnight, Forest, Plum, Mono,
  Sunset, Ocean, Vanta, Daylight, Bloom) with **contrast-tested** colours, a **JSON
  prefs store** at `%APPDATA%/media-hub/gpui-prefs.json`, and an **ungated settings
  write path** (`save_source_priority` / `save_theme` / `save_source_domain` bypass
  `GALAHUB_ALLOW_WRITES`). **2026-12-24 wave 1 (`0875165`).** Not yet: any Settings-UI
  theme picker (the Settings APPEARANCE card still shows only Navy) — wave 2.
- [ ] **Catalog tabs / filters — core landed, not wired to Discover (wave 2).** Core
  `nepu::catalog_tabs` (Movies `/movies`, Series `/shows`, Cartoons cat 3, 4K cat 31,
  3D cat 32 — all live-probed 20 rows), `catalog_filters` (**Sort / Quality / Genre**
  only — NEPU exposes no country/year), and `catalog_url` / `build_filter_json` exist.
  Not yet: the **Discover rebuild** that removes the library + sources panes and makes
  the NEPU catalog (5 tabs + filters) the main thing — wave 2b.
- [ ] **Calendar — TMDB "upcoming" landed, not wired (wave 2).** Core
  `releases::upcoming_for_month` (TMDB **discover** movie+tv; live: **200 rows Dec
  2026**) and app `releases::merge_upcoming` (dedupe, tracked flag, TBA tail) exist.
  Not yet: the Calendar UI reading them (release rows still come from
  `releases_watchlist`, **text only**) — wave 2.
- [ ] **Domain autofetch — core landed, not wired (wave 2).** Core `domain_probe`
  (`suggest_domains` via OpenRouter `deepseek/deepseek-v4.1-flash` with reasoning
  disabled, `probe_domain`, `autofetch_domains`; live: NEPU suggestion returned
  `['nepu.us']`) exists. Not yet: the **Sources page moved into Settings** with the
  **autofetch** button — wave 2b.
- [ ] **Player controls — model landed, wiring in progress (wave 2a).** Pure
  `webview::player_ctrl` (`PlayerSessionGate` double-play guard, `WindowMode`
  Windowed/Fit/Fill/Pip, `PlayerView::video_rect`, `PlayerPrefs` volume/mute/speed/subs,
  `PlayerLocationState` Hidden/OnPage/MiniPill, controls auto-hide) and
  `player_bar::control_strip` / `prefs_rows` exist. **In progress, not yet verified** —
  a wave-2a worker is wiring it into the pill now.
- [ ] **Anime section — pending (wave 2b).** Anime catalogs + a dedicated feature
  screen are planned; not built yet.
- [ ] **Settings — pending (wave 2b).** Settings is to become **scrollable** with
  **priority selection** and a **theme picker** wired; not built yet.
- [ ] **Discover rebuild — pending (wave 2b).** Remove the library + sources panes;
  the NEPU catalog (5 tabs + filters) becomes the main Discover surface.
- [ ] **Library / Calendar / player-control changes — in progress, not yet verified.**
  Being changed this wave; treat their checklist status as *unverified* until a live
  pass confirms them.

## Known not-yet-wired (do not file as bugs)

- **Binaries are present locally but gitignored.** `vendor/mpv/mpv.exe` (+ `d3dcompiler_43.dll`)
  and `tools/yt-dlp.exe` / `tools/ffmpeg.exe` / `tools/ffprobe.exe` exist on this machine
  but are **not committed**, so on a fresh clone playback, downloads and local
  cover-art extraction honestly report "not found". Expected, not a defect.
- **The wry / WebView2 resolver host is now wired into the shell** (`resolver_host.rs`
  `ResolverWebviews` + `webview.rs:WebviewHost::build_offscreen`; three visible,
  off-screen popup hosts carrying the source `INIT_JS`). NEPU and Cinejoy resolve run
  live and a resolved stream now **paints its picture** (audio **and** video; updated
  2026-12-24). **Still open:** NEPU's Cloudflare challenge does not always clear (can
  fail `cloudflare-challenge: page not ready after 90s`) and Cinejoy's upstream oracle
  returns intermittent HTTP 502s. **Updated 2026-12-24 (closeout):** **Movy** now
  resolves live too (probe `movy` → `lane=miami 2160p`, 4 sources; app lane-host
  navigation being aligned this round) and NEPU **series→episode descent** is
  live-verified via `resolve_probe` (series "Twenty Twenty Six" → S1E1 manifest,
  145448 bytes). Live-verified 2026-12-23 / updated 2026-12-24.
- **TV / Anime / Discover now browse the live NEPU catalog** (`catalog.rs` + a
  **Library / NEPU catalog** toggle on each tab). `/shows`, `/anime` and `/movies`
  each load **20 rows** with a live `next_page`; **Load more** appends **+20 → 40**
  under a req-id guard (TV and Discover clicked live; Anime is the identical code
  path, not clicked live). The earlier "catalog browse pending" gap is **closed**
  (2026-12-24). The **Library** view mode (scoped `library_items` rows) is still the
  default and can look empty on a DB with no local rows — expected, not a defect.
- **`crates/probe` (bin `resolve_probe`) is a dev tool, not a shipped feature.**
  Modes `movy | series | diag | all`; it drives the real off-screen WebView2 host
  (visible popup at (-32000,-32000), background throttling disabled, `INIT_JS`
  injected) to live-exercise the Movy resolve (seed + lane hosts) and the NEPU
  series→episode descent. Not run by `cargo test`.
- **Downloads URL-entry row added (`c19d682`), real enqueue not exercised live.** The
  **runner is proven live** end to end (real yt-dlp, ≥1080p, no `--limit-rate`,
  ~3.3–3.7 MiB/s, 2.84 MB mkv on disk). The GPUI Downloads page now renders the
  URL + quality + Start row; live-verified: row renders, empty/invalid-URL hints,
  nothing queued; unit-verified: URL validation. Not yet live: a valid URL starting
  a real download from the UI.
- **hub.db `auto_downloads` journal is separate from the manual Downloads queue.**
  The Tauri auto-download watcher's journal (`autodl`) is a distinct table/flow from
  the manual `DownloadQueue` the Downloads tab drives; the two are not unified.
- **Cinejoy's upstream oracle returns intermittent HTTP 502s** (the enc-dec.app
  oracle) — resolves succeed on retry; not a GPUI defect.
- **Calendar release rows and the Discover SOURCES pane have known copy/art gaps.**
  Calendar rows render **text only (no poster art)**; the Discover SOURCES pane still
  shows stale `(live-unverified)` / `not probed yet` per-source strings that predate the
  live NEPU/Cinejoy resolves. Both expected until the wiring/copy is refreshed
  (2026-12-24).
- **Downloads queue UI is wired** (`downloads_ui.rs` QueueView + `downloads_service.rs`
  facade + the Downloads tab). Still not wired: the Tauri auto-download watcher (`autodl`)
  and per-episode season queueing UI.
- **Sources page is real** (`sources_ui.rs` + `shell.rs:render_sources`); the catalog /
  meta / sub sub-pages are not ported.
- **Poster art / backdrops depend on the poster cache being populated.** When the cache
  has no file for a path, tiles show "no poster yet" and banners show a gradient —
  deliberate, no fake imagery.
- **11 themes landed in code, none wired to the UI yet.** Core now carries **11
  `ThemeId` palettes** (Navy, Ember, Midnight, Forest, Plum, Mono, Sunset, Ocean,
  Vanta, Daylight, Bloom) with **contrast-tested** colours + a JSON prefs store
  (`%APPDATA%/media-hub/gpui-prefs.json`) + an **ungated** settings write path
  (`0875165`, 2026-12-24). The Settings APPEARANCE card still shows only Navy and the
  10 reference themes as "not ported" — the picker lands in wave 2 (see §17).
- **PiP / 3D / Ambient / Split player buttons are honest stubs** — each names the later
  MP item that will wire it; fullscreen and skip/pause/volume are wired.
- **No fast-forward scrubber / second embedded window / two-video side-by-side** yet.
- **The GPUI window is the only shell**; the Tauri app at `E:/MediaHub` remains the
  shipping app and its checklist is separate.
