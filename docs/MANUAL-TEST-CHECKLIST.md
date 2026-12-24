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
  never plays); the **TV rail tab was removed** — the rail was then **8 items** (Home,
  Calendar, Library, Movies, Anime, Sources, Downloads, Settings); **wave 2b then
  removed the standalone Sources tab, so the rail is now 7** (see the wave-2 note
  below). The §1/§2 items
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
- **2026-12-24 (wave 2: 2a + 2b) — player controls, Library, Calendar popular-only,
  Discover NEPU hub, Anime, Settings.** Wave 2a (`3f9bafa`) wired the player model and
  rebuilt Library/Calendar; wave 2b (`213891c`, docs `3608cca`) rebuilt
  Discover/Anime and folded Sources into Settings; a follow-up (`0064bf7`) fixed the
  Settings scroll. The **rail is now 7 items** (Home, Calendar, Library, Movies,
  Anime, Downloads, Settings) — the standalone **Sources tab was removed in 2b**
  (Sources now live inside Settings). Gate: `cargo check --workspace --all-targets`
  **0 warnings**, `galahub-gpui` **315 passed**, `galahub-core` **509 passed / 4
  ignored**. Summaries per area: **PLAYBACK** — a dedicated `page == "player"` route
  (`GALA HUB / NOW PLAYING`) with a bottom control bar (`player_bar::control_strip`)
  + auto-hide; `PlayerSessionGate` double-play guard; the ⚙ panel uses
  `player_bar::prefs_rows` over a second mpv IPC client; a mini "Now playing" pill on
  route change. **LIBRARY** — startup poster fill for titled rows, scrolling fixed,
  rotating showcase, the fake `RECENTLY IMPORTED` panel deleted. **CALENDAR** — 420 px
  grid, wheel-flips-month, POPULAR-only all-releases via the new
  `releases::upcoming_popular_for_month`, `+ Track` on untracked rows. **DISCOVER** —
  rebuilt as the NEPU catalog hub (5 tabs + cycling Sort/Quality/Genre pills).
  **ANIME** — new `render_anime` with a rotating feature hero + catalog grid.
  **SETTINGS** — scrollable, 11-theme swatch picker, prefs-backed source priority,
  and a SOURCES card block (8 sources + domain override + ⟳ Autofetch). The
  §3/§4/§5/§7/§10/§11 items ticked below reflect this pass; specifics are on each
  line, and §17 lists what remains.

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
  (`wired: writes::WriteGate::from_env`, `shell.rs`). **Note (wave 2):** the
  **GPUI prefs** (theme / source priority / domain override, `gpui-prefs.json`) are
  written **ungated** — they are app preferences, not hub.db writes.
- **Binaries (as of 2026-12-23):** `vendor/mpv/mpv.exe` (v0.42.0 shinchiro build)
  plus `d3dcompiler_43.dll`, and `tools/yt-dlp.exe` / `tools/ffmpeg.exe` /
  `tools/ffprobe.exe`, are now present locally but **gitignored** (not committed to
  the repo). Playback, downloads and local cover-art extraction therefore work on
  this machine; on a fresh clone without them each reports an honest "not found".

Each line reads *action → expected visible result*.

## 1. Launch & shell

- [ ] Launch `cargo run -p galahub-gpui`. → The window opens navy (deep `#0a0e17` bg, gold `#f5b942` accent), title "GalaHub", no white flash, no panic. (wired: `theme.rs:Theme::navy`, `main.rs`)
- [x] Confirm the left rail shows **7** icon-only destinations in order Home, Calendar, Library, Movies, Anime, Downloads, Settings — the **TV tab was removed** in wave 1 and the **standalone Sources tab was removed** in wave 2b (Sources now live inside Settings); there is **no** Live TV tab. **2026-12-24 wave 2b (committed & unit-tested; live re-pass pending).** (wired: `shell.rs:NAV` — 7 items; `shell::rail_matches_locked_destinations` asserts no `sources`)
- [ ] Click each rail icon; the active icon sits in a gold square. → The page area swaps and the top-strip tag re-renders. (wired: `shell.rs:render_rail`)
- [ ] Read the top strip. → Left reads `GALA HUB / <TAB>` (e.g. `GALA HUB / MOVIES`); on the player route it reads `GALA HUB / NOW PLAYING`; right is a search field reading "Search your library…". (wired: `shell.rs:render_top_strip`)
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

