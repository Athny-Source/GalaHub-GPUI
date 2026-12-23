# GalaHub-GPUI — manual test checklist

**What this covers:** the GPUI port at `D:/GalaHub-GPUI` (crates/app = `galahub-gpui`
shell, crates/core = `galahub-core`), mapped from the Tauri original's checklist
(`E:/MediaHub/docs/MANUAL-TEST-CHECKLIST.md`). It is the instrument to turn code
reading into observed behaviour.

- **Verified on:** **unverified — no click-through yet.** Every item below was
  written from reading the GPUI source and its unit tests; **nothing has been
  driven in the running window.** Default status is *untested*. Tick a line only
  when you have actually seen it, and paste the real on-screen text on failure.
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
- **Not vendored yet:** `vendor/mpv/mpv.exe`, `yt-dlp` and `ffmpeg` are **not** in
  the repo. Playback and downloads therefore report honestly "not found" — that is
  the expected result today, not a bug.

Each line reads *action → expected visible result*.

## 1. Launch & shell

- [ ] Launch `cargo run -p galahub-gpui`. → The window opens navy (deep `#0a0e17` bg, gold `#f5b942` accent), title "GalaHub", no white flash, no panic. (wired: `theme.rs:Theme::navy`, `main.rs`)
- [ ] Confirm the left rail shows 9 icon-only destinations in order Home, Calendar, Library, Movies, TV, Anime, Sources, Downloads, Settings — and **no** Live TV tab. (wired: `shell.rs:NAV`)
- [ ] Click each rail icon; the active icon sits in a gold square. → The page area swaps and the top-strip tag re-renders. (wired: `shell.rs:render_rail`)
- [ ] Read the top strip. → Left reads `GALA HUB / <TAB>` (e.g. `GALA HUB / MOVIES`); right is a search field reading "Search your library…". (wired: `shell.rs:render_top_strip`)
- [ ] Click the search field, type a title fragment. → The Library/chip walls re-query the real hub.db live; click again and press Esc → the field clears. (wired: `shell.rs:on_search_key` → `db::list_library_page`)
- [ ] Open the window when `%APPDATA%/media-hub/hub.db` is missing/renamed. → Each page shows the explicit "Could not read hub.db" card with the real error and the path — never a blank panel. (wired: `shell.rs:render_library` error arm)
- [ ] (Optional) Run `cargo run -p galahub-gpui -- --probe 5`. → The shell opens, logs `[video-probe] child hwnd=… rect=…` (or an honest `host failed`), and quits after 5 s. (wired: `shell.rs:probe_secs_from_args`, `sync_video_host`)

## 2. Home

- [ ] Open Home. → A "LIBRARY SPOTLIGHT" hero shows the real top `recommendations` row (title, source tag, picked date, reason) or an honest empty card. (wired: `shell.rs:render_home` → `db::top_recommendation`)
- [ ] Check the hero art. → A warm navy→gold gradient (or the real backdrop when U8 has one); the footnote says the gradient stands in until artwork arrives — no fake image. (wired: `shell.rs:render_showcase`, `art::backdrop_for`)
- [ ] Look at "SOURCE HUBS". → Six tiles (NEPU, Cinejoy, Movy, IPTV, Twitch, Pluto TV) each with glyph + note; clicking any opens the Sources page. (wired: `home.rs:SOURCE_TILES`)
- [ ] Look at "CONTINUE WATCHING". → Real unfinished `watch_history` rows with a progress bar/percent, or the honest "Nothing in progress" card. Play button starts playback. (wired: `shell.rs:render_home` → `db::continue_watching`, `play_path`)
- [ ] Read the footer. → A live CPU/RAM line from Win32 counters (or an honest unavailable label). (wired: `home::cpu_ram_line`)

## 3. Calendar

- [ ] Open Calendar. → Left month panel (M–S header, 30 px day cells) + right release list grouped by day, both from real `releases_watchlist` rows. (wired: `shell.rs:render_calendar`)
- [ ] Click the month pill / ‹ › arrows. → The shown month shifts; today (UTC) keeps the gold ring, days with a watchlist release show a gold dot. (wired: `releases::month_cells`, `cal_month_offset`)
- [ ] Use the chips (All, Movies, TV, Anime, Tracked). → The list re-filters on real rows. (wired: `releases::CAL_CHIPS`)
- [ ] Click **+ Track** on a row with the gate **closed**. → An honest "Track: Nothing saved — writes are disabled…" note; hub.db untouched. (wired: `shell.rs:toggle_watch`)
- [ ] Click **+ Track** with `GALAHUB_ALLOW_WRITES=1` (on a copy/backup). → Note "Tracked …· pre-write backup hub.db.bak-<ts>", the row flips to "✓ Tracked", a backup file appears. (wired: `writes::watchlist_toggle`, `watchlist_note`)
- [ ] Read the panel footer. → It states the gate rule explicitly ("…writes to hub.db only with GALAHUB_ALLOW_WRITES=1 (backup first); otherwise the file is untouched.").

