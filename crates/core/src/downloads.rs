//! Downloads core — the pure half of `E:/MediaHub/src-tauri/src/downloads.rs`.
//!
//! Tauri-free: no `AppHandle`, no events, no process spawning yet. This slice
//! holds everything that can be decided without a running app:
//!   * yt-dlp argument construction (`build_download_args`) and the input guard
//!     (`validate_ytdlp_input`) — security finding #1;
//!   * quality -> format-selector mapping, disk-space guard, completion
//!     duration check;
//!   * concurrency settings validation and the `-N` fragment budget
//!     (`per_job_fragments` / `fragments_for_job`) — findings #4/#5;
//!   * `looks_rate_limited` (the `-N 1` fallback trigger) and yt-dlp stdout /
//!     stderr parsing (`parse_progress`, `last_error_line`, `label_from_url`);
//!   * HLS `data:` manifest materialisation (`materialize_data_url`,
//!     `rewrite_hls_manifest`, `resolve_uri`, `decode_base64`), temp manifest
//!     naming + age-out sweep (`write_temp_manifest`, `cleanup_temp_manifest`,
//!     `sweep_temp_manifests`) — findings #10/#13;
//!   * auto-cleanup candidate selection (`cleanup_candidates`, pure SQL on a
//!     caller-owned connection).
//!
//! Deferred to the next slice (P8 `downloads.rs` runner): the job queue state
//! machine (`Scheduler`, retry/pause/resume/prioritise transitions), yt-dlp
//! process spawn with `CREATE_NO_WINDOW` + `taskkill /T`, progress callbacks,
//! notifications, and the cleanup/delete loops that touch the real filesystem.

use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------
// yt-dlp argument construction
// ---------------------------------------------------------------------------

/// yt-dlp `--print` marker prefix for the FINAL output path (after all
/// post-processing/moves).
pub const MH_FILEPATH_MARK: &str = "__MHFP__";
/// Marker prefix for the expected media DURATION (seconds) captured at
/// `after_move` time.
pub const MH_DURATION_MARK: &str = "__MHDUR__";

/// Security finding #1: refuse any yt-dlp input that is empty or looks like a
/// yt-dlp OPTION. A value beginning with a dash could otherwise be parsed as
/// its own flag (`--config-locations=…`, `--exec …`, `--paths …`). Every call
/// site ALSO terminates the positional list with `--`; this is defence in depth.
pub fn validate_ytdlp_input(input: &str) -> Result<(), String> {
    let t = input.trim();
    if t.is_empty() {
        return Err("empty input".into());
    }
    if t.starts_with('-') {
        return Err(format!("refusing a yt-dlp input that starts with a dash: {t}"));
    }
    Ok(())
}

/// True when `input` (the value handed to yt-dlp after `--`) refers to a local
/// file rather than a remote URL — a bare filesystem path or a `file://` URL.
/// This is exactly the NEPU local-manifest case (the resolved manifest is
/// written to a temp `.m3u8` and passed as a path), and the only case where
/// yt-dlp needs `--enable-file-urls`.
pub fn input_needs_file_urls(input: &str) -> bool {
    let t = input.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with("file://") {
        return true;
    }
    // Anything with a scheme (http/https/...) is remote; a bare path is local.
    !t.contains("://")
}

/// Internal arg builder. `enable_file_urls` decides whether `--enable-file-urls`
/// is emitted (it widens what a "download" may read locally, so it must be
/// granted only to genuinely local inputs).
fn build_download_args_inner(
    audio_only: bool,
    selector: &str,
    frags: u32,
    out_template: &str,
    enable_file_urls: bool,
) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |s: &str| a.push(s.to_string());

    push("--js-runtimes");
    push("node");
    // Only allow a local `file://`/path input when this job actually IS a local
    // manifest/file (NEPU's resolved manifest is written to a temp .m3u8 rather
    // than passed as `data:`). A normal remote download must NOT get this.
    if enable_file_urls {
        push("--enable-file-urls");
    }
    // Concurrency is a user-tunable setting and NOT a throughput lever on a
    // per-client-capped CDN (measured 2026-12-15: 1/2/4/8 sockets gave
    // 0.57/0.72/0.74/0.68 MiB/s, with HTTP 429 at 4/8). It only damps 429s.
    push("--concurrent-fragments");
    push(&frags.to_string());
    push("--fragment-retries");
    push("10");
    push("--file-access-retries");
    push("10");
    // Exponential backoff between fragment retries (1s -> 20s) and for
    // top-level HTTP retries (2s -> 30s).
    push("--retry-sleep");
    push("fragment:exp=1:20");
    push("--retry-sleep");
    push("http:exp=2:30");
    // Resume a `.part` left by a prior (paused) run instead of restarting it.
    push("--continue");
    // NOTE: deliberately NO `--limit-rate`/`-r` here — nothing should throttle
    // this download. Keep it that way.
    push("-f");
    push(selector);
    push("--newline");

    // ---- post-processing / metadata ------------------------------------
    push("--embed-metadata");
    push("--embed-chapters");
    push("--write-subs");
    push("--embed-subs");
    push("--convert-subs");
    push("srt");

    // ---- filename hygiene ----------------------------------------------
    push("--windows-filenames");
    push("--trim-filenames");
    push("180");

    // ---- completion markers --------------------------------------------
    push("--no-quiet");
    push("--no-simulate");
    push("--print");
    push("after_move:__MHFP__%(filepath)s");
    push("--print");
    push("after_move:__MHDUR__%(duration)s");

    if audio_only {
        push("-x");
        push("--audio-quality");
        push("0");
        push("--audio-format");
        push("m4a");
    } else {
        // A genuine remux (re-container) for the video path plus the merge
        // container when separate streams are merged: mkv output either way.
        push("--merge-output-format");
        push("mkv");
        push("--remux-video");
        push("mkv");
    }

    push("-o");
    push(out_template);

    a
}

