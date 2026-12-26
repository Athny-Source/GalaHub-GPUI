# GalaHub — Tauri → GPUI parity matrix (AUDIT1)

Read-only audit. Source of truth for the port: the Tauri app at `E:/MediaHub`
(Rust `src-tauri/src`, React `src`). Target: `D:/GalaHub-GPUI`
(`crates/core` = `galahub-core`, `crates/app` = `galahub-gpui`).
Statuses are derived from code that exists today, cross-checked against
`AUTOLOOP.md` (authoritative done/open list) and `docs/PORT-PLAN.md`.
Nothing here is ticked unless a real function/view backs it; unproven mappings
say "unverified".

Status legend for pages: **ported** · **partial** (works, says what's missing) ·
**not ported** · **dropped** (owner decision).

---

> **Refresher note (2026-12-24 wave 2: 2a + 2b):** wave 2a (`3f9bafa`) wired the player
> model and rebuilt Library/Calendar; wave 2b (`213891c`, docs `3608cca`) rebuilt
> Discover/Anime and folded Sources into Settings; a follow-up (`0064bf7`) fixed the
> Settings scroll. **The rail is now 7 items** (Home, Calendar, Library, Movies, Anime,
> Downloads, Settings) — the standalone **Sources tab was removed in 2b** (Sources live
> inside Settings now). Highlights: **Player** — a dedicated `page == "player"` route with
> a `player_bar::control_strip` control bar + auto-hide, `player_ctrl::PlayerSessionGate`
> double-play guard, a ⚙ prefs panel over a second mpv IPC client, and a "Now playing"
> mini-pill on route change (live-verified: mute/speed/panscan/fullscreen/double-play/pill).
> **Library** — startup poster fill for titled rows, scrolling fixed, 8 s rotating
> showcase, the fake `RECENTLY IMPORTED` panel deleted. **Calendar** — 420 px grid,
> wheel-flips-month, **POPULAR-only** all-releases via the new core
> `releases::upcoming_popular_for_month` (the old `upcoming_for_month` stays), `+ Track`
> on untracked rows. **Discover** — rebuilt as the NEPU **catalog hub** (5 tabs +
> cycling Sort/Quality/Genre pills; the library listing + SOURCES pane removed). **Anime**
> — new `render_anime` with a rotating feature hero + catalog grid. **Settings** —
> scrollable, an 11-theme swatch picker, prefs-backed source priority, and a SOURCES card
> block (8 sources + domain override + ⟳ Autofetch). Gate: `cargo check --workspace
> --all-targets` **0 warnings**, `galahub-gpui` **315 passed**, `galahub-core` **509 passed
> / 4 ignored**. **Bucket counts are unchanged** (P 85 · H 7 · D 2 · N 202) — wave 2 added
> no new commands, only app-side wiring and one new core fn (`releases::upcoming_popular_for_month`)
> behind the existing `tmdb_upcoming` row (still `N`).
>
> **Refresher note (2026-12-24 wave 1):** a wave-1 commit set landed Home, themes,
> catalog/calendar/autofetch and the player model. **1) Home rebuilt (`7419ca8`):**
> the hero is now a **340 px cinematic slideshow** (up to **5** real picks with art,
> **6 s** auto-advance, chevrons + dots — **live-verified advancing**); Home opens at
> **scroll 0**; **PICKED FOR YOU** is **5 across in one row**; **CONTINUE WATCHING**
> is a single **arrow-paged** row (3 visible, episode pill parsed from text); a new
> **WATCHLIST** section (real `releases_watchlist` rows, arrow-paged, honest empty
> state) sits below Picks; the Home **DOWNLOADS** row was **removed**; Home tiles gain
> the hover **▶ / ⤓** overlay (⤓ = background download); the **TV rail tab was
> removed** — the GPUI rail is now **8 items** (Home, Calendar, Library, Movies, Anime,
> Sources, Downloads, Settings). **2) Themes (`0875165`):** 11 `ThemeId` palettes +
> a JSON prefs store + an ungated settings write path — **not wired to the Settings UI
> yet** (wave 2). **3) Catalog / Calendar / autofetch (`1527e66`):** core
> `nepu::catalog_tabs`/`catalog_filters`/`catalog_url`, `releases::upcoming_for_month`
> + `merge_upcoming`, and `domain_probe` — **not wired to the UI yet** (wave 2). **4)
> Player model (`e94689e`):** pure `webview::player_ctrl` + `player_bar::control_strip`
> /`prefs_rows` — **not wired to the pill yet** (wave 2a). **Bucket counts are
> unchanged** (P 85 · H 7 · D 2 · N 202) — these are new core fns behind existing
> commands, not new commands. Library / Calendar / player-control changes are
> **in progress, not yet verified.**
>
> **Refresher note (2026-12-24 closeout):** a closeout pass on `HEAD 6ea4593` moved
> three areas forward and flagged one pending. 1) **Catalog paging — done:** TV
> `/shows`, Anime `/anime` and Discover `/movies` are now real NEPU catalog
> browsers with **live paging** — each loads **20 rows** with a `next_page` and
> **Load more** appends **+20 → 40** under a req-id guard (`catalog.rs`; TV and
> Discover clicked live, Anime is the identical path not clicked live). The
> Movies/Discover tab added a **Library / NEPU catalog** toggle and its grid scroll
> bug is fixed (`items_start` removed). This **closes** the earlier "TV/Anime
> catalog browse pending" gap. 2) **movy.rs: `H` → verified live.** `movy_resolve`
> now resolves live via the new `resolve_probe` dev tool (`lane=miami 2160p`, 4
> sources, 1 subtitle, `Referer https://www.movy.sx/`); the fix dropped cross-origin
> `credentials` from `movy::INIT_JS` (wildcard ACAO rejects a credentialed fetch →
> `TypeError: Failed to fetch`). The app-side lane-host navigation was aligned to the probe
> (`prepare_movy_lane_host`, commit `c19d682`) — not yet exercised live in the app. The label stays `H` (host-wired) — **bucket counts are unchanged**
> (P 85 · H 7 · D 2 · N 202). 3) **Downloads:** the runner is **proven live end to
> end** (real yt-dlp, ≥1080p, no `--limit-rate`, ~3.3–3.7 MiB/s, 2.84 MB mkv on
> disk) and the GPUI page gained the **manual URL + quality + Start row**
> (`c19d682`; live: row renders, empty/invalid-URL honest hints) — a real valid-URL enqueue was not exercised live. Cinejoy's upstream oracle returns intermittent 502s.
>
> **Refresher note (2026-12-24 00:04):** a follow-up live pass on `HEAD 46caf53`
> moved two areas from "live-unverified" to **live-observed** and flagged one
> pending. 1) **Playback:** a **resolved stream now paints its picture** for NEPU
> (1080p) and Cinejoy — no longer audio-only; `player::PlayerSession::poll` polls
> mpv best-effort, `video_active` shows the child once loaded, and the child window
> is created `WS_VISIBLE`; the playing note labels the stream by title. 2) **Home /
> Posters:** posters **auto-fill at startup** (library `poster_cache` rows +
> recommendation poster URLs → `%APPDATA%/media-hub/posters/w342`, 11 files) and
> render on the Home spotlight (**clipped inside the rounded hero**), Picked-for-you,
> Library and Discover — no manual refresh; the **PICKED FOR YOU** row wraps with no
> nested horizontal scroll. 3) **TV / Anime catalog browse is pending** (an app
> worker is wiring NEPU catalog browse now) — both tabs today only filter the local
> `library_items`, so the TV/Anime rows stay *partial*. Cinejoy resolves live with
> intermittent upstream oracle 502s. The 7 `H` rows below remain 7 (**count
> unchanged**); NEPU/Cinejoy are now live-verified among them.
>
> **Refresher note (2026-12-23 23:20):** after a live pass and fix wave, three areas
> changed. 1) **Home:** the "SOURCE HUBS" tile row was **removed** and a
> **"Picked-for-you"** row added; posters now render automatically from the cache on
> Home/Library/Discover. 2) **Resolvers:** the WebView2 host is now **wired** into the
> shell — not the old hidden child but a **visible off-screen popup**
> (`webview.rs:WebviewHost::build_offscreen`, `WS_POPUP` at (-32000,-32000), background
> throttling disabled) carrying the source `INIT_JS` at document start — and resolve runs
> **non-blocking** (`resolver_host.rs:ResolverPump`, drained by a GPUI timer). 3)
> **Playback:** a resolved stream's `Referer`/`User-Agent` are now forwarded to mpv via
> `http-header-fields` (`shell.rs:play_path_with_headers`). The 7 `host-only` rows below
> are now **"host wired, live-unverified"** rather than "host missing"; bucket counts are
> unchanged. Live-verified that day: embedded mpv playback, the non-blocking resolve
> chain + per-source failure list, and a NEPU `Playable 1080p` resolve; a resolved
> stream still painted **audio only** that day (superseded 2026-12-24 — see top note).
>
> **Refresher note (2026-12-23 17:05):** the pages table rows for Sources and Downloads were updated after the M4b wave (sources_ui.rs / downloads_service.rs / downloads_ui.rs / resolver_host.rs). Command-matrix counts and the gaps list below are from the 16:26 audit and still treat those modules as not-yet where they were stubs; the 'not-yet' bucket is therefore a slight overcount.

