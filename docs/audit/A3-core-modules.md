# AUDIT A3 — crates/core/src modules (ported waves)

Read-only audit. Scope: arbitration.rs, downloads.rs, downloads_runner.rs,
downloads_glue.rs, nepu.rs, movy.rs, stremio.rs, iptv.rs, twitch.rs, plutotv.rs,
archiveorg.rs, organize.rs, writes.rs, poster_store.rs, mpv_ipc.rs, mpv_window.rs,
player.rs, system.rs, cinejoy.rs, subtitles.rs. Findings cite exact file:line,
verified by reading code + tests. No repo files modified except this report.

## Findings

### A3-01 — P1 — UTF-8 byte/char index mismatch → panic (wrong show too)
`organize.rs:110` `find_serial` and `organize.rs:159` `find_absolute` collect the
input into `let b: Vec<char> = base.chars().collect()` and return **char** indices
`(i, k)`. `organize.rs:189` `parse_episode_info` then slices the **String** with
those indices: `organize.rs:193` `base[..start]`, `organize.rs:198` `base[end..]`,
`organize.rs:216` `base[..start]`. Byte offset != char offset for any non-ASCII
filename, so the byte index can land mid-UTF-8-char → `panic!` ("byte index N is
not a char boundary"), or silently produce a wrong title.
Evidence: `base = "CaféS01E02"` (from `CaféS01E02.mkv`, `file_stem` keeps it).
`find_serial` returns start=4 (char index of `S`) but `base[..4]` cuts inside the
2-byte `é` (bytes 3..5) → panic. Reachable from the UI: `crates/app/src/browse.rs:77`,
`crates/app/src/library.rs:146`, and `propose_renames_with` (`organize.rs:797`).
Existing tests (`organize.rs:264-306`) are ASCII-only, so the panic is untested.
Fix: work in byte offsets (iterate `base.char_indices()` and return byte indices),
or slice via `char_indices`-derived byte ranges; add a non-ASCII test.

### A3-02 — P2 — `current_programme` returns None on an empty-title slot, hiding a valid later slot (test asserts the bug)
`plutotv.rs:303` `current_programme`. When a timeline entry covers `now` but its
title is empty/whitespace, `plutotv.rs:313` ends with `?` — `.filter(|s| !s.is_empty())?`
propagates `None` out of the whole function instead of skipping to the next entry.
A real "now" programme in a later slot is then reported as "schedule not
available". The doc (line ~300) says such slots are "skipped". The test
`plutotv.rs:543` `current_programme_skips_slot_without_title` asserts `is_none()`
with the comment "A covering slot with no usable title is skipped" — it pins the
buggy behaviour (tautological: it asserts the wrong thing).
Fix: `let Some(title) = ... else { continue };` (skip the slot, keep scanning).

### A3-03 — P2 — hub.db write doors outside `writes.rs` (no WriteGate / no backup)
`writes.rs` documents itself (lines 1-23) as "the single door through which the
GPUI app may change hub.db", including "before the first mutation the file is
copied next to itself". Several modules mutate hub.db (and CREATE tables) through
their own connections, bypassing both the gate and the backup:
- `twitch.rs:379` `open_db` opens hub.db read-write; `twitch.rs:391`
  `twitch_add_favorite` / `twitch.rs:431` `twitch_remove_favorite` INSERT/DELETE
  with NO backup. The app `crates/app/src/shell.rs:2777-2789` checks
  `WriteGate::from_env()` then calls these — so it is *gated* but takes **no
  pre-write backup**, violating the module's stated backup guarantee (the UI text
  at `shell.rs:2365` even claims a gated path).
- `stremio.rs:412` `settings_set`, `subtitles.rs:54` `settings_set`,
  `nepu.rs:1416` `SqliteSettingsStore::set`, `arbitration.rs:249` `upsert_sample`
  and `arbitration.rs:292` `penalize_lane` all INSERT/`CREATE TABLE IF NOT EXISTS`
  into hub.db with no gate and no backup (latent: current app callers don't all use
  them, but any caller that passes a RW conn writes ungated).
Fix: route these through `writes.rs` (`open_write_session` / `settings_set`), or at
minimum call `backup_db` before the first mutation. (Known-open IPTV ungated writes
aside — this is a distinct set.)