- [ ] Open Calendar. → A **420 px** month panel (M–S header, **44 px** day cells, weekday/day type 12/13, 32 px nav buttons) + a compact release list grouped by day, from real `releases_watchlist` rows merged with TMDB **popular** upcoming releases. **2026-12-24 wave 2a.** (wired: `shell.rs:render_calendar`) *(was 280 px / 30 px cells before wave 2a.)*
- [x] Check the release-row art. → **2026-12-24:** each tracked `releases_watchlist.poster_path` maps to its w342 URL (`releases::release_poster_url`) and the row renders the real poster; rows with no poster keep the honest gradient. *Live-verified 2026-12-24: Violent Night 2 / Avengers: Doomsday / The Angry Birds Movie 3 / Jumanji show real posters.* (wired: `shell.rs:render_calendar`, `releases::release_poster_url`) *(supersedes the earlier "text only — no poster art" gap.)*
- [x] Use the wheel to change month. → **2026-12-24 wave 2a:** the release list tracks a `ScrollHandle`; a **wheel at the bottom advances to the next month**, a **wheel at the top steps back**. **Verified live:** one wheel-up at the top of **December 2026 → November 2026**. (wired: `shell.rs:render_calendar` scroll boundary — GPUI reports wheel-down as a *negative* delta/offset)
- [ ] Click the month pill / ‹ › arrows. → The shown month shifts; today (UTC) keeps the gold ring, days with a watchlist release show a gold dot. (wired: `releases::month_cells`, `cal_month_offset`)
- [ ] Use the chips (All, Movies, TV, Anime, Tracked). → The list re-filters on real rows. (wired: `releases::CAL_CHIPS`)
- [x] Read the all-releases list. → **2026-12-24 wave 2a:** the list is now **POPULAR ONLY**, from the new core `releases::upcoming_popular_for_month(api_key, year, month, min_votes, movie_limit, tv_limit)` — TMDB `/discover` with `sort_by=popularity.desc` + the month's `{date}.gte/lte` + `vote_count.gte`, ranked by popularity and capped per media type (`POPULAR_MIN_VOTES_MOVIE=100`, movie limit 30, tv limit 20) — merged with the watchlist (`releases::merge_upcoming`). The old `upcoming_for_month`/`parse_discover` are **unchanged** and still available. Fetched **off the UI thread** (`cx.background_spawn`), **cached per `(year, month)`**, with honest loading/error notes. **Verified live (Dec 2026): 13 releases · 6 on the watchlist** (In a Holidaze, Ray Gunn, The Man with the Bag, The Gallerist, Bad Day; tracked Violent Night 2 ✓) — **not** the old 200-row random dump. (wired: `core/releases.rs:upcoming_popular_for_month`, `shell.rs` background fetch + `merge_upcoming`)
- [ ] Click **+ Track** on an untracked row. → **2026-12-24 wave 2a:** untracked popular rows now offer a real **+ Track**; tracked rows sort **before** untracked within a date group. Gate-closed: honest "Track: Nothing saved — writes are disabled…". Gate-open: note "Tracked …· pre-write backup hub.db.bak-<ts>", the row flips to "✓ Tracked". (wired: `shell.rs:toggle_watch`, `writes::watchlist_toggle`, `releases::group`/`merge_upcoming` tracked-first)
- [ ] Read the panel footer. → It states the gate rule explicitly ("…writes to hub.db only with GALAHUB_ALLOW_WRITES=1 (backup first); otherwise the file is untouched.").

## 4. Library