## (a) User-facing pages / routes

Tauri rail (`src/components/Sidebar.tsx` `RAIL_PRIMARY`) is 8 items; the command
palette exposes ~24 `NavId`s. GPUI rail is **7** items (`shell.rs:NAV`); the **TV tab was removed in wave 1** and the **standalone Sources tab in wave 2b** (2026-12-24), so the rail is Home, Calendar, Library, Movies, Anime, Downloads, Settings (Sources now live inside Settings).

| Tauri page (route) | GPUI page | Status | Evidence (file:fn) |
|---|---|---|---|
| Home (`home`) | Home | ported (updated 2026-12-24 wave 1; unchanged in wave 2) | `shell.rs:render_home` (reads `db::top_recommendation`, `db::continue_watching`, `releases::watchlist_rows`, `system::system_snapshot`); **340 px cinematic slideshow hero** (up to 5 picks, 6 s auto-advance, chevrons + dots — live-verified advancing), opens at **scroll 0**; **SOURCE HUBS row removed**; **Picked-for-you** now **5 across in one row**; **Continue Watching** is a single **arrow-paged** row (episode pill parsed from text); new **WATCHLIST** section below Picks; **DOWNLOADS row removed**; hover **▶ / ⤓** overlay on tiles |
| Calendar (`calendar`) | Calendar | ported (updated 2026-12-24 wave 2a) | `shell.rs:render_calendar` + `releases.rs` — **420 px** month panel (44 px cells), compact grouped list; release rows render the **real poster** (`releases::release_poster_url`); the list **flips month on wheel** (bottom → next, top → prev); the all-releases list is **POPULAR-only** via the new core `releases::upcoming_popular_for_month` (TMDB discover, `sort_by=popularity.desc` + `vote_count.gte`; live Dec 2026 → 13 releases · 6 on watchlist) merged with the watchlist (`merge_upcoming`; the old `upcoming_for_month`/`parse_discover` stay); untracked rows offer **+ Track**; fetched off-thread (`cx.background_spawn`), cached per month |
| Library (`library`, incl. Playlists tab) | Library | partial (updated 2026-12-24 wave 2a) — wall/chips/showcase ported; **scrolling fixed** (bounded scroller); **8 s rotating showcase**; **startup poster fill** for titled rows (`ensure_library_posters`, no hub.db write; junk names keep "no poster yet"); the fake `RECENTLY IMPORTED` panel (`render_downloads_panel`) **removed**; **Playlists tab not ported** | `shell.rs:render_library`, `library.rs`; no `core::playlists` |
| Movies / Discover (`movies`) | Movies | partial (updated 2026-12-24 wave 2b) — **rebuilt as the NEPU catalog hub**: library listing + SOURCES pane **removed**; 5 tabs (Movies/Series/Cartoons/4K/3D via core `nepu::catalog_tabs`) + cycling Sort/Quality/Genre pills (core `nepu::catalog_filters`) + `✕ Clear filters` + `↻ Reload catalog`; URLs via `nepu::catalog_url` + `catalog_filters::CatalogSelection` through `resolver_host::nepu_browse` (req-id guard); **Load more** paging live (20 rows +20 → 40); a "CATALOG SOURCES" row (NEPU active; Movy/Cinejoy/TMDB popular **"no catalog API"** placeholders) | `shell.rs:render_discover`, `catalog_filters.rs`, `catalog.rs`, `resolver_host.rs`; old `render_discover_pane`/`render_discover_card`/`render_catalog_toggle`/`catalog_view` kept `#[allow(dead_code)]` |
| TV (`tv`) | TV | **rail tab removed** — no rail destination (removed wave 1, 2026-12-24); the catalog path (`/shows` browse + paging, 20 rows + Load more +20 → 40) is retained in code but reference-only (Discover/Anime are the live surfaces) | `shell.rs:render_tab_page(tv=true)`, `browse.rs`, `catalog.rs` |
| Anime (`anime`) | Anime | partial (updated 2026-12-24 wave 2b) — new `render_anime`: NEPU `/anime` catalog loads on open (`ensure_anime_catalog`); a **~300 px rotating feature hero** (top 5 real cards, 6 s, dots, ▶ PLAY, `FEATURED ANIME` title/meta) + the shared catalog grid (**Load more** + per-card ▶ PLAY); honest source note (only NEPU has a public anime catalog) | `shell.rs:render_anime`, `catalog::feature_slides`, `catalog.rs` |
| Sources / Discover tab strip (`sources`, plus `nepu`,`cinejoy`,`movy`,`twitch`,`iptv`,`pluto`,`archive`,`catalog`,`meta`,`hub`) | Sources + 8 source pages (`source-stremio`, `source-iptv`, `source-twitch`, `source-pluto`, `source-archive`, `source-nepu`, `source-movy`, `source-cinejoy`) | **ported** — but the standalone Sources **rail tab was removed in wave 2b**; the real source cards + per-source pages now live in a **SOURCES card block inside Settings** (`Open →` detail, `Back` → Settings), over hub.db/arbitration data; interactive WebView2 resolvers wired (**visible off-screen host + `INIT_JS`, non-blocking pump; live-verified 2026-12-23**); catalog/meta/sub pages not ported | `sources_ui.rs`; `shell.rs:render_settings` (Sources card) / `render_source_page`; `resolver_host.rs`; `webview.rs:WebviewHost::build_offscreen` |
| Downloads (`downloads`) | Downloads | **ported (updated 2026-12-24 closeout)**: DownloadsService (lazy spawn, 500 ms poll) + QueueView sections and real controls; honest yt-dlp-missing panel; **runner proven live end to end (real yt-dlp, ≥1080p, no `--limit-rate`, ~3.3–3.7 MiB/s, 2.84 MB mkv on disk)**, page shows honest empty state + real yt-dlp argv; **manual URL + quality + Start entry row added (`c19d682`; live-rendered, honest hints; valid-URL enqueue not exercised live)**; Library/Home hover **⤓** download enqueue (Discover is catalog-only since wave 2b) | `downloads_service.rs`; `downloads_ui.rs`; `shell.rs` Downloads tab |
| Settings (`settings`, incl. Plugins tab) | Settings | partial (updated 2026-12-24 wave 2b) — read-only cards, gated writes, poster cache; **scrollable** (scroll fix `0064bf7`); **11-theme swatch picker** (`settings::save_theme` + `theme::set_active`, applied at startup from `Prefs`); **source priority via the GPUI prefs** (`save_source_priority` + `source_priority_pref`, no hub.db gate banner on this control); a **SOURCES card block** (8 sources, `Open →` detail page, domain override + ⟳ **Autofetch** via `domain_probe::autofetch_domains`); **Plugins tab not ported** | `shell.rs:render_settings`, `settings.rs`, `prefs.rs`, `theme.rs` |
| Search (`search`) | — (top-strip field) | partial — library-only search via `db::list_library_page`; no dedicated page | `shell.rs:render_top_strip` |
| Video Player (overlay `Player.tsx`) | Player page + control bar + mpv child window | partial (updated 2026-12-24 wave 2a) — dedicated `page == "player"` route (`GALA HUB / NOW PLAYING`); bottom control bar (`player_bar::control_strip`, 10 buttons) + auto-hide; `player_ctrl::PlayerSessionGate` double-play guard; ⚙ prefs panel (`player_bar::prefs_rows`) over a second mpv IPC client; "Now playing" mini-pill on route change; embedded **picture** live-verified for local files and resolved streams (NEPU 1080p, Cinejoy); resolved-stream header forwarding (`http-header-fields`); **PiP wired but not screenshot-verified; 3D / Ambient / Split not** | `shell.rs:render_player_pill`/`goto_page`, `webview::player_ctrl`, `player_bar.rs`, `player.rs`, `mpv_window.rs` |
| Stats (`hub` → WatchStats / ReleaseWatcher) | — | not ported | no GPUI page; `releases.rs` covers calendar only |
| Torrents (`torrents`) | — | not ported (torrent engine absent, see gaps) | `torrent.rs` Tauri-only |
| Misc / Launcher (`launcher` → Clipboard/Notes/Tasks/RSS) | — | not ported | `launcher.rs`, `rss_watch.rs` Tauri-only |
| Keyboard shortcuts (`shortcuts`) | — | not ported | Tauri-only |
| Plugins (Settings tab) | — | not ported | Tauri-only |
| **Live TV / EPG (G4 concept)** | — | **dropped** — owner: no live-TV tab in the rail | `docs/design/UI-DECISIONS.md`; `shell.rs:113 NAV` has no live item |