## 4. Library

- [ ] Open Library. → A rotating movie showcase banner over a 5-column poster wall, chips row, and a right 300 px Downloads panel. (wired: `shell.rs:render_library`)
- [ ] Click the banner dots / ↻ Shuffle / ‹ ›. → The showcased real movie changes. (wired: `shell.rs:render_showcase`, `library::showcase_candidates`)
- [ ] Step through the chips (All, Movies, TV, Anime, NEPU, Local files, 4K, HDR, Unwatched). → Wall filters real rows; the count reads "N shown · M in library". (wired: `library::CHIPS`)
- [ ] Inspect a poster tile. → Real on-disk art when U8 has it, else a gradient with "no poster yet" — never a fake image. Badges: NEPU/URL; gold progress bar when `watch_history` has progress; check when selected. (wired: `shell.rs:poster_tile`, `art::poster_for`)
- [ ] Hover a card and click its ▶. → Playback is attempted for that path (see Playback). (wired: `shell.rs:render_card` → `play_path`)
- [ ] Click the ★/☆ on a card. → Gate-closed: honest "Favourite: …writes are disabled" note. Gate-open: note + backup + the row reloads from hub.db (no optimistic flip). (wired: `shell.rs:toggle_favourite`)
- [ ] Read the right Downloads panel. → "No downloads are running…" honest empty state, "RECENTLY IMPORTED — Not tracked in this view yet." No invented jobs. (wired: `shell.rs:render_downloads_panel`)

## 5. Movies / Discover

- [ ] Open Movies. → Left 240 px SOURCES lane pane + a "Discover" heading + one row of chips starting at **Movie** (no "All") with a Sort control. (wired: `shell.rs:render_discover`)
- [ ] Inspect the SOURCES pane. → Each known source (NEPU, Cinejoy, Movy, IPTV, Twitch, Pluto TV, Archive.org) shows "not connected", or its real `source_speed` lanes; the fastest measured lane gets the gold left edge. Footer names M4 for resolvers. (wired: `discover::build_groups`, `db::source_speeds`)
- [ ] Click the Sort control. → It cycles Recently added → Title A–Z → Last played (no invented "Popular"/"Trending"). (wired: `discover::Sort`)
- [ ] Hover a card. → Three hover actions appear: ☆/★ bookmark, ⇩ download, and a gold "▶ PLAY" bar. (wired: `shell.rs:render_discover_card`)
- [ ] Click **PLAY** on a card. → Playback attempted for that path (see Playback). Bookmark toggles favourite (gated). (wired: `play_path`, `toggle_favourite`)
- [ ] Click the **⇩ download** hover button. → An honest note: downloads are wired in MP4; the queue is not connected to this view — no job is invented. (wired: `shell.rs:render_discover_card` note)

## 6. TV

- [ ] Open TV. → Wall scoped to real TV rows, chips Series / 4K / HDR / Unwatched, 5-col wall, its own Sort. (wired: `shell.rs:render_tab_page(tv)`, `browse::TV_CHIPS`)
- [ ] Inspect a TV card badge. → `S<n>` from the `SxxEyy` pattern when present, else the quality pill, else `TV`. (wired: `browse::tv_badge`)
- [ ] Click **Unwatched**. → Filters out rows with `watch_history` progress. (wired: `browse::TvChip::Unwatched`)
- [ ] Hover + PLAY a TV card. → Same honest hover actions as Discover; playback attempted. (wired: `render_discover_card`)

## 7. Anime

- [ ] Open Anime. → Wall scoped to real anime rows, dense 6-col, chips All / Series / Movies / 4K / HDR. (wired: `shell.rs:render_tab_page(false)`, `browse::ANIME_CHIPS`, `ANIME_COLS = 6`)
- [ ] Inspect an anime card badge. → Quality pill when real 4K/HDR markers exist, else `ANIME` (no fake SUB/DUB pills). (wired: `browse::anime_badge`)
- [ ] Click Movies then Series. → Movies = non-episode rows, Series = episode-like rows within the anime scope. (wired: `browse::AnimeChip::matches`)

## 8. Sources

- [ ] Open Sources. → An honest placeholder card: "Nepu, Cinejoy, Movy, Twitch, IPTV, Pluto, Archive.org — M4." (wired: `shell.rs:render_main` else-branch)
- [ ] Confirm no source is reachable from this page. → No resolver UI is drawn; nothing pretends to search a source yet (expected today).

## 9. Downloads

- [ ] Open Downloads. → Honest placeholder: the download queue UI lands with MP4; the core runner (P8) is ported but not wired to this view. (wired: `shell.rs:render_main` else-branch)
- [ ] Confirm no job rows / speeds / percentages appear. → The view invents nothing (expected today).
- [ ] (Reference only) Note that `downloads_ui.rs` / `downloads_service.rs` / `sources_ui.rs` are still one-line "wired in the M4b wave" placeholders.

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