/// Build the yt-dlp argument vector for one download attempt.
///
/// Pure (no app state, no I/O). It deliberately EXCLUDES the
/// `--referer`/`--user-agent` pair and the input URL/template sink — those are
/// appended by the runner because they depend on per-job state. It also
/// excludes the SponsorBlock flags, which come from a separate settings source.
///
/// Ordering note: `-O/--print` implies `--quiet` AND `--simulate` in yt-dlp. A
/// later-stage WHEN (`after_move:`) cancels the simulate, but the implied
/// `--quiet` would hide the `[download] Destination:` / `[Merger]` progress
/// lines this module parses. We therefore pass `--no-quiet` and
/// `--no-simulate` explicitly.
///
/// This is the DEFAULT builder: it never emits `--enable-file-urls` (finding
/// A3-07). A job that downloads a genuinely local file (a NEPU manifest passed
/// as a path / `file://` URL) must use [`build_download_args_for_input`] so that
/// flag is granted only to that case.
pub fn build_download_args(
    audio_only: bool,
    selector: &str,
    frags: u32,
    out_template: &str,
) -> Vec<String> {
    build_download_args_inner(audio_only, selector, frags, out_template, false)
}

/// Build the yt-dlp argument vector for one download attempt whose `input` is
/// known up front. `--enable-file-urls` is added ONLY when [`input_needs_file_urls`]
/// says `input` is local (a bare path or `file://` URL) — a normal remote
/// download never gets it. Otherwise identical to [`build_download_args`].
pub fn build_download_args_for_input(
    input: &str,
    audio_only: bool,
    selector: &str,
    frags: u32,
    out_template: &str,
) -> Vec<String> {
    build_download_args_inner(
        audio_only,
        selector,
        frags,
        out_template,
        input_needs_file_urls(input),
    )
}

// ---------------------------------------------------------------------------
// Quality -> yt-dlp format selectors
// ---------------------------------------------------------------------------

/// The output qualities the UI offers. `best` is the default. `audio` is
/// audio-only (best m4a/opus, extracted with ffmpeg).
pub const QUALITIES: [&str; 5] = ["best", "1080p", "720p", "480p", "audio"];

/// Validate + normalise a requested quality token. `None`/empty -> `best`.
/// An unrecognised token is an error so the UI gets an honest failure instead
/// of a silent downgrade.
pub fn normalize_quality(q: Option<&str>) -> Result<String, String> {
    let q = q.unwrap_or("").trim().to_ascii_lowercase();
    if q.is_empty() {
        return Ok("best".to_string());
    }
    if QUALITIES.contains(&q.as_str()) {
        Ok(q)
    } else {
        Err(format!(
            "unknown quality '{q}' (expected one of: {})",
            QUALITIES.join(", ")
        ))
    }
}

/// Map a normalised quality token to `(yt-dlp -f selector, audio_only)`.
pub fn format_selector(quality: &str) -> (String, bool) {
    match quality {
        "1080p" => ("bv*[height<=1080]+ba/b[height<=1080]".to_string(), false),
        "720p" => ("bv*[height<=720]+ba/b[height<=720]".to_string(), false),
        "480p" => ("bv*[height<=480]+ba/b[height<=480]".to_string(), false),
        "audio" => ("ba/b".to_string(), true),
        _ => ("bv*+ba/b".to_string(), false),
    }
}

// ---------------------------------------------------------------------------
// Disk-space guard
// ---------------------------------------------------------------------------

/// Minimum free space (bytes) required before a download is allowed to start.
/// 10 GiB — comfortably above a single 1080p feature and leaves the volume
/// usable.
pub const MIN_FREE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Disk-space guard: `Ok` when `free` is at least `min`, otherwise `Err` with a
/// human-readable "not enough disk space" message.
pub fn check_disk_space(free: u64, min: u64) -> Result<(), String> {
    if free >= min {
        Ok(())
    } else {
        Err(format!(
            "not enough disk space: {:.1} GB free, need at least {:.1} GB",
            free as f64 / (1024.0 * 1024.0 * 1024.0),
            min as f64 / (1024.0 * 1024.0 * 1024.0),
        ))
    }
}

// ---------------------------------------------------------------------------
// Completion truncation check
// ---------------------------------------------------------------------------