Notes: many Tauri "pages" are in-page tab strips (Discover hosts 10 source tabs;
Launch is 4 tabs). GPUI now surfaces the sources as a **SOURCES card block inside
Settings** (the standalone rail tab was removed in wave 2b), with real per-source
sub-pages, not a placeholder; Discover itself is the NEPU catalog hub.

---

## (b) Commands matrix — every `#[tauri::command]`

**Totals: 296 commands across 46 modules.** Buckets:
**ported-as-core-fn 85** · **host-only/webview 7** · **dropped-intentionally 2** ·
**not-yet 202**.

Legend: `P` = ported (a `galahub-core`/app fn with equivalent behaviour exists),
`H` = host-wired but live-unverified (core logic ported and the WebView2 host is now
built into the shell — visible off-screen popup + `INIT_JS`, non-blocking pump — but the
live resolution is not yet confirmed for every source), `D` = dropped intentionally,
`N` = not-yet (no core fn yet).
As of 2026-12-24 **NEPU (6) and Movy (1)** among the `H` rows are now **live-verified**
(NEPU: resolve + picture paint; Movy: `resolve_probe` → `lane=miami 2160p`);
**Cinejoy** is live-verified too but is a `P` row, not `H`. The `H` bucket is still
counted as 7 — **bucket counts unchanged** (the `H` → verified move changes no count,
only the confidence note).
All `P` mappings are to functions verified present in `crates/core/src/<mod>.rs`
or `crates/app/src/`.