- [ ] PLAY a card / Continue-watching row with **no** `vendor/mpv/mpv.exe`. → An honest note naming the exact path ("mpv not found at <path> — playback is unavailable until vendor/mpv/mpv.exe is present."). The player pill stays hidden. (wired: `shell.rs:play_path`, `player_bar::missing_mpv_note`)
- [ ] (With mpv vendored) PLAY a title. → mpv spawns with `--wid=<child HWND>`; the pill appears only once mpv actually reports playback (never assumed). (wired: `shell.rs:play_path`, `sync_video_host`, `MpvWindow::create`)
- [ ] While playing, watch the pill. → It auto-hides after 3 s of no pointer movement over it and reappears on hover. It never paints while nothing is playing. (wired: `player_bar::IdleHide`, `theme::PLAYER_IDLE_HIDE_SECS = 3.0`)
- [ ] Use pill controls. → ⏮/⏭ seek ±10 s, ⏸/▶ toggles pause, −/+ change volume (read back from mpv, shown "vol N" or "vol --"), ⛶ toggles fullscreen. (wired: `shell.rs:render_player_pill`)
- [ ] Click PiP / 3D / Amb / Split. → Each prints an honest "not wired yet — lands with a later MP item" note; no fake toggle. (wired: `shell.rs:render_player_pill`)
- [ ] Hover the video area while the child window is up. → The native mpv child window tracks the GPUI client rect on resize; it is shown only while playing (or during `--probe`). (wired: `shell.rs:sync_video_host`, `mpv_window::video_rect`)

## 12. Resume / history

- [ ] Play something with `GALAHUB_ALLOW_WRITES` unset. → The note reads "…writes are disabled — set GALAHUB_ALLOW_WRITES=1 and restart to record watch_history (hub.db untouched)." (wired: `shell.rs:save_history_note`, `player_bar::HISTORY_GATE_OFF_NOTE`)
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

- [ ] Look for a NEPU / Cinejoy / Movy search UI. → None exists yet: the SOURCES pane only displays lanes; there is no resolver. (expected today)
- [ ] Confirm the wry WebView2 host is not reachable. → `webview.rs` (`WebviewHost`) is compiled and unit-tested but **has no shell caller**, so no embedded source page is ever created. (wired: `webview.rs` only; no caller in `shell.rs`)
- [ ] Confirm the pane's footer names the gap. → "Resolvers (NEPU, Cinejoy, Movy) arrive with the WebView2 host in M4…". (wired: `shell.rs:render_discover_pane`)

## 16. Downloads / arbitration

- [ ] Read the Settings DOWNLOADS & SOURCE ARBITRATION card. → Real `settings` rows (masked); the priority / slow-lane / cap / concurrency controls reflect stored values or documented defaults. (wired: `shell.rs:render_settings`)
- [ ] Trigger a slow-lane scenario. → The design rule is documented (amber "slow lane" chip when only the slow lane remains and ETA > 60 min); the chip cannot be exercised until the download queue is wired. (wired: `settings::SLOW_LANE_NOTE` only)
- [ ] Confirm no download ever runs. → yt-dlp is not vendored and the queue is not wired, so nothing downloads and nothing reports a fake speed. (expected today)

## Known not-yet-wired (do not file as bugs)

- **`vendor/mpv/mpv.exe`, `yt-dlp`, `ffmpeg` are not vendored** in the repo. Playback,
  downloads, and local cover-art extraction honestly report "not found" until they are
  present. This is expected, not a defect.
- **The wry / WebView2 resolver host is not wired into the shell.** `webview.rs` exists
  and passes its unit tests, but nothing in `shell.rs` constructs a `WebviewHost`, so no
  embedded source page, no NEPU/Cinejoy/Movy search, and no resolver runs yet (M4).
- **Downloads queue UI is not wired.** `downloads_ui.rs` and `downloads_service.rs` are
  one-line "wired in the M4b wave" placeholders; the core runner (P8) is ported but not
  connected to the view. Downloads and Home show honest empty states.
- **Sources page is a placeholder card** (`shell.rs:render_main` else-branch); no source
  page is drawn.
- **Poster art / backdrops depend on the poster cache being populated.** When U8 has no
  file for a path, tiles show "no poster yet" and banners show a gradient — deliberate,
  no fake imagery.
- **Only the Navy "stream" theme is ported**; the 10 reference themes are listed as not
  ported and cannot be selected here.
- **PiP / 3D / Ambient / Split player buttons are honest stubs** — each names the later
  MP item that will wire it; fullscreen and skip/pause/volume are wired.
- **No fast-forward scrubber / second embedded window / two-video side-by-side** yet.
- **The GPUI window is the only shell**; the Tauri app at `E:/MediaHub` remains the
  shipping app and its checklist is separate.