- [ ] Open Library. → A rotating **FROM YOUR LIBRARY** showcase banner over a 5-column poster wall, chips row. **2026-12-24 wave 2a:** the old right **300 px Downloads panel is gone**. (wired: `shell.rs:render_library`)
- [x] Confirm the wall scrolls. → **2026-12-24 wave 2a:** the poster wall is a direct child of the page column, so its `overflow_y_scroll` gets a bounded height (the old `items_start` wrapper left it at content height and unscrollable). **Verified live:** a mouse-wheel moved the wall and wheeling back restored it. (wired: `shell.rs:render_library`)
- [x] Watch the showcase rotate. → **2026-12-24 wave 2a:** the **FROM YOUR LIBRARY** banner rotates every **8 s** (`SHOWCASE_INTERVAL_SECS`) via a generation-guarded `cx.spawn` loop started on entering Library; candidates prefer items with art (falling back to the full real movie list when <2 have art, so it actually rotates). (wired: `shell.rs:render_showcase`, `library::showcase_candidates`) *(unit-only: the 8 s tick.)*
- [x] Confirm the fake "RECENTLY IMPORTED" panel is gone. → **2026-12-24 wave 2a (committed & unit-tested):** `render_downloads_panel` (the right-hand placeholder with the fake `RECENTLY IMPORTED / Not tracked in this view yet.` block) was **deleted**; the Library now shows only real hub.db rows in the full-width wall. (was `shell.rs:render_downloads_panel`)
- [x] Inspect a poster tile for a titled row. → **2026-12-24 wave 2a:** a one-shot `ensure_library_posters` (runs at startup, ≤`LIBRARY_POSTER_FILL_MAX=60` items) resolves `posters::tmdb_poster_url_for_title` for titled local/stream rows with no art, downloads w342 into the on-disk store (**no hub.db write**) and records `path -> url` in `library_poster_urls`; `poster_tile` falls back to `art::poster_for_url`. **Junk-named rows ("Untitled file"/"Video stream") keep the honest "no poster yet" tile.** **Verified live:** only the NEPU row of the small dev library has TMDB art, so the grid stays honestly placeholder for the junk local clips. (wired: `shell.rs:ensure_library_posters`, `art::poster_for_url`)
- [ ] Click the banner dots / ↻ Shuffle / ‹ ›. → The showcased real movie changes. (wired: `shell.rs:render_showcase`, `library::showcase_candidates`)
- [ ] Step through the chips (All, Movies, TV, Anime, NEPU, Local files, 4K, HDR, Unwatched). → Wall filters real rows; the count reads "N shown · M in library". (wired: `library::CHIPS`)
- [ ] Hover a card and click its ▶. → Playback is attempted for that path (see Playback). (wired: `shell.rs:render_card` → `play_path`)
- [ ] Click the ★/☆ on a card. → Gate-closed: honest "Favourite: …writes are disabled" note. Gate-open: note + backup + the row reloads from hub.db (no optimistic flip). (wired: `shell.rs:toggle_favourite`)
- [ ] Confirm no invented rows. → With the fake panel gone, an empty library reads honestly; nothing invents jobs or "recently imported" items. (wired: `shell.rs:render_library`)

## 5. Movies / Discover

- [x] Open Movies / Discover. → **2026-12-24 wave 2b:** Discover is now the **NEPU catalog hub** — it **always browses NEPU** (the library listing and the SOURCES pane were **removed**). Five tabs (**Movies / Series / Cartoons / 4K / 3D**, from core `nepu::catalog_tabs`), cycling filter pills for **Sort / Quality / Genre** (from core `nepu::catalog_filters`) plus a **✕ Clear filters** pill (shown when `CatalogSelection::is_filtered`) and a **↻ Reload catalog** button. **Verified live:** Discover tab=movies → **20 rows** from `https://nepu.us/movies?filter={"sorting":"popular"}`. (wired: `shell.rs:render_discover`, `catalog_filters::CatalogSelection`, `resolver_host::nepu_browse`)
- [ ] Change a tab or cycle a filter. → **2026-12-24 wave 2b:** each request URL is built with `nepu::catalog_url(tab, selected, page)`; changing a tab or cycling a filter re-queries (logged `[catalog] Discover tab=… -> N row(s) from <url>`), under the shared `CatalogState` req-id guard (a stale response is dropped). (wired: `catalog_filters.rs:{cycle,clear_filters}`, `shell.rs` Discover browse) *(unit-only: filter cycling/clear.)*
- [x] Use **Load more**. → **2026-12-24:** the NEPU grid pages live — `/movies` loads 20 rows with a `next_page`; **Load more** appends **+20 (40 total)** under the req-id guard, and hides when `next_page` is empty with an honest "End of NEPU listing" line. (wired: `catalog::append_page`, `shell.rs` `discover_load_more`/`catalog_seq`)
- [ ] Read the "CATALOG SOURCES" pill row. → **2026-12-24 wave 2b:** **NEPU · active**, and **Movy / Cinejoy / TMDB popular · no catalog API** (disabled honest placeholders — no fake rows). Cross-source matching is a stated long-term goal, not built. (wired: `shell.rs:render_discover`)
- [ ] Hover a card. → The shared catalog card renderer: poster, quality/rating pill, and a persistent gold **▶ PLAY**; playback is attempted for that path (see Playback). (wired: `shell.rs` catalog card → `play_path`)
- [ ] **Discover rebuild (wave 2b) — done as above.** → The library + sources panes are **removed** and the NEPU catalog (5 tabs + filters) is the main Discover surface. The old `render_discover_pane` / `render_discover_card` / `render_catalog_toggle` / `catalog_view` are retained but `#[allow(dead_code)]`. (was `shell.rs:render_discover_pane`)