### adblock.rs (1) — N 1
- adblock_stats → N (WebView2 blocker stats; core has `adblock::{is_ad_url,ad_url_marker}` only)

### ambient.rs (1) — N 1
- set_ambient → N (native backdrop effect; player pill says "later MP item")

### anilist.rs (3) — N 3
- anilist_popular, anilist_search, anilist_trending → N (no `core::anilist`; `organize::parse_anilist_best` only)

### anime4k.rs (4) — N 4
- anime4k_get, anime4k_modes, anime4k_set, anime4k_status → N (mpv shader filters)

### archiveorg.rs (3) — P 3
- archiveorg_search → `core::archiveorg::archiveorg_search`
- archiveorg_resolve → `core::archiveorg::archiveorg_resolve`
- archiveorg_play → `core::archiveorg::archiveorg_play`

### autodl.rs (7) — P 6, N 1
- autodl_get → `core::autodl::config` + app AUTO-DOWNLOAD card (P)
- autodl_list → `core::autodl::list_all` + journal view (P)
- autodl_set → `core::autodl::set_config` (gated) (P)
- autodl_delete → `core::autodl::delete_item` (gated; `is_deletable_path` guard) (P)
- autodl_sweep → `core::autodl::sweep_core` (gated) (P)
- autodl_top_picks → `core::autodl` journal/CRUD + app action; enqueues stored direct-URL picks, NEPU picks reported honestly (P, resolver download path not wired)
- autodl_download_episode → N (needs the live NEPU resolver download path)

### cinejoy.rs (4) — P 2, N 2
- cinejoy_lanes → `core::cinejoy::fetch_lanes` (P)
- cinejoy_resolve → `core::cinejoy::resolve_query` (P)
- cinejoy_play → N (needs live player + library upsert; app wiring W2-D)
- cinejoy_download → N (downloads queue app wiring; W2-C)
- Note (2026-12-24): Cinejoy **resolves live** via the shell resolver and its stream **paints**; the upstream oracle returns **intermittent HTTP 502s**. Counts unchanged.

### clips.rs (11) — N 11
- clip_current_source, clip_delete, clip_jobs, clip_list, clip_reveal, clip_start, clips_dir_path, open_clips_folder, open_screenshots_folder, screenshot, screenshots_dir_path → N (clip recorder not ported)

### connectors.rs (11) — N 11
- connect_jellyfin, connect_plex, disconnect_media_server, jellyfin_browse, jellyfin_item, jellyfin_recent, jellyfin_status, media_servers_status, plex_browse, plex_play, plex_status → N (Jellyfin/Plex connectors absent)

### csvimport.rs (3) — N 3
- csv_import_apply, csv_import_preview, csv_pick_file → N

### discordrpc.rs (2) — D 2
- discord_get, discord_set → D (Discord rich presence not planned)

### franchise.rs (4) — N 4
- franchise_group, franchise_list, franchise_sort_llm, franchise_status → N

### introdb.rs (2) — N 2
- skip_get, skip_set → N (skip-intro DB; mpv side not ported)

### iptv.rs (15) — P 11, N 4
- iptv_load_url, iptv_load_file, iptv_sources, iptv_groups, iptv_list_channels, iptv_play, iptv_remove_source, iptv_toggle_fav_channel, iptv_toggle_fav_group, iptv_fav_groups, iptv_fav_channels → `core::iptv::*` same names (P)
- iptv_record_cancel, iptv_record_schedule, iptv_recordings_list, iptv_recording_now → N (recorder not ported, per SRC5)

### launcher.rs (15) — N 15
- clipboard_clear, clipboard_delete, clipboard_list, clipboard_paused, clipboard_set_paused, extract_urls, note_create, note_delete, note_get, note_update, notes_list, task_add, task_delete, task_set_done, tasks_list → N (launcher/notes/tasks/clipboard hub absent)

