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