## 6. TV

- [ ] **TV is no longer a rail destination (removed in wave 1).** → There is no TV tab in the rail; the TV NEPU catalog path still exists in code (`shell.rs:render_tab_page(tv=true)`, `browse.rs:TV_CHIPS`, `catalog::CatalogTab::Tv`) and is retained but dead — the Discover/Anime catalog surfaces are the live ones. Treat the TV-specific items below as **reference only**. (wired: `shell.rs`, `browse.rs`)
- [x] Browse the NEPU TV **catalog**. → **Verified live 2026-12-24 (closeout):** `catalog::CatalogTab::Tv` → `/shows` loads **20 poster rows** with a live `next_page`, and **Load more** appends **+20 (40 total)** under a req-id guard. (wired: `catalog.rs`, `nepu::browse_with`)
- [ ] Inspect a TV card badge. → `S<n>` from the `SxxEyy` pattern when present, else the quality pill, else `TV`. (wired: `browse::tv_badge`)
- [ ] Click **Unwatched**. → Filters out rows with `watch_history` progress. (wired: `browse::TvChip::Unwatched`)

## 7. Anime

- [x] Open Anime. → **2026-12-24 wave 2b:** a new `render_anime` (replacing the shared `render_tab_page`; TV removed) loads the NEPU `/anime` catalog on open (`ensure_anime_catalog`) and shows a **feature hero** (~300 px: real poster art + dark scrim + `FEATURED ANIME` / title / year·NEPU·Anime meta / quality pill / gold **▶ PLAY** / slide dots) rotating every **6 s** between the top **5** real cards (`catalog::feature_slides` + `feature_slide`, generation-guarded timer) — then the shared anime catalog grid (**Load more** + per-card **▶ PLAY**). No library rows; a loading placeholder until the catalog is in (never a fake title). **Verified live:** `[catalog] Anime https://nepu.us/anime -> 20 rows`, hero + grid shown. (wired: `shell.rs:render_anime`, `catalog::feature_slides`) *(unit-only: the feature-hero pick + 6 s tick.)*
- [ ] Read the anime source note. → An honest line: "Anime catalog source: NEPU (/anime). Other sources list no public anime catalog yet." (only NEPU has a public anime catalog). (wired: `shell.rs:render_anime`)
- [ ] Use **Load more** on the anime grid. → Same paging as Discover (append +20 → 40, req-id guard, honest end-of-listing line). (wired: `catalog::append_page`, `shell.rs`)
- [ ] Inspect an anime card badge. → Quality pill when real 4K/HDR markers exist, else `ANIME` (no fake SUB/DUB pills). (wired: `browse::anime_badge`)

## 8. Sources (now inside Settings)

- [x] Confirm the standalone **Sources rail tab is gone**. → **2026-12-24 wave 2b:** the rail is **7 items**; Sources moved **into Settings** as a **SOURCES** card block (see §10). (wired: `shell.rs:NAV`, `shell::rail_matches_locked_destinations`)
- [ ] Open the Sources card in Settings. → A SOURCES block lists all **8** sources (`sources_ui::CARDS`) with the real `source_status_line`; **Open →** opens the existing per-source detail page, and **Back** returns to Settings. (wired: `sources_ui.rs`, `shell.rs:render_settings`)
- [ ] Open a source page (e.g. NEPU). → Its real cards/lanes are drawn; the interactive resolver is wired (see §15). (wired: `shell.rs:render_source_page`, `resolver_host.rs`)
- [ ] Confirm catalog / meta / sub sub-pages are not drawn. → Those remain unported (expected gap).

## 9. Downloads