### lib.rs (70) — P 34, N 36
- db_continue_watching → `core::db::continue_watching` · db_list_history → `core::db::list_history` · db_list_library → `core::db::list_library` · db_path → `core::paths::default_db_path` · db_record_progress → `core::writes::history_upsert` · db_set_favourite → `core::writes::favourite_set` (P)
- get_system_stats → `core::system::system_snapshot` (P)
- play_file → `core::player::PlayerSession::load` · toggle_pause → `::toggle_pause` · seek → `::seek_by` · seek_seconds → `::seek_to` · set_volume → `::set_volume` · get_playback_state → `::poll` (P)
- set_fullscreen → app `window.toggle_fullscreen` (in player pill) (P)
- set_video_area_rect → `core::mpv_window::video_rect` · set_video_rect → `core::mpv_window::MpvWindow::set_rect` (P)
- download_open_file → `core::downloads_runner::open_file_command` · download_pause/resume/retry/prioritize → `core::downloads_runner::DownloadQueue::{pause,resume,retry,prioritize}` · start_download → `DownloadQueue::enqueue` · cancel_download → `DownloadQueue::cancel` · list_downloads → `DownloadQueue::jobs` · downloads_pause_all → `DownloadQueue::set_paused_all` · downloads_paused_all → `DownloadQueue::paused_all` (P)
- download_qualities → `core::downloads::{QUALITIES,normalize_quality}` · download_cleanup_now → `core::downloads::cleanup_candidates` · download_auto_cleanup_get/set → `core::downloads` SETTING_AUTO_CLEANUP · download_concurrent_fragments_get/set → `core::downloads::validate_concurrent_fragments` · download_concurrent_jobs_get/set → `core::downloads::validate_concurrent_jobs` (P)
- N: chapter_step, db_cap_usage, db_delete_library_item, db_find_duplicates (`db::find_duplicate_groups` is private, not ported), db_get_resume, db_list_favourites, db_prune_library, db_upsert_library_item, download_notify_get/set, downloads_dir, get_fill_mode/get_fill_status/set_fill_mode, get_media_info, get_split_mode/set_split_mode, hdr_get/hdr_set, mpv_stream_stats, nepu_ep_progress_list/nepu_ep_progress_record, open_downloads_folder, open_file_dialog, pick_folder, play_url, select_audio_track, select_subtitle_track, set_ab_loop, set_now_playing_item, set_speed, set_video_active, stop, stream_buffer_get/set, toggle_pip

### llm.rs (4) — N 4
- llm_chat, llm_model, llm_set_key, llm_test_key → N (no `core::llm`)

### mediakeys.rs (2) — N 2
- mediakeys_get, mediakeys_set → N

### movy.rs (3) — H 1, N 2
- movy_resolve → **H — verified live 2026-12-24** (`core::movy::resolve_title`/`resolve_episode` ported; host **wired** — off-screen visible WebView2 + `movy::INIT_JS`; needs a numeric TMDB id, now looked up via `tmdb_api_key` — SRC3). **Live-verified via the `resolve_probe` dev tool:** `lane=miami quality=2160p`, 4 sources, 1 subtitle, `Referer https://www.movy.sx/`. Fix: the Movy `INIT_JS` page fetch dropped cross-origin `credentials` (wildcard `Access-Control-Allow-Origin: *` rejects a credentialed request → `TypeError: Failed to fetch`). App-side lane-host navigation aligned to the probe in `c19d682` (not yet confirmed live in the app). Label stays `H` — **bucket count unchanged**.
- movy_play, movy_download → N (host + player/downloads wiring; W2-D/W2-C)

### mpv.rs (4) — P 4
- media_prefs_get → `core::mpv_ipc::media_prefs_from_settings` · media_prefs_set → `apply_media_prefs` · sub_delay_get → `MpvIpc::sub_delay` · sub_delay_set → `MpvIpc::set_sub_delay` (P)
- **Updated 2026-12-24 wave 2a (`3f9bafa`):** `webview::player_ctrl` (`PlayerSessionGate` double-play guard, `WindowMode` Windowed/Fit/Fill/Pip, `PlayerView::video_rect`, `PlayerPrefs` volume/mute/speed/subs, `PlayerLocationState` Hidden/OnPage/MiniPill, controls auto-hide) + `player_bar::control_strip`/`prefs_rows` are now **wired into the player page** (control bar, ⚙ prefs panel over a second mpv IPC client, mini-pill, fullscreen; live-verified). Counts unchanged.

### nepu.rs (11) — H 6, P 2, N 3
- nepu_browse → H (`core::nepu::browse_with`) · nepu_search → H (`search_with`) · nepu_filter → H (`filter_with`) · nepu_resolve → H (`resolve_with`) · nepu_play → H · nepu_play_episode → H (host **wired** + **live-verified 2026-12-24**: off-screen visible WebView2 + `INIT_JS`, non-blocking; resolves **Playable 1080p** and the picture paints; the Cloudflare challenge still does not always clear)
- nepu_domain_status → `core::nepu::DomainManager::build_status` · nepu_set_domain → `DomainManager::set_domain` (P)
- **Paging (2026-12-24 closeout):** `nepu_browse` now pages live — TV `/shows`, Anime `/anime`, Discover `/movies` each load 20 rows with a `next_page`; **Load more** appends +20 → 40 under a req-id guard (`catalog.rs`). NEPU **series→episode descent** live-verified via `resolve_probe` (series "Twenty Twenty Six" → S1E1 manifest, 145448 bytes).
- **Updated 2026-12-24:** core `nepu::catalog_tabs` (Movies `/movies`, Series `/shows`, Cartoons cat 3, 4K cat 31, 3D cat 32 — all live-probed 20 rows) + `catalog_filters` (Sort/Quality/Genre only) + `catalog_url`/`build_filter_json`, and core `domain_probe` (`suggest_domains`/`probe_domain`/`autofetch_domains`; live: NEPU suggestion `['nepu.us']`). **Now wired to the UI (wave 2b):** Discover is the NEPU catalog hub (5 tabs + cycling filters via app `catalog_filters.rs`), Anime has its own catalog + feature hero, and the Settings SOURCES card offers the ⟳ **Autofetch** button. Counts unchanged.
- nepu_autoplay_get, nepu_autoplay_set, nepu_download → N

### organize.rs (4) — P 4
- propose_renames → `core::organize::propose_renames_with` · apply_renames → `apply_renames` · organize_journal_list → `organize_journal_list` · organize_revert → `organize_revert` (P)

### palette.rs (2) — N 2
- hotkey_status, show_window → N (command palette / window mgmt)