/// Pure decision for the completion truncation check. `Ok` when the probed
/// duration is consistent with the expected one, OR when either side is unknown
/// (missing ffprobe / `NA` duration / live stream). A mismatch beyond a small
/// tolerance yields `Err` so a silently-truncated file is reported honestly.
pub fn verify_duration(expected: Option<f64>, probed: Option<f64>) -> Result<(), String> {
    match (expected, probed) {
        (Some(e), Some(p)) if e.is_finite() && e > 0.0 && p.is_finite() => {
            let tol = (e * 0.02).max(2.0);
            if (p - e).abs() > tol {
                Err(format!(
                    "download appears truncated: expected ~{e:.1}s of media, file has {p:.1}s"
                ))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Rate-limit detection
// ---------------------------------------------------------------------------

/// True when a failed attempt's stderr shows the CDN rate-limited us (HTTP
/// 429). Used to decide whether retrying with a single fragment is worthwhile.
///
/// Matches the HTTP-status CONTEXT specifically (finding #11): a bare `429`
/// substring would false-positive on a byte count / timestamp.
pub fn looks_rate_limited(stderr: &str) -> bool {
    stderr.contains("HTTP Error 429")
        || stderr.contains("429 Too Many Requests")
        || stderr.to_ascii_lowercase().contains("too many requests")
}

// ---------------------------------------------------------------------------
// yt-dlp output parsing
// ---------------------------------------------------------------------------

/// Parse a `[download]` progress body like
/// `14.2% of 218.53KiB at 3.19MiB/s ETA 00:00` or
/// `100% of 218.53KiB in 00:00:00 at 1.01MiB/s`.
pub fn parse_progress(body: &str) -> Option<(f64, Option<String>, Option<String>)> {
    let pct_end = body.find('%')?;
    let pct: f64 = body[..pct_end].trim().parse().ok()?;

    let mut speed = None;
    let mut eta = None;
    if let Some(ai) = body.find(" at ") {
        let after = &body[ai + 4..];
        let tok = after.split_whitespace().next().unwrap_or("");
        if !tok.is_empty() {
            speed = Some(tok.to_string());
        }
        if let Some(ei) = after.find("ETA ") {
            let e = after[ei + 4..].split_whitespace().next().unwrap_or("");
            if !e.is_empty() {
                eta = Some(e.to_string());
            }
        }
    }
    Some((pct, speed, eta))
}

/// The most useful error line from yt-dlp's stderr (prefer an `ERROR:` line).
pub fn last_error_line(stderr: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in stderr.lines().rev() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if let Some(rest) = l.strip_prefix("ERROR:") {
            return Some(rest.trim().to_string());
        }
        if last.is_none() {
            last = Some(l.to_string());
        }
    }
    last
}

/// Best-effort readable label from a URL for the initial job title.
pub fn label_from_url(url: &str) -> String {
    if let Some((_, rest)) = url.split_once("://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if !host.is_empty() {
            return host.to_string();
        }
    }
    url.to_string()
}

// ---------------------------------------------------------------------------
// Concurrency settings (fragments + jobs)
// ---------------------------------------------------------------------------

/// hub.db settings key for the HLS/DASH fragment concurrency (`yt-dlp -N`).
pub const SETTING_CONCURRENT_FRAGMENTS: &str = "downloads.concurrent_fragments";
/// Default number of concurrent fragments (`yt-dlp -N`). Measured on NEPU's
/// CDN: more sockets gain nothing and trigger 429s; 8 stays the shipped default.
pub const DEFAULT_CONCURRENT_FRAGMENTS: u32 = 8;
/// Upper bound accepted for fragment concurrency.
pub const MAX_CONCURRENT_FRAGMENTS: u32 = 32;

/// hub.db settings key for how many downloads run at once.
pub const SETTING_CONCURRENT_JOBS: &str = "downloads.concurrent_jobs";
/// Default number of downloads to run in parallel.
pub const DEFAULT_CONCURRENT_JOBS: u32 = 2;
/// Lower bound accepted for job concurrency.
pub const MIN_CONCURRENT_JOBS: u32 = 1;
/// Upper bound accepted for job concurrency.
pub const MAX_CONCURRENT_JOBS: u32 = 4;

/// Pure validation of a requested fragment count (`1..=MAX`).
pub fn validate_concurrent_fragments(n: u32) -> Result<u32, String> {
    if n < 1 || n > MAX_CONCURRENT_FRAGMENTS {
        return Err(format!(
            "concurrent fragments must be between 1 and {MAX_CONCURRENT_FRAGMENTS} (got {n})"
        ));
    }
    Ok(n)
}

/// Pure validation of a requested job count (`1..=MAX`).
pub fn validate_concurrent_jobs(n: u32) -> Result<u32, String> {
    if n < MIN_CONCURRENT_JOBS || n > MAX_CONCURRENT_JOBS {
        return Err(format!(
            "concurrent downloads must be between {MIN_CONCURRENT_JOBS} and {MAX_CONCURRENT_JOBS} (got {n})"
        ));
    }
    Ok(n)
}

/// Split the configured per-download fragment budget across parallel jobs so N
/// concurrent jobs do NOT multiply the fragment connection count. Floored at 1.
pub fn per_job_fragments(configured_fragments: u32, concurrent_jobs: u32) -> u32 {
    let jobs = concurrent_jobs.max(1);
    (configured_fragments / jobs).max(1)
}

/// Fragment budget (`-N`) for a single job given how many OTHER jobs are in
/// flight right now. A lone job keeps the FULL configured default (finding #4).
pub fn fragments_for_job(configured_fragments: u32, other_running: usize) -> u32 {
    per_job_fragments(configured_fragments, other_running as u32 + 1)
}

// ---------------------------------------------------------------------------
// Auto-cleanup of watched downloads (candidate selection)
// ---------------------------------------------------------------------------

/// hub.db settings key for the "auto-delete watched downloads after 30 days"
/// toggle. Stored as `"1"` / `"0"`; absence = off.
pub const SETTING_AUTO_CLEANUP: &str = "downloads.auto_delete_watched_30d";

/// Watched-downloads older than this are eligible for cleanup. 30 days.
pub const CLEANUP_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;

/// One row eligible for auto-cleanup.
#[derive(Debug, Clone, PartialEq)]
pub struct StaleDownload {
    pub path: String,
    pub title: String,
    pub last_played_at: i64,
}

/// Row of `library_items` eligible for cleanup. Pure query against a supplied
/// connection so it is unit-testable with synthetic rows + in-memory SQLite.
///
/// Rules (both must hold): the row is a downloaded item (`kind = 'downloaded'`)
/// with a non-NULL `last_played_at` (never touch UNPLAYED items) that is older
/// than `now - max_age_secs`, and it is not favourited.
pub fn cleanup_candidates(
    conn: &rusqlite::Connection,
    now_secs: i64,
    max_age_secs: i64,
) -> Result<Vec<StaleDownload>, String> {
    let cutoff = now_secs - max_age_secs;
    let mut stmt = conn
        .prepare(
            "SELECT path, title, last_played_at
               FROM library_items
              WHERE kind = 'downloaded'
                AND COALESCE(favourite, 0) = 0
                AND last_played_at IS NOT NULL
                AND last_played_at < ?1
              ORDER BY last_played_at ASC",
        )
        .map_err(|e| format!("cleanup prepare: {e}"))?;
    let rows = stmt
        .query_map(rusqlite::params![cutoff], |row| {
            Ok(StaleDownload {
                path: row.get(0)?,
                title: row.get(1)?,
                last_played_at: row.get(2)?,
            })
        })
        .map_err(|e| format!("cleanup query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cleanup rows: {e}"))
}

// ---------------------------------------------------------------------------
// HLS `data:` URL handling (NEPU)
// ---------------------------------------------------------------------------

/// If `url` is an HLS `data:` URL (NEPU hands the resolved manifest to us in
/// this form), decode it, rewrite its relative segment/key URIs to absolute
/// against `referer`'s origin, and write it to a temp `.m3u8` file — returning
/// the FILE PATH. Any non-`data:` URL is returned unchanged.
///
/// Writes under `%APPDATA%/media-hub/tmp/` (see [`tmp_manifest_dir`]); tests use
/// [`materialize_data_url_in`] with their own temp dir.
pub fn materialize_data_url(url: &str, referer: Option<&str>) -> Result<String, String> {
    let dir = tmp_manifest_dir();
    materialize_data_url_in(url, referer, &dir)
}

/// Same as [`materialize_data_url`] but writes the manifest into `tmp_dir`
/// (created if missing) instead of the per-user tmp dir.
pub fn materialize_data_url_in(
    url: &str,
    referer: Option<&str>,
    tmp_dir: &Path,
) -> Result<String, String> {
    let url = url.trim();
    if !url.starts_with("data:") {
        return Ok(url.to_string());
    }
    let comma = url
        .find(',')
        .ok_or_else(|| "malformed data URL (no comma)".to_string())?;
    let meta = &url[..comma];
    if !meta.contains("base64") {
        return Err("unsupported data URL (only base64 is handled)".into());
    }
    let payload = &url[comma + 1..];
    let bytes = decode_base64(payload).ok_or_else(|| "invalid base64 in data URL".to_string())?;
    let text = String::from_utf8_lossy(&bytes).into_owned();

    // A valid HLS playlist must start with #EXTM3U (allow a UTF-8 BOM ahead).
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if !head.starts_with("#EXTM3U") {
        return Err("data URL is not a valid HLS playlist (#EXTM3U missing)".into());
    }

    let base = referer
        .map(|r| r.trim().to_string())
        .filter(|r| r.contains("://"))
        .unwrap_or_else(|| "https://nepu.us/".to_string());
    let rewritten = rewrite_hls_manifest(&text, &base);
    write_temp_manifest_in(tmp_dir, &rewritten)
}

/// Rewrite an HLS playlist's relative URIs to absolute using `base`.
///
/// Handles both bare URI lines (segments and variant playlists) and `URI="…"`
/// attributes inside tags (`#EXT-X-KEY`, `#EXT-X-MAP`, `#EXT-X-MEDIA`, …).
/// Absolute URLs (http/https/data/protocol-relative) are left untouched.
pub fn rewrite_hls_manifest(text: &str, base: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8 + 64);
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let t = line.trim_end();
        let trimmed = t.trim_start();
        if trimmed.is_empty() {
            out.push_str(t);
        } else if trimmed.starts_with('#') {
            out.push_str(&rewrite_uri_attrs(t, base));
        } else {
            out.push_str(&t[..t.len() - trimmed.len()]);
            out.push_str(&resolve_uri(base, trimmed));
        }
    }
    out
}