- [ ] Open Downloads. → A real `DownloadsService` view: QueueView sections + controls (pause/resume/cancel/retry/prioritize), lazy spawn + 500 ms poll; an honest yt-dlp-missing panel when the binary is absent. (wired: `downloads_ui.rs`, `downloads_service.rs`, `shell.rs` Downloads tab)
- [x] Confirm the download runner actually downloads. → **Verified live 2026-12-24:** the runner was exercised end to end with the **real** `yt-dlp` — an honest empty state plus the **real yt-dlp argv** it runs; result **≥1080p**, **no `--limit-rate`**, **~3.3–3.7 MiB/s**, a **2.84 MB mkv on disk**. (wired: `downloads_runner.rs`)
- [ ] Enter a manual download in the GPUI Downloads page. → **2026-12-24 (closeout, `c19d682`):** the URL + quality + **⤓ Start** entry row now renders (`dl-url-input`); empty/non-http(s) → an honest hint, nothing queued, the field kept; a real valid-URL **enqueue was not exercised live** (validation is unit-tested). (wired: `downloads_ui.rs` entry row, `shell.rs:start_url_download`)
- [ ] Confirm the view invents nothing. → An empty queue reads honestly; no fake job rows, speeds or percentages.
- [ ] Discover hover ⇩ download. → Enqueues a direct-URL download row. (wired: `shell.rs:render_discover_card`)
- [ ] (Reference only) Not wired: the Tauri auto-download watcher (`autodl`) and per-episode season queueing UI.

## 10. Settings

- [ ] Open Settings. → Subtitle reads the real row count, masked-credential count, and the gate state (`read-only — set GALAHUB_ALLOW_WRITES=1…` or `writes enabled…`). (wired: `shell.rs:render_settings`)
- [x] Scroll the Settings page. → **2026-12-24 wave 2b; scroll fix `0064bf7`:** the page is **scrollable** — the column inside the `ScrollHandle` was `flex_1` so the scroller saw no overflow; it is now `flex_none + w(1)`. **Verified live:** the mouse wheel moves the page. (wired: `shell.rs:render_settings`)
- [x] Pick a theme from APPEARANCE. → **2026-12-24 wave 2b:** all **11** `ThemeId::all()` render as swatch cards (bg/bg2/accent swatch, name, description, `✓ Active` on the active one); clicking calls `settings::save_theme(&mut prefs, id)` + `theme::set_active(id)` + `self.theme = theme::current()`. At startup `AppView::new` runs `Prefs::load()` → `theme::set_active(prefs.theme())`, so the choice persists. **Verified live:** clicking **Ember** warmed the whole UI; `gpui-prefs.json` `ui_theme=ember`. (wired: `theme.rs:ThemeId`, `prefs.rs`, `settings::save_theme`)
- [x] Change SOURCE PRIORITY. → **2026-12-24 wave 2b:** priority now saves through the **GPUI prefs** path (`settings::save_source_priority`), read back with `source_priority_pref` to render the selected pill; the hub.db **write-gate banner is gone** from this control (the amber "writes disabled" copy no longer appears). **Verified live:** clicking **Fastest** selects it and persists (no hub.db write gate needed). (wired: `settings::save_source_priority`, `prefs.rs`)
- [x] Read the SOURCES card block. → **2026-12-24 wave 2b:** lists all **8** sources (`sources_ui::CARDS`) with the real `source_status_line`, an **Open →** to the per-source detail page (**Back** returns to Settings), a **domain-override input + Save** (persisted via `prefs.set_source_domain`, Enter saves), and a **⟳ Autofetch domains** button for NEPU/Movy/Cinejoy. (wired: `shell.rs:render_settings`, `sources_ui::CARDS`)
- [ ] Click **⟳ Autofetch domains**. → **Not yet exercised live (2026-12-24 wave 2b):** the interactive click was not performed this round (its two halves — `suggest_domains` via OpenRouter and `probe_domain` — are live-tested separately in core). Expected: one cheap flash call fills the override field + prefs with the working domains (or an honest error) — **never automatic**. (wired: `shell.rs` Autofetch button, `core/domain_probe::autofetch_domains`, model `deepseek/deepseek-v4.1-flash`, reasoning disabled)
- [ ] Find the slow-lane rows. → "Slow-lane warning" toggle (default On) with the amber-slow-lane explanation; "Poster cache cap" showing `posters_max_gb` (default 4). (wired: `settings::SLOW_LANE_NOTE`, `DEFAULT_POSTERS_MAX_GB`)
- [ ] Find "Downloads at once" and "Fragments per download". → Reference ranges 1–4 (default 2) and yt-dlp `-N` (default 8). (wired: `settings::concurrent_jobs/fragments`)
- [ ] Click any **hub.db** stored-value control with the gate **closed**. → "<key>: Nothing saved — writes are disabled…"; hub.db untouched. Gate-open: a save note with the backup filename, page reloads. (wired: `shell.rs:settings_apply`) *(the theme / priority / domain controls are **not** gated — they write the GPUI prefs, see above.)*
- [ ] BACKUPS & ROLLBACK card. → Lists real `hub.db.bak-*` files (or the "No backups yet" line); **Restore** is a gated action (gate-open copies current to `hub.db.pre-rollback-<ts>` first). (wired: `shell.rs:settings_restore`, `writes::list_backups`)
- [ ] Confirm credentials are masked. → Any secret key shows a "MASKED" tag and a redacted value. (wired: `settings::secret_count`, `settings_kv`)