### playlists.rs (10) — N 10
- add_to_playlist, create_playlist, delete_playlist, export_playlist, import_playlist, list_playlist_items, list_playlists, move_playlist_item, play_playlist, remove_from_playlist → N (no `core::playlists`)

### plutotv.rs (2) — P 2
- pluto_channels → `core::plutotv::pluto_channels` · pluto_resolve → `core::plutotv::pluto_resolve`

### posters.rs (5) — P 5
- poster_cache_lookup → `core::posters::PosterStore::poster_cache_lookup` · poster_fetch → `::poster_fetch` · backdrop_cache_lookup → `::backdrop_cache_lookup` · backdrop_fetch → `::backdrop_fetch` · export_nfo → `core::posters::export_nfo`
- Auto-fill (2026-12-24): at startup the app fetches the library's `poster_cache` rows + recommendation poster URLs into `%APPDATA%/media-hub/posters/w342` (11 files present), and Home/Library/Discover then render from the cache with no manual prefetch.

### recommender.rs (5) — N 5
- recommendation_clear_dismissals, recommendation_dismiss, recommendation_status, recommendations_list, recommendations_refresh → N (`core::db::top_recommendation` reads the table only)

### releases.rs (15) — P 2, N 13
- watchlist_list → `core::db::watchlist_rows` · watchlist_toggle → `core::writes::watchlist_toggle` (P)
- get_game_releases, igdb_set_creds, igdb_test_creds, release_check_hearted, releases_notify_test, releases_status, tmdb_search, tmdb_set_key, tmdb_test_key, tmdb_test_saved_key, tmdb_upcoming, watchlist_check_notifications, watchlist_set_notify → N
- **Updated 2026-12-24 wave 2a:** core `releases::upcoming_for_month` (TMDB discover movie+tv; live **200 rows Dec 2026**) + app `releases::merge_upcoming` (dedupe, tracked flag, TBA tail) landed earlier; **wave 2a added** core `releases::upcoming_popular_for_month` (POPULAR-only: `sort_by=popularity.desc` + `vote_count.gte`, capped movie 30 / tv 20) which now **backs the Calendar's all-releases list** (fetched off-thread, cached per month), merged with the watchlist via `merge_upcoming`; `releases::group`/`merge_upcoming` now sort **tracked before untracked** within a day. Counts unchanged (`tmdb_upcoming` stays N).

### rss_watch.rs (9) — N 9
- rss_download_item, rss_feed_add, rss_feed_remove, rss_feed_set_auto_download, rss_feed_set_enabled, rss_feeds_list, rss_items_list, rss_poll_now, rss_status → N

### scrob.rs (3) — N 3
- scrob_get, scrob_set, scrob_test → N (last.fm scrobbling)

### sponsorblock.rs (4) — N 4
- sb_dearrow_title, sb_get, sb_segments, sb_set → N (`downloads_glue::sponsorblock_flags` ported for downloads only; mpv/proxy side not)

### stats.rs (1) — N 1
- get_watch_stats → N

### stereo.rs (2) — N 2
- get_stereo3d, set_stereo3d → N

### stremio.rs (6) — P 6
- stremio_addons_get → `core::stremio::addons_get` · stremio_addons_set → `addons_set` · stremio_addons_disabled_get/set → `addons_disabled_get/set` · stremio_addon_set_enabled → `addon_set_enabled` · stremio_streams → `streams`

### stremio_catalog.rs (3) — N 3
- stremio_catalog_page, stremio_catalogs, stremio_search → N (catalog not ported)

### stremio_meta.rs (2) — N 2
- stremio_enrich_library_item, stremio_meta → N

### stremio_player.rs (3) — N 3
- stremio_player_addon_set_enabled, stremio_player_get, stremio_player_set → N

### stremio_subs.rs (2) — N 2
- stremio_subtitle_load, stremio_subtitles → N

### stremio_torrent.rs (1) — N 1
- stremio_play_torrent → N (torrent/debrid not integrated; `core::stremio::NOTE_TORRENT`)

### subtitles.rs (5) — P 3, N 2
- subtitle_fetch → `core::subtitles::fetch_subtitle` · subtitle_settings_get → `get_settings` · subtitle_settings_set → `settings_set` (P)
- subtitle_state, subtitle_toggle → N (mpv-side deferred to MP3)

### theme.rs (2) — N 2
- theme_get, theme_set → N — **but core now carries 11 `ThemeId` palettes + a JSON prefs store + an ungated `save_theme` write path**; **wired in the Settings UI (wave 2b): an 11-swatch picker** (`settings::save_theme` + `theme::set_active`, applied at startup) (label stays N — **bucket count unchanged**; GPUI previously fixed navy — `settings::UNPORTED_THEMES`)

### tmdbrec.rs (2) — N 2
- tmdb_rec_list, tmdb_rec_seeds → N

### torrent.rs (8) — N 8
- torrent_add, torrent_list, torrent_pause, torrent_play_file, torrent_remove, torrent_resume, torrent_stream_files, torrent_stream_port → N (torrent engine not ported)

### trakt.rs (8) — N 8
- trakt_connect_poll, trakt_connect_start, trakt_disconnect, trakt_open_url, trakt_scrobble, trakt_scrobble_get, trakt_scrobble_set, trakt_status → N (no `core::trakt`)

### twitch.rs (9) — P 7, N 2
- twitch_resolve → `core::twitch::twitch_resolve` · twitch_top_streams → `twitch_top_streams` · twitch_add_favorite → `twitch_add_favorite` · twitch_list_favorites → `twitch_list_favorites` · twitch_remove_favorite → `twitch_remove_favorite` · twitch_shorts_resolve → `twitch_shorts_resolve` · twitch_ad_probe → `core::twitch::AdProbe::analyze` (P)
- twitch_play, twitch_shorts_play → N (yt-dlp shell wiring)

### watchproviders.rs (3) — N 3
- watch_providers, watch_providers_set_country, watch_providers_settings → N

---

## (c) Honest gaps (derived from code, not aspirational)

