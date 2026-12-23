# WORKLOG — GalaHub GPUI

## 2026-12-22 — M0 scaffold (parent session)
- Created private repo `Athny-Source/GalaHub-GPUI`, working copy `D:/GalaHub-GPUI`.
- Workspace: `crates/core` (galahub-core: `paths`, `db` read-only hub.db snapshot reader) + `crates/app` (galahub-gpui: GPUI shell via gpui-kit 1.0 / gpui 0.3).
- `galahub-core`: 5 tests green (newest-first list, missing-file honest error, read-only refuses writes, env override, names).
- `galahub-gpui`: Ember tokens (from `E:/MediaHub/src/styles.css`), rail = `RAIL_PRIMARY` 8 destinations, Library page reads the real `%APPDATA%/media-hub/hub.db` read-only; other pages are honest "not ported yet" cards.
- Toolchain: nightly (`E:/Perseus/spikes/_rustup`), `RUSTUP_HOME` set per command.
- Baseline: `galahub-core` 5 tests. Next: P1 `paths.rs` parity.

## 2026-12-22 21:05 — P1 paths.rs parity
- Ported `repo_root` / `vendor_dir` / `ytdlp_bin` from `E:/MediaHub/src-tauri/src/paths.rs` into `crates/core/src/paths.rs`; added pure `resolve_root` so env/exe/manifest branches are unit-tested.
- Layout adaptation: `GALAHUB_ROOT` (only if it has `vendor/`) → exe ancestors with `vendor/`+`tools/` → first ancestor of `CARGO_MANIFEST_DIR` whose `Cargo.toml` contains `[workspace]`. `vendor/` and `tools/` are not copied into GalaHub-GPUI yet (documented at the top of the module; callers must check existence).
- `galahub-core`: 9 tests green (was 5; +4 paths tests). `cargo check --workspace` green. Baseline now 9.
- Next: P2 db read layer.

## 2026-12-22 21:41 — P2 db read layer
- `crates/core/src/db.rs`: added `settings_get`, `settings_all` (BTreeMap, raw values, key-sorted), `list_history(limit)` + `HistoryEntry` (newest first, id tiebreak, completed as bool), `count_library`, `list_library_page(limit, offset, search)` (case-insensitive substring on title OR path via `instr`, no LIKE-wildcard edge cases). Missing `settings` table is an honest `DbError::Query`. `list_library` kept as-is for M0 callers. Read-only unchanged.
- Tests: temp/in-memory DBs copied from `E:/MediaHub/src-tauri/src/db.rs` schema. `galahub-core`: 15 tests green (was 9; +6). `cargo check --workspace` green. Baseline now 15.
- Note: Tauri `LibraryItem.favourite` not read yet (U2 parity gap).
- Next: P3 `posters.rs`.

## 2026-12-22 22:22 — P3 posters.rs core (poster/backdrop cache + TMDB fetch)
- `crates/core/src/posters.rs` (tauri-free port): `PosterStore` (owns `Mutex<Connection>` + shared blocking `reqwest` client) replaces the global `Inner`; `ensure_schema` creates `poster_cache`/`backdrop_cache`; `tmdb_key` reads `settings.tmdb_api_key` (`NOT_CONNECTED` when unset/blank).
- Pure/logic parity: `clean_query`, `is_release_tag`, `is_year`, `pick_image_from_body` (skips `person` + empty paths), `lookup`/`lookup_backdrop` (`/search/multi`, w342 / w780), `cache_get`, `cache_is_fresh_miss` (30-day `MISS_TTL`, hits never expire), `cache_put`, `CacheOp` (H2: only `Ok` verdicts persisted — transport/HTTP errors never cached as misses).
- Commands became blocking methods: `poster_cache_lookup`, `poster_fetch`, `backdrop_cache_lookup`, `backdrop_fetch` (bounded 6-worker `thread::scope`), `title_for_path` (library_items → poster_cache title → honest None).
- Core deps: `reqwest 0.12` (blocking, json, rustls-tls) + `serde_json`. Note: `CARGO_TARGET_DIR` is globally set to `E:/Perseus/spikes/_target` in this shell; unset it so builds land in `D:/GalaHub-GPUI/target` per AUTOLOOP.
- Tests: 9 new on in-memory DBs — `cq`, `pick_skips_people_and_empty_paths`, `poster_cache_roundtrip_and_ttl` (incl. exact-TTL edge), `backdrop_cache_roundtrip`, `cache_op_only_persists_decided_verdicts` (H2), `no_key_is_not_connected`, `fresh_miss_skips_fetch`, `cached_hit_skips_fetch`, `backdrop_title_lookup`. Source's `fetch_real` (live TMDB + real hub.db) intentionally NOT ported (would write the real DB; live network tests stay out of the gate).
- Deferred: NFO sidecar export half of the source file → new queue item **P3b** (needs `organize::parse_episode_info`).
- `galahub-core`: 24 tests green (was 15; +9). `cargo check --workspace` green. Baseline now 24.
- Next: P4 `subtitles.rs`.