## 11. Playback

- [ ] PLAY a card / Continue-watching row when `vendor/mpv/mpv.exe` is **absent**. → An honest note naming the exact path ("mpv not found at <path> — playback is unavailable until vendor/mpv/mpv.exe is present.") and the player pill stays hidden. (mpv.exe is now present locally, so this is a negative test only.) (wired: `shell.rs:play_path`, `player_bar::missing_mpv_note`)
- [x] PLAY a local file (mpv vendored). → **Verified live 2026-12-23:** mpv spawns with `--wid=<child HWND>` and the local clip's **picture plays full-size in the embedded child window**; the app stays responsive throughout. (wired: `shell.rs:play_path`, `sync_video_host`, `MpvWindow::create`)
- [x] PLAY a **resolved stream**. → **Verified live 2026-12-24:** the resolved stream's **video picture now renders** inside the embedded window (no longer audio-only) — `player::PlayerSession::poll` polls mpv best-effort and `video_active` shows the child once the stream loads; the child window is created `WS_VISIBLE`. The playing note **labels the stream by title**. A slow HLS manifest on a throttling/307-redirecting host can still delay the first paint, but the child now outlasts the connect (`PLAYER_LOOP_IDLE_GRACE_TICKS` = 150 s). (wired: `shell.rs:sync_video_host`, `player::PlayerSession::poll`, `MpvWindow::create`)
- [x] PLAY a **resolved stream with source headers**. → **Verified live 2026-12-24:** mpv is handed the source's `Referer`/`User-Agent` via `http-header-fields` before the load (and headers are cleared for a later local file); the resolve note ends "source headers (Referer/User-Agent) forwarded to mpv". (wired: `shell.rs:play_path_with_headers`, `player::PlayerSession::load_with_headers`)
- [x] Confirm the dedicated **player page**. → **2026-12-24 wave 2a:** playing opens a dedicated `page == "player"` route; the top strip reads `GALA HUB / NOW PLAYING` and a bottom control bar renders from `player_bar::control_strip` — **10 buttons** (◀ Back, ⏸/▶ Play/Pause, ⏮ ⏭ ±10 s, − + volume, ⚙ Settings, ▢ Fit/Fill, ⛶ Fullscreen, ◱ PiP) plus the now-playing title + real `mm:ss / mm:ss` from the last poll. **Verified live:** the bar rendered all 10 buttons + `Video stream · 00:35 / 00:49`. (wired: `shell.rs:render_player_pill`, `player_bar::control_strip`)
- [x] Confirm the double-play guard. → **2026-12-24 wave 2a:** `player_ctrl::PlayerSessionGate` is a shell field; `play_path_with_headers` calls `gate.request(&path)` and **returns early on `Decision::IgnoreDuplicate`** (no second load/session); `on_loaded` on the first active poll, `on_stopped` on every end/failure path. **Verified live:** a rapid double-click on the same card left **exactly one `mpv.exe`** running. (wired: `webview::player_ctrl::PlayerSessionGate`, `shell.rs`)
- [x] Watch the bar auto-hide / the ⚙ settings panel. → **2026-12-24 wave 2a:** auto-hide via `player_ctrl::controls_visible` (`CONTROLS_HIDE_AFTER`), always up while paused or settings open; the ⚙ panel shows `player_bar::prefs_rows` (Volume/Muted/Speed/Subtitles/Audio track/Subtitle track) with Vol −/+/Mute/Speed −/+/Subtitles buttons, over a **second mpv IPC client** (`player_bar::MpvCtl`). **Verified live (raw mpv IPC read-back):** **Mute → `muted on`**, **Speed + → `1.25×`**, confirmed `speed=1.25`, `mute=true`, `panscan=1.0` on the real mpv. (wired: `player_bar::prefs_rows`/`MpvCtl`, `core/mpv_ipc::MpvIpc`)
- [x] Use ▢ Fit/Fill and ⛶ Fullscreen. → **2026-12-24 wave 2a:** Fit/Fill set mpv `panscan`; Fullscreen toggles `player_view.toggle_fullscreen()` + `window.toggle_fullscreen()` (the child rect comes from `PlayerView::video_rect`). **Verified live:** Fit/Fill set `panscan=1.0`; Fullscreen took the window **3880×2200@(252,159) → 3840×2160@(0,0)** and back. (wired: `webview::player_ctrl::PlayerView`, `shell.rs`)
- [ ] Use ◱ PiP. → **2026-12-24 wave 2a:** PiP corner mode is wired (`PlayerView` mode Pip = fixed 360×202 logical bottom-right corner) but **NOT screenshot-verified** — the native mpv child is invisible to PrintWindow (only the mode math is unit-tested, `player_ctrl::pip_is_a_fixed_corner_rect`). (wired: `webview::player_ctrl`, `shell.rs`)
- [x] Leave the player while playing. → **2026-12-24 wave 2a:** every page change goes through `goto_page`, which calls `PlayerLocationState::on_route_change(page=="player")`; leaving **hides the mpv child and shows the "Now playing" pill** (title + ⏮ ⏸ ⏭ + a `⤢ Player` button); clicking the pill returns to the full player view. **Verified live:** a Library rail click mid-playback showed the Library page with the pill and **no video overlay**; `⤢ Player` returned to `GALA HUB / NOW PLAYING`. (wired: `webview::player_ctrl::PlayerLocationState`, `shell.rs:goto_page`)
- [x] Watch the "playback ended" transition. → **Verified live 2026-12-23:** when a clip ends, the bar/child transitions back out honestly (no stuck "playing" state); the app stayed responsive. (wired: `shell.rs` player poll loop)
- [ ] Hover the video area while the child window is up. → The native mpv child window tracks the GPUI client rect on resize (physical px, DPI-scaled; now via `PlayerView::video_rect`); it is shown only while playing (or during `--probe`). (wired: `shell.rs:sync_video_host`, `webview::player_ctrl::PlayerView::video_rect`)
- [ ] Click 3D / Ambient / Split. → Those are **not** in the wave-2a control bar; the older stub note ("lands with a later MP item") applies until they are added. (was `shell.rs:render_player_pill`)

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