- **Vendor binaries.** `paths.rs` drops the source's `vendor/mpv` / `tools/yt-dlp.exe`
  existence checks; `player_bar::mpv_exe_path` + `missing_mpv_note` handle a missing
  `mpv.exe` honestly; `poster_store::ffmpeg_bin`/`extract_frame` expect `ffmpeg`. As of
  2026-12-23 the binaries (`mpv.exe` v0.42.0 + `d3dcompiler_43.dll`, `yt-dlp.exe`,
  `ffmpeg.exe`, `ffprobe.exe`) are present locally under `vendor/mpv/` and `tools/` but
  **gitignored** — playback, local-art extraction and downloads run here; a fresh clone
  without them reports "not found" honestly.
- **WebView2 resolver host — now wired.** `crates/app/src/webview.rs` (wry 0.58) is
  built into `shell.rs`: three **visible off-screen** popup hosts
  (`WebviewHost::build_offscreen`, `WS_POPUP` at (-32000,-32000), background throttling
  disabled) carry the source `INIT_JS`, and resolve is **non-blocking**
  (`resolver_host.rs:ResolverPump`, GPUI-timer drained). The 7 `H` commands above are
  now host-wired, live-unverified. **Remaining:** NEPU's Cloudflare challenge does not
  always clear, and Cinejoy's upstream oracle returns intermittent HTTP 502s; mpv header
  forwarding (`http-header-fields`) landed, so guarded streams get `Referer`/`User-Agent`.
  **Updated 2026-12-24:** NEPU and Cinejoy resolve **live** and a resolved stream now
  **paints its picture** (audio **and** video; `PlayerSession::poll` best-effort,
  `video_active` shows a `WS_VISIBLE` child on load) — the earlier "audio only" gap is
  closed.
- **Wave-1 code is now wired to the UI (wave 2, 2026-12-24).** The four items below
  landed in core in wave 1 and are **now reachable** in wave 2:
  - **Themes:** 11 `ThemeId` palettes (contrast-tested) + a JSON prefs store
    (`%APPDATA%/media-hub/gpui-prefs.json`) + an ungated `save_source_priority` /
    `save_theme` / `save_source_domain`; the **Settings APPEARANCE 11-swatch picker** is
    live (wave 2b) and the choice persists across launches.
  - **Catalog / Calendar / autofetch:** `nepu::catalog_tabs` + `catalog_filters` +
    `catalog_url` now back the **Discover NEPU catalog hub** (5 tabs + filters) and the
    **Anime** catalog; `releases::upcoming_popular_for_month` backs the **Calendar**
    all-releases list; the **Sources→Settings** move + **⟳ Autofetch** button are live
    (wave 2b). `upcoming_for_month`/`merge_upcoming` remain.
  - **Player model:** `webview::player_ctrl` + `player_bar::control_strip`/`prefs_rows`
    are wired into the **player page** (control bar, ⚙ prefs, mini-pill; wave 2a,
    live-verified).
  - **Anime section + Settings rebuild** (scrollable, priority selection, theme picker)
    are built and live (wave 2b).
  - **Not done:** applying the domain override to the **Movy/Cinejoy resolver** (needs a
    `resolver_host`/core change — NEPU catalog URLs are rewritten by `apply_nepu_domain`
    only), and the **Autofetch** button was not clicked live.
- **Discover / Anime catalog browse — done (wave 2b).** Discover is the NEPU catalog
  hub (5 tabs + filters); Anime has its own `/anime` catalog + feature hero; `/shows`,
  `/anime`, `/movies` each load 20 rows with a live `next_page` and **Load more**
  appends +20 → 40 under a req-id guard. TV is no longer a rail destination (its
  catalog path is retained in code, reference-only). The earlier "catalog browse
  pending" gap is **closed**.
- **`crates/probe` (bin `resolve_probe`) is a dev tool, not a shipped feature.**
  Modes `movy | series | diag | all`; drives the real off-screen WebView2 host to
  live-exercise the Movy resolve and NEPU series→episode descent. Not run by
  `cargo test`.
- **Torrent engine.** `torrent.rs` and `stremio_torrent.rs` are Tauri-only; no core
  port. Stremio's torrent streams carry the honest note "needs a debrid service (not
  integrated)". 9 commands not ported.
- **IPTV recorder.** 4 recorder commands not ported (SRC5 note; no core recorder API exists, so the IPTV tab omits scheduled recording honestly).
- **Discord RPC.** 2 commands dropped intentionally (no core module planned).
- **Tray / media keys.** `mediakeys.rs` (2) not ported; no tray icon in the GPUI shell.
- **Command palette / hotkeys / window-show.** `palette.rs` (2) not ported.
- **Scrobble (last.fm) + Trakt.** 3 + 8 commands not ported (no core module).
- ~~**Playlists.**~~ **Ported (2026-12-26):** `crates/core/src/playlists.rs` (10 reference commands; writes gated) + Library page **Library | Playlists** sub-tab (`playlists_ui.rs`, two-pane UI: create/import/add/remove/reorder/play/export/delete). Rename exists in core but has no UI affordance (same as the reference).
- ~~**Recommender.**~~ **Ported (2026-12-26):** `crates/core/src/recommender.rs` (LLM = llama-server probe else OpenRouter with hub.db `openrouter_api_key`; TMDB grounding; max 12 stored / 5 shown; dismissals). Home has REFRESH, per-pick "Not interested", "Restore dismissed (N)", a status line, and a local-only idle auto-refresh (`refresh_local`, 30 min idle + 6 h spacing). The Tauri idle thread's OpenRouter fallback is intentionally not auto-run (no surprise spend).
- ~~**Downloads queue UI.**~~ **Ported (M4b):** `downloads_ui.rs` (QueueView view-model) +
  `downloads_service.rs` (DownloadsService facade) + the Downloads tab in `shell.rs`
  (lazy spawn, 500 ms poll, real pause/resume/cancel/retry/prioritize, honest
  yt-dlp-missing panel); Discover hover download enqueues direct-URL rows. Home's
  DOWNLOADS card reads the real queue snapshot. **Updated 2026-12-24 closeout:** the
  runner is **proven live end to end** (real yt-dlp, ≥1080p, no `--limit-rate`,
  ~3.3–3.7 MiB/s, 2.84 MB mkv on disk), but the GPUI page has **no manual URL +
  quality + Start row** yet (a worker is adding it this round). **Auto-download
  (`autodl`) ported** (2026-12-26): `core::autodl` owns the separate hub.db
  `auto_downloads` journal + the `autodl_enabled`/`autodl_cap_gb` settings, the
  pure policy (`is_deletable_path`/`eviction_plan`/`is_watched_finished`/
  `canon_title`/`pick_state`) and gated writes; the GPUI Downloads + Settings
  pages show the real journal with enable/cap/cleanup/delete. **Leftover:** the
  live NEPU *download* path (resolve a pick/episode to an inline manifest and
  enqueue) is not wired — `autodl_top_picks` enqueues stored direct-URL picks
  and reports NEPU picks honestly; `autodl_download_episode` is not ported.