/// Rewrite every `URI="…"` attribute value in a single tag line to absolute.
fn rewrite_uri_attrs(line: &str, base: &str) -> String {
    const KEY: &[u8] = b"URI=\"";
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(KEY) {
            out.push_str("URI=\"");
            i += KEY.len();
            let start = i;
            // Advance by whole CHARACTERS, not bytes (finding #13), so a
            // multi-byte UTF-8 value can never split a char and panic.
            while i < bytes.len() && bytes[i] != b'"' {
                let ch_len = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                i += ch_len;
            }
            out.push_str(&resolve_uri(base, &line[start..i]));
            if i < bytes.len() {
                out.push('"');
                i += 1;
            }
        } else {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// True for URLs that already carry their own location.
pub fn is_absolute_uri(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    l.starts_with("http://")
        || l.starts_with("https://")
        || l.starts_with("data:")
        || l.starts_with("//")
}

/// Resolve `uri` against `base` (`base` is treated as the manifest's location).
pub fn resolve_uri(base: &str, uri: &str) -> String {
    let uri = uri.trim();
    if uri.is_empty() || is_absolute_uri(uri) {
        if uri.starts_with("//") {
            let scheme = base.split("://").next().unwrap_or("https");
            return format!("{scheme}:{uri}");
        }
        return uri.to_string();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", "nepu.us/"));
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let origin = format!("{scheme}://{host}");
    if uri.starts_with('/') {
        return format!("{origin}{uri}");
    }
    let scheme_end = scheme.len() + 3;
    match base.rfind('/') {
        Some(i) if i >= scheme_end => format!("{}{uri}", &base[..=i]),
        _ => format!("{origin}/{uri}"),
    }
}

// ---------------------------------------------------------------------------
// Temp manifest naming + sweep (finding #10)
// ---------------------------------------------------------------------------

/// The per-user temp manifest dir: `%APPDATA%/media-hub/tmp/`.
pub fn tmp_manifest_dir() -> PathBuf {
    let appdata = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    tmp_manifest_dir_under(&appdata)
}

/// Pure join: `<appdata>/media-hub/tmp/`.
pub fn tmp_manifest_dir_under(appdata: &Path) -> PathBuf {
    appdata.join(crate::paths::APP_DIR).join("tmp")
}

/// Write a manifest string to `manifest_<ms>.m3u8` inside the temp dir.
pub fn write_temp_manifest(manifest: &str) -> Result<String, String> {
    write_temp_manifest_in(&tmp_manifest_dir(), manifest)
}

/// Write a manifest string to `manifest_<ms>.m3u8` inside `dir` (created if
/// missing). Returns the file path as a string.
pub fn write_temp_manifest_in(dir: &Path, manifest: &str) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create manifest tmp dir: {e}"))?;
    let path = dir.join(format!("manifest_{}.m3u8", now_ms()));
    std::fs::write(&path, manifest.as_bytes()).map_err(|e| format!("write manifest: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Delete the temp `.m3u8` a `data:`/NEPU job materialised, if `url` is one.
/// Ordinary http(s) URLs (and any path outside a `tmp` dir) are ignored.
pub fn cleanup_temp_manifest(url: &str) {
    if url.contains("://") {
        return;
    }
    let p = Path::new(url);
    if is_temp_manifest_path(p) {
        let _ = std::fs::remove_file(p);
    }
}

/// True when `p` looks like our temp manifest: parent dir named `tmp`, file
/// name starting `manifest_`, extension `.m3u8`.
fn is_temp_manifest_path(p: &Path) -> bool {
    p.file_name()
        .map(|n| n.to_string_lossy().starts_with("manifest_"))
        .unwrap_or(false)
        && p.extension()
            .map(|e| e.eq_ignore_ascii_case("m3u8"))
            .unwrap_or(false)
        && p.parent()
            .and_then(|d| d.file_name())
            .map(|d| d.to_string_lossy() == "tmp")
            .unwrap_or(false)
}

/// Remove temp manifests under `%APPDATA%/media-hub/tmp/` older than `max_age`.
/// A safety net (finding #10) for manifests whose job never reached a clean
/// `done`.
pub fn sweep_temp_manifests(max_age: Duration) {
    sweep_temp_manifests_in(&tmp_manifest_dir(), max_age);
}

/// Same as [`sweep_temp_manifests`] but against an explicit directory.
pub fn sweep_temp_manifests_in(dir: &Path, max_age: Duration) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().map(|e| e.eq_ignore_ascii_case("m3u8")).unwrap_or(false) {
            let old = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|age| age >= max_age)
                .unwrap_or(false);
            if old {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Minimal standard-alphabet base64 decoder (handles padding + whitespace).
pub fn decode_base64(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &c in s.as_bytes() {
        if c == b'=' {
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        let v = val(c)?;
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(data: &[u8]) -> String {
        const T: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                T[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                T[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    /// A fresh scratch dir (with a `tmp` leaf so cleanup_temp_manifest matches).
    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "galahub-dl-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let t = d.join("tmp");
        std::fs::create_dir_all(&t).unwrap();
        t
    }

    // ---- HLS data: URL materialisation --------------------------------

    #[test]
    fn non_data_url_passthrough() {
        let dir = scratch("passthrough");
        assert_eq!(
            materialize_data_url_in("https://x/y.m3u8", None, &dir).unwrap(),
            "https://x/y.m3u8"
        );
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn data_url_decodes_rewrites_and_validates() {
        let dir = scratch("data");
        let manifest = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key.bin\"\n#EXTINF:10,\n/ajax/hls/seg1.ts\n#EXTINF:10,\nhttps://cdn.example.com/seg2.ts\n";
        let data_url = format!(
            "data:application/vnd.apple.mpegurl;base64,{}",
            b64(manifest.as_bytes())
        );
        let path = materialize_data_url_in(&data_url, Some("https://nepu.us/"), &dir).unwrap();
        assert!(path.ends_with(".m3u8"), "path: {path}");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("#EXTM3U"));
        assert!(written.contains("URI=\"https://nepu.us/key.bin\""), "{written}");
        assert!(written.contains("https://nepu.us/ajax/hls/seg1.ts"), "{written}");
        assert!(written.contains("https://cdn.example.com/seg2.ts"), "{written}");
        cleanup_temp_manifest(&path);
        assert!(!Path::new(&path).exists(), "cleanup_temp_manifest removes it");
        cleanup_temp_manifest("https://nepu.us/x.m3u8");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn rejects_non_hls_data_url() {
        let dir = scratch("nonhls");
        let data_url = format!("data:text/plain;base64,{}", b64(b"hello world"));
        assert!(materialize_data_url_in(&data_url, None, &dir).is_err());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    // ---- quality mapping -----------------------------------------------

    #[test]
    fn quality_normalisation() {
        assert_eq!(normalize_quality(None).unwrap(), "best");
        assert_eq!(normalize_quality(Some("")).unwrap(), "best");
        assert_eq!(normalize_quality(Some("  BEST ")).unwrap(), "best");
        assert_eq!(normalize_quality(Some("720p")).unwrap(), "720p");
        assert_eq!(normalize_quality(Some("AUDIO")).unwrap(), "audio");
        assert!(normalize_quality(Some("4k")).is_err());
        assert!(normalize_quality(Some("garbage")).is_err());
    }

    #[test]
    fn quality_maps_to_format_selector() {
        assert_eq!(format_selector("720p").0, "bv*[height<=720]+ba/b[height<=720]");
        assert!(!format_selector("720p").1);
        assert_eq!(format_selector("1080p").0, "bv*[height<=1080]+ba/b[height<=1080]");
        assert_eq!(format_selector("480p").0, "bv*[height<=480]+ba/b[height<=480]");
        assert!(format_selector("audio").1);
        assert_eq!(format_selector("audio").0, "ba/b");
        assert_eq!(format_selector("best").0, "bv*+ba/b");
        assert!(!format_selector("best").1);
    }

    // ---- concurrency ----------------------------------------------------

    #[test]
    fn concurrent_fragments_validation() {
        assert!(validate_concurrent_fragments(1).is_ok());
        assert!(validate_concurrent_fragments(DEFAULT_CONCURRENT_FRAGMENTS).is_ok());
        assert!(validate_concurrent_fragments(MAX_CONCURRENT_FRAGMENTS).is_ok());
        assert!(validate_concurrent_fragments(0).is_err());
        assert!(validate_concurrent_fragments(MAX_CONCURRENT_FRAGMENTS + 1).is_err());
    }

    #[test]
    fn concurrent_jobs_validation() {
        assert!(validate_concurrent_jobs(MIN_CONCURRENT_JOBS).is_ok());
        assert!(validate_concurrent_jobs(DEFAULT_CONCURRENT_JOBS).is_ok());
        assert!(validate_concurrent_jobs(MAX_CONCURRENT_JOBS).is_ok());
        assert!(validate_concurrent_jobs(0).is_err());
        assert!(validate_concurrent_jobs(MAX_CONCURRENT_JOBS + 1).is_err());
    }

    #[test]
    fn per_job_fragments_splits_budget_without_multiplying() {
        assert_eq!(per_job_fragments(8, 1), 8);
        assert_eq!(per_job_fragments(8, 2), 4);
        assert_eq!(per_job_fragments(8, 4), 2);
        assert_eq!(per_job_fragments(1, 4), 1);
        assert_eq!(per_job_fragments(2, 4), 1);
        assert_eq!(per_job_fragments(8, 0), 8);
    }

    #[test]
    fn lone_job_keeps_full_fragment_budget() {
        assert_eq!(fragments_for_job(8, 0), 8);
        assert_eq!(fragments_for_job(DEFAULT_CONCURRENT_FRAGMENTS, 0), DEFAULT_CONCURRENT_FRAGMENTS);
        assert_eq!(fragments_for_job(8, 1), 4);
        assert_eq!(fragments_for_job(8, 3), 2);
        assert_eq!(fragments_for_job(1, 5), 1);
    }

    #[test]
    fn rate_limit_detection() {
        assert!(looks_rate_limited("ERROR: HTTP Error 429: Too Many Requests"));
        assert!(looks_rate_limited("[download] Got error: HTTP Error 429"));
        assert!(looks_rate_limited("...too many requests..."));
        assert!(!looks_rate_limited("ERROR: HTTP Error 404: Not Found"));
        assert!(!looks_rate_limited("ERROR: Unsupported URL"));
        assert!(!looks_rate_limited(""));
        // A bare byte count containing 429 must NOT trip the fallback (finding #11).
        assert!(!looks_rate_limited("[download]  429KiB at 1MiB/s"));
    }

    // ---- yt-dlp arg building --------------------------------------------

    fn has_arg(args: &[String], name: &str) -> bool {
        args.iter().any(|a| a == name)
    }

    fn arg_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(|s| s.as_str())
    }

    #[test]
    fn video_args_use_real_remux_and_keep_merge() {
        let args = build_download_args(false, "bv*+ba/b", 4, "out/%(title)s.%(ext)s");
        assert_eq!(arg_value(&args, "--remux-video"), Some("mkv"));
        assert_eq!(arg_value(&args, "--merge-output-format"), Some("mkv"));
        assert_eq!(arg_value(&args, "-f"), Some("bv*+ba/b"));
        assert_eq!(arg_value(&args, "-o"), Some("out/%(title)s.%(ext)s"));
        assert_eq!(arg_value(&args, "--concurrent-fragments"), Some("4"));
        assert!(!has_arg(&args, "-x"));
    }

    #[test]
    fn audio_args_extract_and_do_not_remux() {
        let args = build_download_args(true, "ba/b", 1, "out/%(title)s.%(ext)s");
        assert!(has_arg(&args, "-x"));
        assert_eq!(arg_value(&args, "--audio-format"), Some("m4a"));
        assert!(!has_arg(&args, "--remux-video"));
        assert!(!has_arg(&args, "--merge-output-format"));
        assert!(has_arg(&args, "--embed-metadata"));
    }

    #[test]
    fn args_embed_metadata_chapters_and_subs() {
        let args = build_download_args(false, "bv*+ba/b", 2, "t");
        assert!(has_arg(&args, "--embed-metadata"));
        assert!(has_arg(&args, "--embed-chapters"));
        assert!(has_arg(&args, "--write-subs"));
        assert!(has_arg(&args, "--embed-subs"));
        assert_eq!(arg_value(&args, "--convert-subs"), Some("srt"));
    }

    #[test]
    fn args_have_retry_filename_and_completion_flags() {
        let args = build_download_args(false, "bv*+ba/b", 8, "t");
        assert_eq!(arg_value(&args, "--file-access-retries"), Some("10"));
        assert_eq!(arg_value(&args, "--fragment-retries"), Some("10"));
        assert!(has_arg(&args, "--continue"));
        assert!(has_arg(&args, "--windows-filenames"));
        assert_eq!(arg_value(&args, "--trim-filenames"), Some("180"));
        assert!(has_arg(&args, "--no-quiet"));
        assert!(has_arg(&args, "--no-simulate"));
        assert!(args.iter().any(|a| a == "after_move:__MHFP__%(filepath)s"));
        assert!(args.iter().any(|a| a == "after_move:__MHDUR__%(duration)s"));
    }

    #[test]
    fn args_never_limit_rate() {
        for audio_only in [true, false] {
            let args = build_download_args(audio_only, "bv*+ba/b", 4, "t");
            assert!(!has_arg(&args, "--limit-rate"));
            assert!(!has_arg(&args, "-r"));
        }
    }

    #[test]
    fn default_args_never_enable_file_urls(/* A3-07 */) {
        // A plain download (the default builder) must NOT get --enable-file-urls.
        for audio_only in [true, false] {
            let args = build_download_args(audio_only, "bv*+ba/b", 4, "t");
            assert!(!has_arg(&args, "--enable-file-urls"), "{args:?}");
        }
        // An http(s) input via the input-aware builder also must not get it.
        let args = build_download_args_for_input("https://cdn.x/a.m3u8", false, "bv*+ba/b", 4, "t");
        assert!(!has_arg(&args, "--enable-file-urls"), "{args:?}");
    }

    #[test]
    fn local_input_args_enable_file_urls(/* A3-07 */) {
        assert!(input_needs_file_urls("file:///C:/tmp/manifest_1.m3u8"));
        assert!(input_needs_file_urls("C:/tmp/manifest_1.m3u8"));
        assert!(input_needs_file_urls("D:\\tv\\local.m3u8"));
        assert!(!input_needs_file_urls("https://cdn.x/a.m3u8"));
        assert!(!input_needs_file_urls(""));
        // NEPU's temp manifest is passed as a path -> it keeps the flag.
        let args = build_download_args_for_input(
            "C:/Users/x/AppData/Roaming/media-hub/tmp/manifest_1.m3u8",
            false,
            "bv*+ba/b",
            4,
            "t",
        );
        assert!(has_arg(&args, "--enable-file-urls"), "{args:?}");
        // Otherwise the local-input builder is identical to the default one.
        let local = build_download_args_for_input("C:/a.m3u8", false, "bv*+ba/b", 3, "t");
        let default = build_download_args(false, "bv*+ba/b", 3, "t");
        let stripped: Vec<String> = local.iter().filter(|a| *a != "--enable-file-urls").cloned().collect();
        assert_eq!(stripped, default);
    }

    #[test]
    fn ytdlp_input_rejects_option_looking_values() {
        assert!(validate_ytdlp_input("--config-locations=http://x/y").is_err());
        assert!(validate_ytdlp_input("-J").is_err());
        assert!(validate_ytdlp_input("   -o /etc/x").is_err());
        assert!(validate_ytdlp_input("https://x/y.m3u8").is_ok());
        assert!(validate_ytdlp_input("file:///C:/a/b.m3u8").is_ok());
        assert!(validate_ytdlp_input("   ").is_err());
    }

    // ---- completion truncation check ------------------------------------

    #[test]
    fn verify_duration_is_best_effort() {
        assert!(verify_duration(None, Some(10.0)).is_ok());
        assert!(verify_duration(Some(10.0), None).is_ok());
        assert!(verify_duration(None, None).is_ok());
        assert!(verify_duration(Some(0.0), Some(5.0)).is_ok());
        assert!(verify_duration(Some(f64::NAN), Some(5.0)).is_ok());
        assert!(verify_duration(Some(100.0), Some(99.0)).is_ok());
        assert!(verify_duration(Some(10.0), Some(11.5)).is_ok());
        let err = verify_duration(Some(600.0), Some(45.0)).unwrap_err();
        assert!(err.contains("truncated"), "msg: {err}");
    }

    // ---- disk-space guard ------------------------------------------------

    #[test]
    fn disk_guard_blocks_when_low_and_passes_when_ample() {
        let gib = 1024 * 1024 * 1024u64;
        let err = check_disk_space(2 * gib, MIN_FREE_BYTES).unwrap_err();
        assert!(err.contains("not enough disk space"), "msg: {err}");
        assert!(check_disk_space(MIN_FREE_BYTES, MIN_FREE_BYTES).is_ok());
        assert!(check_disk_space(500 * gib, MIN_FREE_BYTES).is_ok());
    }

    // ---- yt-dlp output parsing -------------------------------------------

    #[test]
    fn parse_progress_reads_pct_speed_eta() {
        let (pct, speed, eta) =
            parse_progress("14.2% of 218.53KiB at 3.19MiB/s ETA 00:00").unwrap();
        assert!((pct - 14.2).abs() < 1e-9);
        assert_eq!(speed.as_deref(), Some("3.19MiB/s"));
        assert_eq!(eta.as_deref(), Some("00:00"));
        // Finished line: no ETA.
        let (pct, speed, eta) =
            parse_progress("100% of 218.53KiB in 00:00:00 at 1.01MiB/s").unwrap();
        assert!((pct - 100.0).abs() < 1e-9);
        assert_eq!(speed.as_deref(), Some("1.01MiB/s"));
        assert_eq!(eta, None);
        // Not a progress line.
        assert!(parse_progress("[download] Destination: a.mkv").is_none());
        assert!(parse_progress("").is_none());
    }

    #[test]
    fn last_error_line_prefers_error_line() {
        let err = "WARNING: something\n[download] Got error: HTTP Error 429\nrandom\nERROR: Unsupported URL: https://x\n";
        assert_eq!(
            last_error_line(err).as_deref(),
            Some("Unsupported URL: https://x")
        );
        // No ERROR: prefix -> last non-empty line.
        assert_eq!(
            last_error_line("first\n\nlast line  \n\n").as_deref(),
            Some("last line")
        );
        assert_eq!(last_error_line("   \n\n"), None);
    }

    #[test]
    fn label_from_url_uses_host_or_falls_back() {
        assert_eq!(label_from_url("https://cdn.example.com/a/b.m3u8?x=1"), "cdn.example.com");
        assert_eq!(label_from_url("file:///C:/a/b.m3u8"), "file:///C:/a/b.m3u8");
        assert_eq!(label_from_url("C:/a/b.m3u8"), "C:/a/b.m3u8");
    }

    // ---- HLS URI resolution ----------------------------------------------

    #[test]
    fn resolve_uri_handles_root_relative_and_protocol_relative() {
        let base = "https://nepu.us/watch/123/";
        assert_eq!(resolve_uri(base, "/key.bin"), "https://nepu.us/key.bin");
        assert_eq!(resolve_uri(base, "seg1.ts"), "https://nepu.us/watch/123/seg1.ts");
        assert_eq!(resolve_uri(base, "https://cdn.x/s.ts"), "https://cdn.x/s.ts");
        assert_eq!(resolve_uri(base, "//cdn.x/s.ts"), "https://cdn.x/s.ts");
        assert_eq!(resolve_uri(base, "data:text/plain,hi"), "data:text/plain,hi");
        assert_eq!(resolve_uri("https://nepu.us", "seg1.ts"), "https://nepu.us/seg1.ts");
    }

    #[test]
    fn rewrite_hls_manifest_handles_utf8_uri_attrs() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"ключи/key.bin\"\n#EXTINF:10,\nseg-é.ts\n";
        let out = rewrite_hls_manifest(text, "https://nepu.us/hls/");
        assert!(out.contains("URI=\"https://nepu.us/hls/ключи/key.bin\""), "{out}");
        assert!(out.contains("https://nepu.us/hls/seg-é.ts"), "{out}");
        // Absolute URIs stay untouched; tag lines with no URI= pass through.
        let unchanged = rewrite_hls_manifest("#EXT-X-VERSION:3\nhttps://cdn.x/s.ts\n", "https://nepu.us/");
        assert!(unchanged.contains("https://cdn.x/s.ts"));
        assert!(unchanged.contains("#EXT-X-VERSION:3"));
    }

    // ---- temp manifest naming + sweep ------------------------------------

    #[test]
    fn tmp_manifest_dir_joins_app_dir_and_tmp() {
        let p = tmp_manifest_dir_under(Path::new("C:/Users/x/AppData/Roaming"));
        assert_eq!(p, PathBuf::from("C:/Users/x/AppData/Roaming").join("media-hub").join("tmp"));
    }

    #[test]
    fn temp_manifest_write_and_age_sweep() {
        let dir = scratch("sweep");
        let path = write_temp_manifest_in(&dir, "#EXTM3U\n").unwrap();
        let p = PathBuf::from(&path);
        assert!(p.file_name().unwrap().to_string_lossy().starts_with("manifest_"));
        assert!(p.exists());
        // A .m3u8 file not named manifest_* is ignored by cleanup_temp_manifest.
        let other = dir.join("keep.m3u8");
        std::fs::write(&other, "x").unwrap();
        cleanup_temp_manifest(other.to_str().unwrap());
        assert!(other.exists());
        // max_age = 0 -> everything m3u8 in dir is swept (mtime is in the past).
        sweep_temp_manifests_in(&dir, Duration::from_secs(0));
        assert!(!p.exists());
        assert!(!other.exists());
        // A huge max_age keeps the file.
        let path2 = write_temp_manifest_in(&dir, "#EXTM3U\n").unwrap();
        sweep_temp_manifests_in(&dir, Duration::from_secs(86_400));
        assert!(Path::new(&path2).exists());
        assert!(Path::new(&path2).parent().unwrap().file_name().unwrap() == "tmp");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn decode_base64_roundtrips_and_rejects_garbage() {
        let data = b"#EXTM3U\n#EXTINF:10,\nseg.ts\n";
        assert_eq!(decode_base64(&b64(data)).unwrap(), data.to_vec());
        // Whitespace tolerated, padding stops decoding.
        assert_eq!(decode_base64(" aGVs\n bG8= ").unwrap(), b"hello".to_vec());
        assert_eq!(decode_base64("").unwrap(), Vec::<u8>::new());
        assert!(decode_base64("not*base64").is_none());
    }

    // ---- auto-cleanup candidate selection --------------------------------

    fn test_db_with_library() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE library_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 kind TEXT NOT NULL DEFAULT 'video',
                 added_at INTEGER NOT NULL,
                 last_played_at INTEGER,
                 favourite INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
        conn
    }

    fn insert_row(conn: &rusqlite::Connection, path: &str, title: &str, kind: &str, played: Option<i64>) {
        conn.execute(
            "INSERT INTO library_items (path, title, kind, added_at, last_played_at)
             VALUES (?1, ?2, ?3, 0, ?4)",
            rusqlite::params![path, title, kind, played],
        )
        .unwrap();
    }

    #[test]
    fn cleanup_selects_only_stale_played_downloads() {
        let conn = test_db_with_library();
        let now = 1_000_000_000i64;
        let day = 86_400i64;
        insert_row(&conn, "C:/dl/old.mkv", "Old", "downloaded", Some(now - 45 * day));
        insert_row(&conn, "C:/dl/recent.mkv", "Recent", "downloaded", Some(now - 5 * day));
        insert_row(&conn, "C:/dl/unplayed.mkv", "Unplayed", "downloaded", None);
        insert_row(&conn, "C:/movies/local.mkv", "Local", "local", Some(now - 90 * day));

        let got = cleanup_candidates(&conn, now, CLEANUP_MAX_AGE_SECS).unwrap();
        assert_eq!(got.len(), 1, "candidates: {got:?}");
        assert_eq!(got[0].title, "Old");
        assert_eq!(got[0].path, "C:/dl/old.mkv");
        assert!(!got.iter().any(|c| c.title == "Unplayed"));
        assert!(!got.iter().any(|c| c.title == "Recent"));
    }

    #[test]
    fn cleanup_boundary_is_strictly_older_than_max_age() {
        let conn = test_db_with_library();
        let now = 1_000_000_000i64;
        insert_row(&conn, "C:/dl/edge.mkv", "Edge", "downloaded", Some(now - CLEANUP_MAX_AGE_SECS));
        let got = cleanup_candidates(&conn, now, CLEANUP_MAX_AGE_SECS).unwrap();
        assert!(got.is_empty(), "boundary row should not be selected: {got:?}");
        insert_row(&conn, "C:/dl/edge2.mkv", "Edge2", "downloaded", Some(now - CLEANUP_MAX_AGE_SECS - 1));
        let got = cleanup_candidates(&conn, now, CLEANUP_MAX_AGE_SECS).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].title, "Edge2");
    }

    #[test]
    fn cleanup_never_selects_a_favourited_download() {
        let conn = test_db_with_library();
        let now = 1_000_000_000i64;
        let day = 86_400i64;
        insert_row(&conn, "C:/dl/fav.mkv", "Favourited", "downloaded", Some(now - 400 * day));
        conn.execute(
            "UPDATE library_items SET favourite = 1 WHERE path = 'C:/dl/fav.mkv'",
            [],
        )
        .unwrap();
        insert_row(&conn, "C:/dl/plain.mkv", "Plain", "downloaded", Some(now - 45 * day));

        let got = cleanup_candidates(&conn, now, CLEANUP_MAX_AGE_SECS).unwrap();
        assert_eq!(got.len(), 1, "candidates: {got:?}");
        assert_eq!(got[0].title, "Plain");
        assert!(!got.iter().any(|c| c.title == "Favourited"));
    }
}