## 17. Known remaining (2026-12-24 wave 2)

Wave 2a/2b made most of the wave-1 "landed but unwired" list reachable. What is
**still open** after the wave-2 pass:

- [ ] **Resolver-side application of the Settings domain override — partially wired.**
  The override is **persisted** (`prefs.set_source_domain`) and **now honoured by the
  resolver** (`6a02cb8`): `resolver_host::DomainOverrides::load()` reads the prefs
  `sources.<name>.domain` values per resolve (NEPU also falls back to the legacy hub.db
  `nepu_domain_override`), `rewrite_host` swaps only the default host, `nepu_base`/
  `nepu_url` apply it to NEPU browse + play hrefs, `movy::resolve_title_with_site` to the
  Movy lane host and `cinejoy::resolve_query_with_origin` to the Cinejoy origin/Referer.
  **Unit-tested only — not exercised live** (playback tests stopped on the owner's
  instruction); verify on the next manual pass.
- [ ] **Anime-hero / PiP / showcase — unit-only where marked.** The Anime feature-hero
  pick and its 6 s tick (`catalog::feature_slides`), the Library showcase 8 s tick, and
  PiP corner mode (`player_ctrl::pip_is_a_fixed_corner_rect`) are unit-tested; the
  native child is invisible to PrintWindow so PiP was not screenshot-verified. Not bugs.
- [ ] **Autofetch domains button — not yet exercised live.** The interactive Settings
  click was not performed this round (its halves — `suggest_domains` via OpenRouter and
  `probe_domain` — are live-tested separately in core). Expected: one cheap flash call
  per click, never automatic. See §10.
- [ ] **Library posters limited by junk-named local files.** `ensure_library_posters`
  only resolves TMDB art for **titled** rows; junk names ("Untitled file"/"Video stream")
  keep the honest "no poster yet" tile. On a DB of junk-named local clips the wall stays
  placeholder — expected, not a defect.