### A3-04 — P3 — hub.db opened without `busy_timeout` (SQLITE_BUSY not handled)
`writes.rs:308` `open_rw` (and `twitch.rs:384`) call `Connection::open` with no
`busy_timeout`; only `nepu.rs:1385` sets one (5 s). hub.db is shared with the
app's main connection, so a gated write can fail with `SQLITE_BUSY`, surfaced as
`WriteError::Db` / a plain error. `downloads.rs:259` (parse_progress) aside, no
retry/backoff exists on the write path.
Fix: set `conn.busy_timeout(Duration::from_secs(5))` on every hub.db R/W connection.

### A3-05 — P3 — `sanitize` does not neutralise Windows reserved names / trailing dot-space
`organize.rs:422` `sanitize` replaces illegal chars and trims the whole string, but
does not reject Windows reserved device names (`CON PRN AUX NUL COM1-9 LPT1-9`) nor
dots/spaces that end a *component* (it only trims the full string ends).
`organize.rs:708` `build_episode_target` builds `"<show> S01E01 - <title>.<ext>"`
under `dir/<show>/Season NN/`; e.g. a resolved show name `NUL` (or a title leaving a
trailing space before the dot) yields a destination Windows refuses or redirects to
a device. Result is a failed rename, not data loss, but it is an unhandled edge.
Fix: after sanitising, if the stem (case-insensitively, before the extension) is a
reserved name, suffix/underscore it; strip trailing space/dot from each component.

### A3-06 — P3 — unbounded gunzip of a remote subtitle (decompression bomb)
`subtitles.rs:466` `decode_subtitle_body` uses `flate2::read::GzDecoder::new(bytes)`
+ `read_to_end` with no size cap; the payload comes from an OpenSubtitles search
result (`subtitles.rs:483` `download_and_gunzip` → `download_and_gunzip`).
A crafted `.gz` can expand to exhaust memory while the caller holds a lock/UI thread.
Fix: cap decoded length (e.g. `take(MAX)` + reject over-limit) or use a bounded reader.

### A3-07 — P3 — `--enable-file-urls` unconditionally enabled for every download
`downloads.rs:79` (`build_download_args`) always pushes `--enable-file-urls`, and the
runner prefixes a non-`://` input with `file:///` (`downloads_runner.rs:781`). This is
documented as needed for the NEPU local-manifest path, but it applies to *every*
queued download, widening what a "download" of a user/URL-supplied target may read
locally. Owner's own machine, so low impact, but the flag is broader than the case it
was added for.
Fix: pass `--enable-file-urls` only for the NEPU/data-url jobs that need it.

### A3-08 — P3 — mpv IPC read has no timeout (UI thread can block forever)
`mpv_ipc.rs:156` `read_line` blocks on the named pipe; `mpv_ipc.rs:226` `request`
loops reading until the matching `request_id` arrives. If mpv hangs or stops
responding, a `PlayerSession::poll` from the UI thread blocks indefinitely (no
timeout / no read deadline). Every mpv child is spawned by us so this is a robustness
gap, not a routine failure.
Fix: set a read timeout on the pipe (`SetNamedPipeHandleState`/non-blocking read) and
surface a timeout error.

## Areas checked and found sound
- archiveorg.rs (parsers tolerant, `enc` correct, no slicing panics).
- downloads.rs `rewrite_hls_manifest`/`rewrite_uri_attrs` advanced by whole UTF-8
  chars (deliberate fix at `downloads.rs:502-511`) — no boundary panic.
- movy.rs `decrypt_mvm1` length-guarded before slice (`movy.rs:214`); cinejoy b64url
  decoder rejects bad bytes; nepu `manifest_filename` sanitises the stream id.
- writes.rs settings/unset/watchlist/history — gated, backed up, parameterised SQL.
- promotional: `Command::new` sites (twitch `run_ytdlp`, player, poster_store ffmpeg,
  downloads_runner yt-dlp) pass argv directly with no shell; yt-dlp input is
  `--`-terminated and dash-rejected (`downloads.rs:43`); mpv commands are JSON-encoded.
- stremio `parse_streams` only accepts `http(s)` URLs (no `file://`/`javascript:`).
- system.rs CPU maths: `total = Δkernel + Δuser`, `busy = total - Δidle` (kernel
  includes idle on Windows) — correct, clamped 0..100.
- arbitration EWMA `0.7*old + 0.3*new` and `ReqwestRangeFetcher` byte math
  (`end = max_bytes - 1`, `take(max_bytes)`) — correct, no off-by-one.