- **Stremio catalog/meta/player/subs.** 9 commands not ported (only addon list +
  streams are).
- **Clip recorder + screenshot.** 11 commands not ported.
- **Library scan.** No post-scan hook site exists in the GPUI app (noted in U8d), so
  local-art/organize hooks have nowhere to attach yet.
- **Notifier / OS toast.** `downloads_glue` ports the no-spam rules but there is no
  OS-toast surface (Tauri used the plugin).

---

## (d) Methodology

- **Command counts.** `grep -rn "#\[tauri::command\]" E:/MediaHub/src-tauri/src` →
  **303 matches in 47 files**. 7 of those are prose mentions inside `db.rs` module
  docs (`//!`), and `db.rs` contains **0 real command attributes** (its
  `classify_missing` / `map_episode_progress` are private helpers). Real command
  attributes = **296**, in **46 module files** — verified by a script that skips
  commented `#[tauri::command]` lines and reads the following `fn` name.
- **GPUI side.** `galahub-core` public API enumerated with
  `grep -nE "pub (async )?fn|pub const|pub struct|pub enum|pub trait" crates/core/src/*.rs`;
  app views with the same over `crates/app/src/*.rs`. A command is marked `P` only
  when a named core/app function with equivalent behaviour is present; otherwise it
  is `N` (or `H` when the core fn exists but needs the un-wired WebView2 host).
- **Line counts** (as of this audit): `galahub-core` 25,354 lines over 25 modules;
  `galahub-gpui` 8,102 lines over 15 files (`shell.rs` 4,245); Tauri Rust
  `src-tauri/src` 47,636 lines over 51 `.rs` files; React `src` + `src/components`
  23,339 lines over 113 components.
- **Cross-checks.** Status wording matches `AUTOLOOP.md` queue ticks and
  `docs/PORT-PLAN.md`. Page routes from `src/components/Sidebar.tsx` (`NAV_ITEMS`,
  `RAIL_PRIMARY`) and `src/App.tsx` (`render_main` page switch); GPUI routes from
  `crates/app/src/shell.rs` (`NAV`, `render_main`).
- **Caveat.** `P` mappings are name/behaviour matches against the *existing* core
  inventory; where the Tauri command bundles GUI glue (events, `AppHandle`) the core
  fn is the pure half only, and the UI wiring may still be pending (see the "partial"
  pages and W2 wave). Such rows are marked `P` for the logic but the page status
  reflects the missing wiring. No row is marked ported on the strength of a plan.


---

## Update 2026-12-26 — Linux parity wave (Discover tabs / NEPU / Playlists / RSS / autodl)

Landed on master after the 12-23 audit (all with unit tests; `galahub-core` 604+ pass, `galahub-gpui` 368+ pass):

- **Linux resolver** — CDP-driven headed-offscreen Chromium host (`webview_linux.rs`); NEPU + full Cinejoy→Movy→NEPU resolve live-verified (`crates/app/src/shell.rs` ignored live tests).
- **Discover** — 4-tab strip **NEPU · TWITCH · IPTV · HUB**.
  - TWITCH: real top streams (public GQL), channel play via yt-dlp headers, favourites, COMMERCIAL BREAKS ad-probe (honest unverified heuristic) + SHORTS.
  - IPTV: playlist URL/file load, groups/channels/search, favourites, play with header fields; scheduled recording not ported (no core recorder).
  - HUB: STATS (real `watch_stats` from hub.db) + RELEASES (TMDB upcoming with `tmdb_api_key`, tracked hearts, "Run now" NEPU release watcher writing `nepu-release` picks).
- **NEPU catalog** — search box + results wall (`CatSlot::Search`), title detail (movie streams / series season+episode play).
- **Home** — recommender live (see above).
- **Library** — Playlists tab.
- **Calendar** — `⌁ Watchlist RSS` button → RSS Watch page (`crates/core/src/rss_watch.rs`, `rss_ui.rs`; feed add/poll/remove/toggle gated; title-matched against tracked releases; background 20-min poller + torrent dispatch not ported).
- **Auto-download (`autodl`)** — `crates/core/src/autodl.rs` (hub.db `auto_downloads` journal, enable/cap settings, pure eviction/pick policy, gated writes) + Downloads/Settings `render_autodl_card` (journal rows, enable, cap presets, Clean up now, per-row Delete, Download top 5 picks now) + Home PICKED FOR YOU "SAVED" badge. Honest leftovers: live NEPU resolve→download episode path and `autodl_download_episode` not wired (only picks carrying a direct-URL `play_url` enqueue).
- **Linux system** — real `statvfs` free-space probe (`system::free_bytes_for`), so the download disk-space guard is live on Linux.

Still not ported (tracked above): torrent engine, IPTV recorder, Discord RPC, tray/media keys, command palette/hotkeys, Trakt/scrobble, Stremio catalog/meta, watch providers, RSS background poller + torrent dispatch, Tauri idle OpenRouter fallback.