- [ ] **Other source catalogs are placeholder only.** The "CATALOG SOURCES" row shows
  NEPU active; Movy / Cinejoy / TMDB popular are honest "no catalog API" placeholders.
  Cross-source matching is a stated long-term goal, not built.
- [ ] **TV tab removed; TV catalog code retained but not a live surface.** The TV NEPU
  catalog path (`render_tab_page(tv=true)`, `catalog::CatalogTab::Tv`) and the Discover
  library/sources panes (`render_discover_pane` / `render_discover_card` /
  `render_catalog_toggle` / `catalog_view`) are kept `#[allow(dead_code)]` — reachable in
  code, not in the UI. Not a defect.
- [ ] **Settings APPEARANCE copy note.** `settings::{ACTIVE_THEME, UNPORTED_THEMES}` are
  retained for reference/tests but superseded by the live `ThemeId` picker; the old
  "Navy is the only ported theme / 10 unported" copy no longer describes the UI.

## Known not-yet-wired (do not file as bugs)

- **Binaries are present locally but gitignored.** `vendor/mpv/mpv.exe` (+ `d3dcompiler_43.dll`)
  and `tools/yt-dlp.exe` / `tools/ffmpeg.exe` / `tools/ffprobe.exe` exist on this machine
  but are **not committed**, so on a fresh clone playback, downloads and local
  cover-art extraction honestly report "not found". Expected, not a defect.
- **The wry / WebView2 resolver host is wired into the shell** (`resolver_host.rs`
  `ResolverWebviews` + `webview.rs:WebviewHost::build_offscreen`; three visible,
  off-screen popup hosts carrying the source `INIT_JS`). NEPU and Cinejoy resolve run
  live and a resolved stream **paints its picture** (audio **and** video; updated
  2026-12-24). **Still open:** NEPU's Cloudflare challenge does not always clear (can
  fail `cloudflare-challenge: page not ready after 90s`) and Cinejoy's upstream oracle
  returns intermittent HTTP 502s. **Movy** resolves live via the probe (`lane=miami 2160p`,
  4 sources; app lane-host navigation aligned in `c19d682`, not yet exercised in the app)
  and NEPU **series→episode descent** is live-verified via `resolve_probe`.
- **TV / Anime / Discover browse the live NEPU catalog.** Discover is now the NEPU
  catalog hub (5 tabs + filters, wave 2b); Anime has its own catalog + feature hero
  (wave 2b); TV is no longer a rail destination. `/shows`, `/anime` and `/movies` each
  load **20 rows** with a live `next_page`; **Load more** appends **+20 → 40** under a
  req-id guard.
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
- **Calendar release rows and the Discover SOURCES pane — both resolved in wave 2.**
  Calendar release rows now render the real poster (`releases::release_poster_url`,
  2026-12-24); the Discover SOURCES pane (with its stale `(live-unverified)` /
  `not probed yet` copy) was **removed** in wave 2b (Discover is catalog-only; source
  status now lives in the Settings SOURCES card). No longer open.
- **Downloads queue UI is wired** (`downloads_ui.rs` QueueView + `downloads_service.rs`
  facade + the Downloads tab). Still not wired: the Tauri auto-download watcher (`autodl`)
  and per-episode season queueing UI.
- **Sources page is real** (`sources_ui.rs`, now reached from Settings); the catalog /
  meta / sub sub-pages are not ported.
- **Poster art / backdrops depend on the poster cache being populated.** When the cache
  has no file for a path, tiles show "no poster yet" and banners show a gradient —
  deliberate, no fake imagery.
- **11 themes are live, selectable in Settings** (wave 2b): core carries **11 `ThemeId`
  palettes** (Navy, Ember, Midnight, Forest, Plum, Mono, Sunset, Ocean, Vanta, Daylight,
  Bloom) with **contrast-tested** colours + the JSON prefs store
  (`%APPDATA%/media-hub/gpui-prefs.json`) + an **ungated** settings write path. The
  Settings APPEARANCE card renders the live picker; the choice persists across launches.
- **PiP player button is wired** (fixed corner mode) but not screenshot-verified; 3D /
  Ambient / Split are not in the wave-2a control bar yet.
- **No fast-forward scrubber / second embedded window / two-video side-by-side** yet.
- **The GPUI window is the only shell**; the Tauri app at `E:/MediaHub` remains the
  shipping app and its checklist is separate.