## 2026-12-22 23:05 — P4 subtitles.rs core (OpenSubtitles legacy REST + sidecar detection)
- `crates/core/src/subtitles.rs` (tauri-free port): settings read/write take `&Connection` (`db::settings_get`; `settings_set` validates the `[A-Za-z0-9_-]{1,16}` lang allowlist — traversal rejected, nothing written) — the module never opens hub.db itself. `cache_dir`/`cache_dir_under` are the only filesystem writes (`%APPDATA%/media-hub/subs`).
- Pure/logic parity: `lang3`, `valid_lang`/`sanitize_lang`, `parse_title_year`, `is_release_tag`, `os_hash` (128 KiB floor), `fnv1a`, `slugify`, `cache_stem`, `find_cached`, `parse_search_rows` (ranking: exact title > partial > year > srt > popularity capped /100, linkless rows dropped), `url_encode`, `sub_ext`, `write_atomic`, `decode_subtitle_body` (gzip magic → gunzip, raw pass-through, empty = error).
- Network (blocking, shared `OnceLock` reqwest client with `X-User-Agent`): `search_opensubtitles`, `download_and_gunzip`, `fetch_subtitle` → `SubFetch::{Cached, Loaded, NoMatch}` (cache-first dedupe across srt/vtt/ass/ssa). No live-network test in the gate.
- Deferred to MP1/MP3 (mpv): `subtitle_state`, `subtitle_toggle`, `load_into_mpv`, `auto_load_sidecar` — the source's command wrappers all need `AppState.mpv`.
- Dep: `flate2 = "1"` added to `galahub-core`.
- Tests: 26 new (16 ported: 10 sidecar, 3 lang allowlist, sub_ext, 2 write_atomic; 10 new: lang3, parse_title_year, os_hash, slugify/stem, find_cached, search ranking, url_encode, gzip decode, settings roundtrip, cache_dir_under). `galahub-core`: 50 tests green (was 24; +26). `cargo check --workspace` green. Baseline now 50.
- Next: P5 `cinejoy.rs`.

## 2026-12-22 23:47 — P5 cinejoy.rs core (sealed-gateway resolver)
- `crates/core/src/cinejoy.rs` (tauri-free port of `E:/MediaHub/src-tauri/src/cinejoy.rs`, HTTP half): shared `OnceLock<Client>` (browser UA, 60s/20s timeouts), 300 s `LANES_CACHE` memo, `build_title_url` (`norm_media_type`, percent-encoded title/year/imdb/tmdb/server, season/episode only for series), `parse_servers` (nameless lanes skipped), `parse_enc` / `parse_dec` (four nesting shapes, empty playlists dropped, captions kept), base64url encode/decode (no padding, ws-tolerant), `mpv_header_fields()` / `referer()`.
- `fetch_lanes()` and `resolve_query()` are the blocking replacements for the `cinejoy_lanes` / `cinejoy_resolve` commands: resolve defaults an empty lane to the first ok lane, seals via `enc-dec.app/api/enc-cinejoy`, POSTs to `api.wing.st/g`, unseals via `dec-cinejoy`, and refuses any playlist hitting `ad_url_marker`.
- Side port `crates/core/src/adblock.rs` (pure guard half only): `BLOCKLIST`, `MPV_AD_MARKERS`, `contains_token`, `ad_url_marker` / `is_ad_url` (+ imported `markers_drop_ad_urls` test, blocklist sanity test). WebView2 `blocker_js` / `adblock_stats` wait for SRC1.
- Deferred: `cinejoy_play` / `cinejoy_download` + `play_resolved` (need mpv + download queue → MP3/P8); UI page → SRC4; the other three Tauri commands need `AppState`/`AppHandle`.
- Tests: 17 cinejoy tests (14 ported + 3 new: nameless lanes skipped, flatter `dec` nesting, empty-playlist drop) + 1 `#[ignore]` live probe (`live_lanes_and_resolve_inception`, not in the gate) + 2 adblock tests. `galahub-core`: 69 passed, 0 failed, 1 ignored (was 50; +19). `cargo check --workspace` green. Baseline now 69.
- Next: P6 `movy.rs` pure half.

## 2026-12-23 00:36 — P6 movy.rs pure half (mvm1 decrypt, lane query/parse, lane walk)
- `crates/core/src/movy.rs` (tauri-free port of the pure half of `E:/MediaHub/src-tauri/src/movy.rs`): constants `UA`/`SITE`/`API`/`MEDIA_REFERER`/`LANES`, `mvm1` keystream (`fmix`, `rotl`, `init_state`, `xor_keystream`) + `decrypt_mvm1`/`b64_decode` (std/url-safe tolerant), `normalize_media_type`/`pct`/`build_sources_query` (double-encoded title, `enc=2`, TV season/episode), `parse_sources` (url-less rows dropped), `quality_rank`/`sorted_sources`/`resolved_from`/`pick_source`, `guard_ad_url` (delegates to `adblock::ad_url_marker`), `same_origin` (takes `reqwest::Url` — no tauri), `mpv_header_fields`.
- Also pure: `INIT_JS` (resolver page script, verbatim), `is_challenge_title`, `parse_seed_body`, `LaneError { status, msg }`, and the `LaneFetcher` trait + `resolve_with` lane-walk state machine (seed once, walk lanes, 401 -> one re-seed + retry, optional wall-clock budget, error aggregation) so SRC3 only supplies the WebView2 transport.
- Deferred: WebView2 resolver (`ensure_resolver`/`wait_ready`/`fetch_via_win`/`fetch_seed`/`fetch_lane`) -> SRC3; `movy_play`/`movy_download` -> MP3/P8; `write_manifest` stays unported (dead in source).
- Tests: 13 ported (keystream KATs vs reference JS, real ciphertext decrypt, wrong seed, roundtrip, b64, 3 query-builder, parse_sources, sorted 4K, media-type aliases, ad guard, same_origin) + 9 new (challenge titles, parse_seed_body, resolved_from/pick_source, INIT_JS sanity, mpv_header_fields, 4 fake-fetcher lane-walk tests: skip-empty/hit, 401 re-seed retry, reseed/retry failure reporting, positive tmdb_id + zero budget). `galahub-core`: 91 passed / 0 failed / 1 ignored (was 69; +22). `cargo check --workspace` green. Baseline now 91.
- Next: P7 `downloads.rs` core (yt-dlp arg construction, manifest naming, `looks_rate_limited`).
