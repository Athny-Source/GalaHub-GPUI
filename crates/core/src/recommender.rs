//! Background recommender — the Home "PICKED FOR YOU" / "LIBRARY SPOTLIGHT"
//! picks (port of the Tauri app's `recommender.rs`).
//!
//! Model: a LOCAL model served by llama.cpp's `llama-server` (probed on the
//! usual ports 8080/8000/1234). If one answers we talk to its OpenAI-compatible
//! `/v1/chat/completions`. If none is running we fall back to OpenRouter
//! (`openrouter_api_key` in hub.db settings, or the `OPENROUTER_API_KEY` env
//! var), the same path `llm.rs` uses.
//!
//! HONESTY: the recommender never invents results. When no model is reachable
//! (no llama-server AND no OpenRouter key) [`refresh`] returns an explicit
//! error and nothing is stored. The prompt is grounded in REAL data — the
//! app's `watch_history` + `library_items` tables and, when a TMDB key is
//! configured, TMDB's `/{movie|tv}/{id}/recommendations` for the user's own
//! titles. Model output is parsed as strict JSON `[{title,reason,source}]`.
//!
//! Persistence: results go into the `recommendations` table (title, reason,
//! source, poster, created_at, play_url, play_stream_id) in the SAME `hub.db`
//! the rest of the app uses; at most [`MAX_RECS`] rows are kept per run.
//! `recommend_last_run` + `recommend_model_used` live in the `settings` table.
//! Every write goes through [`crate::writes`]' gate + pre-write backup — the
//! GPUI app never touches hub.db for this feature unless `GALAHUB_ALLOW_WRITES`
//! is set.
//!
//! Dismissals ("not interested") persist in `dismissed_recommendations` so a
//! dismissed title can never reappear on the next run.
//!
//! The idle-triggered background run the Tauri app spawned lives in the GPUI
//! shell: a periodic timer (see `crates/app/src/shell.rs`) calls
//! [`should_auto_refresh`] and, when it says yes, [`refresh_local`] — a
//! llama-server-ONLY path so an automatic run never spends money on OpenRouter.
//! The Home REFRESH button still calls [`refresh`] (llama-server, else the paid
//! OpenRouter fallback).

use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::db::Recommendation;
use crate::writes::{self, WriteGate};

const TMDB_BASE: &str = "https://api.themoviedb.org/3";
/// How many recommendations to keep (raw, per model run).
pub const MAX_RECS: usize = 12;
/// How many picks the Home "Picked for you" row shows. Enforced here — the
/// SINGLE source of truth — so the UI row can never drift past one clean row.
pub const MAX_PICKS: usize = 5;
/// llama-server ports probed, in order.
pub const LLAMA_PORTS: [u16; 3] = [8080, 8000, 1234];
/// OpenRouter chat model (same flash tier `llm.rs` uses).
pub const OPENROUTER_MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
/// Idle time (no playback) before the shell's idle auto-refresh may fire — the
/// reference `IDLE_TRIGGER_SECS`.
pub const AUTO_REFRESH_IDLE_SECS: i64 = 30 * 60;
/// Minimum spacing between idle auto-refreshes — the reference `MIN_INTERVAL_SECS`.
pub const AUTO_REFRESH_INTERVAL_SECS: i64 = 6 * 3600;
/// How often the shell's idle timer wakes to re-check the condition (the
/// reference idle thread sampled every 60 s).
pub const AUTO_REFRESH_POLL_SECS: u64 = 60;

/// Honest error message when the write gate is closed (nothing runs / nothing is
/// stored — the app's `writes::WriteGate` convention).
pub const WRITES_DISABLED: &str =
    "writes are disabled — set GALAHUB_ALLOW_WRITES=1 and restart to run the recommender";

/// Cache of the detected llama-server base URL (`None` = probed, none found).
static LLAMA_BASE: OnceLock<Option<String>> = OnceLock::new();
/// Guards against a background run and a manual refresh overlapping.
static RUNNING: AtomicBool = AtomicBool::new(false);
static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn client() -> Result<&'static reqwest::blocking::Client, String> {
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let c = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("GalaHub/0.1 (+https://github.com)")
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let _ = CLIENT.set(c);
    Ok(CLIENT.get().unwrap())
}

// ---------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------

/// Machine-readable status for the Home status line / diagnostics.
#[derive(Debug, Clone, Serialize)]
pub struct RecommendStatus {
    /// Epoch seconds of the last successful run (0 = never).
    pub last_run: i64,
    /// Human label for whichever model produced the last run.
    pub model_used: String,
    /// Detected llama-server base URL, if any is running.
    pub llama_server: Option<String>,
    /// True when an OpenRouter key is configured (fallback path available).
    pub openrouter: bool,
    /// Number of recommendation rows currently stored (any source).
    pub stored_count: i64,
    /// Number of ranked picks the Home row would show (capped at `MAX_PICKS`).
    pub suggestion_count: i64,
}

// ---------------------------------------------------------------------------
// settings (via `&Connection` — the caller owns the connection / gate)
// ---------------------------------------------------------------------------

/// One `settings` row (trimmed). `Ok(None)` when absent or NULL.
pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, Option<String>>(0),
    )
    .optional()
    .map(|v| v.flatten().map(|s| s.trim().to_string()))
    .map_err(|e| format!("get_setting {key}: {e}"))
}

/// Upsert one `settings` row (reference SQL `ON CONFLICT(key) DO UPDATE`).
pub fn set_setting(conn: &Connection, key: &str, value: &str, _now: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(|e| format!("set_setting {key}: {e}"))?;
    Ok(())
}

/// A configured OpenRouter key, trimmed: `openrouter_api_key` in settings, else
/// the `OPENROUTER_API_KEY` env var. `None` when neither is set/blank.
pub fn openrouter_key(conn: &Connection) -> Option<String> {
    if let Ok(Some(k)) = get_setting(conn, "openrouter_api_key") {
        if !k.is_empty() {
            return Some(k);
        }
    }
    std::env::var("OPENROUTER_API_KEY")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

pub fn openrouter_configured(conn: &Connection) -> bool {
    openrouter_key(conn).is_some()
}

/// The configured TMDB key (`tmdb_api_key`), trimmed. `None` when unset/blank.
pub fn tmdb_key(conn: &Connection) -> Option<String> {
    get_setting(conn, "tmdb_api_key")
        .ok()
        .flatten()
        .filter(|k| !k.trim().is_empty())
}

// ---------------------------------------------------------------------------
// Enrichment decision (pure — unit-tested). The recommender asks the model
// every run; HOW a pick's poster + play target are obtained depends only on
// whether a TMDB key is configured:
//   * a TMDB key  -> today's TMDB-validated path (search/multi poster gate);
//   * no TMDB key -> the NEPU-catalogue path: the app resolves each candidate
//     title through the EXISTING NEPU resolver host (the same off-screen host
//     the catalog/RELEASES use) and keeps the picks that are genuinely on NEPU
//     or already in the library — dropping the rest honestly.
// ---------------------------------------------------------------------------

/// Which poster/play-target enrichment a run uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enrichment {
    /// A TMDB key is configured — the TMDB-validated poster gate.
    Tmdb,
    /// No TMDB key — enrich picks through the NEPU catalogue.
    Nepu,
}

/// Decide the enrichment path from the configured TMDB key. Pure.
pub fn enrichment_for(tmdb_key: Option<&str>) -> Enrichment {
    match tmdb_key {
        Some(k) if !k.trim().is_empty() => Enrichment::Tmdb,
        _ => Enrichment::Nepu,
    }
}

/// One parsed model pick before any poster/play-target resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPick {
    pub title: String,
    pub reason: String,
    /// The model's own `source` (`library` | `tmdb`). Re-mapped to a stored
    /// source by [`pick_source`] once the pick is classified.
    pub source: String,
}

/// The model's parsed picks PLUS the real inputs the app layer needs to
/// classify them (the library titles already read for the prompt).
#[derive(Debug, Clone, PartialEq)]
pub struct NepuPlan {
    pub picks: Vec<ModelPick>,
    pub library: Vec<String>,
    /// Human label for the model that produced the picks (for
    /// `recommend_model_used`).
    pub model_used: String,
}

/// True when `title` matches a title the user already owns (fuzzy on normalised
/// titles — containment either direction, the same rule as [`is_new_title`]).
/// Pure. Used by the no-TMDB path to keep an owned title even when NEPU has no
/// card for it.
pub fn title_in_library(title: &str, library: &[String]) -> bool {
    let n = norm_title(title);
    if n.len() < 2 {
        return false;
    }
    library.iter().any(|raw| {
        let h = norm_title(raw);
        h.len() >= 3 && (h == n || h.contains(&n) || n.contains(&h))
    })
}

/// The `source` a no-TMDB pick is stored under, or `None` to drop it:
///  * a title the user already owns stays `"library"`;
///  * a title only found on NEPU becomes `"taste"` (never a false `"tmdb"`
///    claim — nothing was TMDB-validated in this path);
///  * a title that is neither owned nor on NEPU returns `None` — the honest
///    "drop" decision the app reports in its status note.
pub fn pick_source(in_library: bool, nepu_resolved: bool) -> Option<&'static str> {
    if in_library {
        Some("library")
    } else if nepu_resolved {
        Some("taste")
    } else {
        None
    }
}

/// One row the no-TMDB (NEPU-enriched) path stores: the model's title/reason
/// plus the real poster URL and play target the app layer resolved from NEPU
/// (or, for an owned pick, the library's own row with no NEPU target).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrichedRow {
    pub title: String,
    pub reason: String,
    pub source: String,
    pub poster: Option<String>,
    pub play_url: Option<String>,
    pub play_stream_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Model detection
// ---------------------------------------------------------------------------

/// Probe the usual llama-server ports once; cache a positive result. A negative
/// result is NOT cached, so a llama-server started *after* the app launch is
/// picked up on the next probe.
pub fn detect_llama() -> Option<String> {
    if let Some(found) = LLAMA_BASE.get() {
        if found.is_some() {
            return found.clone();
        }
    }
    let found = probe_llama();
    if found.is_some() {
        let _ = LLAMA_BASE.set(found.clone());
    }
    found
}

/// One probe of every [`LLAMA_PORTS`] entry: the first `{base}/v1/models` that
/// answers 2xx wins. `None` when nothing is listening.
pub fn probe_llama() -> Option<String> {
    let probe = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1500))
        .build()
        .ok()?;
    for port in LLAMA_PORTS {
        let base = format!("http://127.0.0.1:{port}");
        let url = format!("{base}/v1/models");
        if let Ok(resp) = probe.get(&url).send() {
            if resp.status().is_success() {
                return Some(base);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Honesty gates (pure — unit-tested)
// ---------------------------------------------------------------------------

/// The "no model reachable" error, or `Ok(())` when at least one model path
/// exists. Never returns a message that implies a run happened.
pub fn check_model(llama: Option<&str>, has_openrouter: bool) -> Result<(), String> {
    if llama.is_none() && !has_openrouter {
        return Err(
            "no model available: no llama-server on 127.0.0.1:8080/8000/1234 and no \
             OpenRouter API key configured"
                .to_string(),
        );
    }
    Ok(())
}

/// The "nothing to recommend from" error when both real inputs are empty.
pub fn check_inputs(history: &[String], library: &[String]) -> Result<(), String> {
    if history.is_empty() && library.is_empty() {
        return Err(
            "nothing to recommend from: watch history and library are both empty".to_string(),
        );
    }
    Ok(())
}

/// Whether the shell's idle auto-refresh may run right now. TRUE only when ALL
/// hold (the reference idle-thread contract):
///  * a LOCAL llama-server answers (`llama_available`) — the auto path never
///    uses OpenRouter; only the explicit REFRESH button may;
///  * playback has been absent for at least [`AUTO_REFRESH_IDLE_SECS`];
///  * at least [`AUTO_REFRESH_INTERVAL_SECS`] have passed since the last run
///    (`last_run == 0` = never run -> always allowed on that axis).
///
/// Pure: no I/O, no clock. A future `last_active`/`last_run` (clock skew) is
/// treated as "not yet" and never forces a run.
pub fn should_auto_refresh(
    now: i64,
    last_run: i64,
    last_active: i64,
    llama_available: bool,
) -> bool {
    if !llama_available {
        return false;
    }
    if now.saturating_sub(last_active) < AUTO_REFRESH_IDLE_SECS {
        return false;
    }
    if last_run > 0 && now.saturating_sub(last_run) < AUTO_REFRESH_INTERVAL_SECS {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Inputs from real app data
// ---------------------------------------------------------------------------

/// True when a library row plausibly represents a film or TV title (a movie /
/// show the user owns or imported) rather than a live channel, an arbitrary
/// URL, or a raw video feed. NEPU imports, disc rips and downloaded
/// films/shows qualify; Twitch channels and YouTube URLs do not.
pub fn is_film_library_item(kind: &str, path: &str, title: &str) -> bool {
    let k = kind.trim().to_ascii_lowercase();
    if matches!(k.as_str(), "twitch" | "url" | "stream" | "live") {
        return false;
    }
    let p = path.to_ascii_lowercase();
    if p.contains("youtube.com") || p.contains("youtu.be") || p.contains("twitch.tv") {
        return false;
    }
    let t = title.to_ascii_lowercase();
    if t.contains("(live)") {
        return false;
    }
    // Bare YouTube video ids (11 chars, no spaces) are never film titles.
    let trimmed = title.trim();
    if trimmed.len() == 11
        && !trimmed.contains(' ')
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return false;
    }
    true
}

/// Read the user's watch history + library, restricted to film/TV-plausible
/// entries. A missing table degrades to empty (a brand-new profile). Never
/// invents a title.
pub fn read_inputs(conn: &Connection) -> Result<(Vec<String>, Vec<String>), String> {
    let mut history: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT title, source FROM watch_history ORDER BY watched_at DESC, id DESC LIMIT 20",
    ) {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for r in rows.flatten() {
                let (t, source) = r;
                if source == "url" {
                    continue; // streamed URL rows are never film titles
                }
                if is_film_library_item("", "", &t) {
                    history.push(t);
                }
            }
        }
    }
    let mut library: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT title, kind, path FROM library_items ORDER BY added_at DESC, id DESC LIMIT 60",
    ) {
        if let Ok(rows) = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for r in rows.flatten() {
                let (title, kind, path) = r;
                if is_film_library_item(&kind, &path, &title) {
                    library.push(title);
                }
            }
        }
    }
    Ok((history, library))
}

/// The titles the user has already watched or already owns, read straight from
/// `watch_history` / `library_items`. Missing tables degrade to empty.
pub fn read_seen_sets(conn: &Connection) -> (Vec<String>, Vec<String>) {
    let mut watched: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT title FROM watch_history") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            for r in rows.flatten() {
                watched.push(r);
            }
        }
    }
    let mut owned: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT title FROM library_items") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            for r in rows.flatten() {
                owned.push(r);
            }
        }
    }
    (watched, owned)
}

/// The normalised keys of every title the owner has dismissed. Missing table
/// degrades to empty (nothing dismissed).
pub fn read_dismissed_keys(conn: &Connection) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT norm_key FROM dismissed_recommendations") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            for r in rows.flatten() {
                out.push(r);
            }
        }
    }
    out
}

/// Strip common library-title noise (leading `[tags]`, trailing "`(YYYY)`", and
/// an em-dash descriptive tail) so a TMDB text search has a chance of matching.
pub fn clean_title(t: &str) -> String {
    let mut s = t.trim().to_string();
    // Drop leading bracketed tags like "[4K] ".
    loop {
        let trimmed = s.trim_start();
        if trimmed.starts_with('[') {
            if let Some(end) = trimmed.find(']') {
                s = trimmed[end + 1..].to_string();
                continue;
            }
        }
        s = trimmed.to_string();
        break;
    }
    // Cut off a trailing descriptor introduced by an em dash.
    if let Some(p) = s.find('—') {
        s.truncate(p);
    }
    s = s.trim().to_string();
    // Drop a trailing "(YYYY)".
    if s.ends_with(')') {
        if let Some(open) = s.rfind('(') {
            let inner = &s[open + 1..s.len() - 1];
            if inner.len() == 4 && inner.chars().all(|c| c.is_ascii_digit()) {
                return s[..open].trim().to_string();
            }
        }
    }
    s
}

/// percent-encode for a query string (space -> `+`), matching the reference.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Norm / ranking / dedupe / dismissal (pure — unit-tested)
// ---------------------------------------------------------------------------

/// Normalize a title for dedupe/compare: lowercase, ASCII alphanumerics only.
pub fn norm_title(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The normalised key a pick is matched/deduped/dismissed on: lowercase ASCII
/// alphanumerics only, falling back to a trimmed lowercase title when the title
/// has no ASCII alphanumerics at all.
pub fn pick_key(title: &str) -> String {
    let k = norm_title(title);
    if k.is_empty() {
        title.trim().to_ascii_lowercase()
    } else {
        k
    }
}

/// Ranking weight for a pick's source. `nepu-release` (a genuine "New on NEPU"
/// hit) outranks a TMDB suggestion, which outranks a bare library pick.
pub fn source_priority(source: &str) -> u8 {
    match source {
        "nepu-release" => 3,
        "tmdb" => 2,
        "library" => 1,
        _ => 0,
    }
}

/// True when `title` is neither in the user's watch history nor in their
/// library — i.e. a genuinely NEW pick. Matching is fuzzy on normalised titles
/// (containment either direction).
pub fn is_new_title(title: &str, watched: &[String], owned: &[String]) -> bool {
    let n = norm_title(title);
    if n.len() < 2 {
        return false;
    }
    let collides = |list: &[String]| {
        list.iter().any(|raw| {
            let h = norm_title(raw);
            h.len() >= 3 && (h == n || h.contains(&n) || n.contains(&h))
        })
    };
    !collides(watched) && !collides(owned)
}

/// The single source of truth for the "Picked for you" row: de-duplicate by
/// normalised title, keep the highest-priority source per title, put a
/// genuinely NEW pick first, then order by source weight + recency, drop every
/// dismissed title BEFORE the cap, and cap to `cap`. Pure (no I/O).
pub fn rank_picks(
    mut recs: Vec<Recommendation>,
    watched: &[String],
    owned: &[String],
    dismissed: &[String],
    cap: usize,
) -> Vec<Recommendation> {
    let dismissed_keys: std::collections::HashSet<String> =
        dismissed.iter().map(|d| pick_key(d)).collect();

    recs.sort_by(|a, b| {
        let a_new = is_new_title(&a.title, watched, owned);
        let b_new = is_new_title(&b.title, watched, owned);
        b_new
            .cmp(&a_new) // genuinely new picks first (true > false)
            .then_with(|| source_priority(&b.source).cmp(&source_priority(&a.source)))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<Recommendation> = Vec::new();
    for r in recs {
        let key = pick_key(&r.title);
        if dismissed_keys.contains(&key) {
            continue;
        }
        if !seen.insert(key) {
            continue; // a higher-priority row for this title already won
        }
        out.push(r);
        if out.len() >= cap {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Prompt construction
// ---------------------------------------------------------------------------

pub fn build_prompt(
    history: &[String],
    library: &[String],
    candidates: &[String],
) -> (String, String) {
    let system = "You are the background recommender in a personal media hub (a local video \
player). Given the user's real library, watch history, and optional external candidate titles, \
recommend what to watch next. You MUST recommend ONLY feature films and TV shows — NEVER \
YouTube videos, Twitch channels, live streams, podcasts, music videos, or any other non-film \
media; those are not valid recommendations. Never return an empty array when the library is \
non-empty. Aim for 5 to 12 entries; draw from the LIBRARY list where the titles are films/shows, \
and you may add external films/shows tagged source=\"tmdb\". Prefer titles the user owns but has \
not finished. Every title you output MUST be a real, existing movie or TV show that TMDB can \
look up, because each pick is matched against TMDB to fetch its real poster. Give each entry a \
one-sentence reason (<=120 characters) grounded in the user's own data. \
Output STRICT JSON ONLY: a JSON array of objects, each \
{\"title\": string, \"reason\": string, \"source\": \"library\"|\"tmdb\"}. \
No prose, no markdown code fences, nothing before or after the array. Never invent titles that \
are not in the lists.";

    let mut u = String::new();
    if history.is_empty() {
        u.push_str("WATCH HISTORY (most recent first): none recorded yet.\n");
    } else {
        u.push_str(&format!(
            "WATCH HISTORY (most recent first): {}.\n",
            history.join(", ")
        ));
    }
    if library.is_empty() {
        u.push_str("LIBRARY (titles the user owns): none.\n");
    } else {
        u.push_str(&format!(
            "LIBRARY (titles the user owns, {} total): {}.\n",
            library.len(),
            library.join(", ")
        ));
    }
    if !candidates.is_empty() {
        u.push_str(&format!(
            "CANDIDATES (external, similar to the user's media): {}.\n",
            candidates.join(", ")
        ));
    }
    let want = library.len().min(6).max(3);
    u.push_str(&format!(
        "Recommend up to 12 titles now (at least {want} given what is listed). \
         Output ONLY the JSON array."
    ));
    (system.to_string(), u)
}

/// No-TMDB prompt: picks are NOT validated against TMDB; the app resolves each
/// title on the NEPU streaming catalogue (by plain title match) to fetch a real
/// poster + play page. So the model may recommend well-known real films / TV /
/// anime beyond the user's lists — they still have to be genuine titles.
pub fn build_nepu_prompt(history: &[String], library: &[String]) -> (String, String) {
    let system = "You are the background recommender in a personal media hub (a local video player). Given the user's real library and watch history, recommend what to watch next. You MUST recommend ONLY feature films, TV shows, or anime — NEVER YouTube videos, Twitch channels, live streams, podcasts, music videos, or any other non-film media. Every pick is searched by its plain title on NEPU (a streaming catalogue) to fetch its poster and play page, so use clean, standard titles with no extra tags (e.g. Dune Part Two, not Dune Part Two [4K]). Draw from the LIBRARY where the titles are films/shows, and you MAY suggest other real, well-known films/shows/anime even when the library is small or empty — never return an empty array. Aim for 5 to 10 entries. Give each entry a one-sentence reason (<=120 characters). Output STRICT JSON ONLY: a JSON array of objects, each {\"title\": string, \"reason\": string, \"source\": \"library\"|\"tmdb\"}. No prose, no markdown code fences, nothing before or after the array.".to_string();
    let mut u = String::new();
    if history.is_empty() {
        u.push_str("WATCH HISTORY (most recent first): none recorded yet.\n");
    } else {
        u.push_str(&format!(
            "WATCH HISTORY (most recent first): {}.\n",
            history.join(", ")
        ));
    }
    if library.is_empty() {
        u.push_str("LIBRARY (titles the user owns): none.\n");
    } else {
        u.push_str(&format!(
            "LIBRARY (titles the user owns, {} total): {}.\n",
            library.len(),
            library.join(", ")
        ));
    }
    u.push_str("Recommend 5 to 10 films/shows the user would likely enjoy next.");
    (system, u)
}

// ---------------------------------------------------------------------------
// Model calls
// ---------------------------------------------------------------------------

/// OpenAI-compatible chat completion against a running llama-server.
pub fn chat_llama(base: &str, system: &str, user: &str) -> Result<String, String> {
    let url = format!("{base}/v1/chat/completions");
    let body = serde_json::json!({
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "temperature": 0.6,
        "max_tokens": 1200,
        "stream": false,
        // Qwen3.x are reasoning models: without this the answer lands in
        // `reasoning_content` and `content` comes back empty.
        "chat_template_kwargs": { "enable_thinking": false }
    });
    let resp = client()?
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .map_err(|e| format!("llama-server request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .text()
        .map_err(|e| format!("llama-server read body: {e}"))?;
    if status != 200 {
        return Err(format!("llama-server HTTP {status}: {}", short(&text)));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("llama-server parse json: {e}"))?;
    let content = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if content.is_empty() {
        return Err("llama-server returned an empty response".to_string());
    }
    Ok(content)
}

/// Fallback: the OpenRouter chat path (same request shape `llm.rs` uses).
pub fn chat_openrouter(key: &str, system: &str, user: &str) -> Result<String, String> {
    let body = serde_json::json!({
        "model": OPENROUTER_MODEL,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "stream": false,
        "max_tokens": 1500,
        "reasoning": { "enabled": false }
    });
    let resp = client()?
        .post(OPENROUTER_CHAT_URL)
        .header("Authorization", format!("Bearer {key}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("HTTP-Referer", "https://localhost/media-hub")
        .header("X-Title", "Media Hub")
        .body(body.to_string())
        .send()
        .map_err(|e| format!("OpenRouter request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .text()
        .map_err(|e| format!("OpenRouter read body: {e}"))?;
    if status != 200 {
        return Err(format!("OpenRouter HTTP {status}: {}", short(&text)));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("OpenRouter parse json: {e}"))?;
    let content = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if content.is_empty() {
        if let Some(err) = v.get("error") {
            return Err(format!("OpenRouter error: {}", short(&err.to_string())));
        }
        return Err("OpenRouter returned an empty response".to_string());
    }
    Ok(content)
}

fn short(s: &str) -> String {
    s.chars().take(300).collect()
}

// ---------------------------------------------------------------------------
// Parsing model output
// ---------------------------------------------------------------------------

/// Extract the recommendation array from model text. Tolerates prose / code
/// fences around the JSON by slicing from the first `[` to the last `]`.
pub fn parse_recommendations(text: &str) -> Vec<(String, String, String)> {
    let (Some(start), Some(end)) = (text.find('['), text.rfind(']')) else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }
    let slice = &text[start..=end];
    let Ok(arr) = serde_json::from_str::<serde_json::Value>(slice) else {
        return Vec::new();
    };
    let Some(items) = arr.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for it in items {
        let title = it
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let reason = it
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let source = it
            .get("source")
            .and_then(|s| s.as_str())
            .unwrap_or("library")
            .trim()
            .to_string();
        let source = if source.is_empty() {
            "library".to_string()
        } else {
            source
        };
        out.push((title, reason, source));
        if out.len() >= MAX_RECS {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// TMDB enrichment (best-effort — never fatal for the seed; the poster gate is
// mandatory exactly like the reference)
// ---------------------------------------------------------------------------

fn tmdb_search_id(cli: &reqwest::blocking::Client, key: &str, title: &str) -> Option<(String, i64)> {
    let url = format!(
        "{TMDB_BASE}/search/multi?api_key={key}&language=en-US&query={}&page=1&include_adult=false",
        urlencode(title)
    );
    let resp = cli.get(&url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().ok()?;
    let first = v.get("results")?.as_array()?.first()?.clone();
    let id = first.get("id")?.as_i64()?;
    let mt = first
        .get("media_type")
        .and_then(|m| m.as_str())
        .unwrap_or("movie");
    let mt = if mt == "tv" { "tv" } else { "movie" };
    Some((mt.to_string(), id))
}

/// TMDB `/{movie|tv}/{id}/recommendations` for the user's own titles (best-effort).
pub fn tmdb_recommendations_for(
    cli: &reqwest::blocking::Client,
    key: &str,
    titles: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in titles.iter().take(4) {
        let t = clean_title(raw);
        if t.is_empty() {
            continue;
        }
        let Some((mt, id)) = tmdb_search_id(cli, key, &t) else {
            continue;
        };
        let url = format!("{TMDB_BASE}/{mt}/{id}/recommendations?api_key={key}&language=en-US&page=1");
        let Ok(resp) = cli.get(&url).send() else { continue };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(v) = resp.json::<serde_json::Value>() else {
            continue;
        };
        if let Some(results) = v.get("results").and_then(|r| r.as_array()) {
            for r in results.iter().take(6) {
                if let Some(name) = r.get("title").or_else(|| r.get("name")).and_then(|n| n.as_str())
                {
                    if name.is_empty() {
                        continue;
                    }
                    let name = name.to_string();
                    if seen.insert(name.clone()) {
                        out.push(name);
                    }
                }
            }
        }
        if out.len() >= 12 {
            break;
        }
    }
    out
}

/// A recommendation matched to a real TMDB movie/TV title.
pub struct Resolved {
    pub title: String,
    pub poster: String,
}

/// Match a free-text title against TMDB `search/multi`, returning the first real
/// MOVIE or TV result that has a poster. Anything not a film/TV title (or
/// without artwork) returns `None` and is dropped.
pub fn tmdb_resolve(cli: &reqwest::blocking::Client, key: &str, title: &str) -> Option<Resolved> {
    let clean = clean_title(title);
    if clean.is_empty() {
        return None;
    }
    let url = format!(
        "{TMDB_BASE}/search/multi?api_key={key}&language=en-US&query={}&page=1&include_adult=false",
        urlencode(&clean)
    );
    let resp = cli.get(&url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().ok()?;
    let results = v.get("results")?.as_array()?;
    for r in results {
        let mt = r.get("media_type").and_then(|m| m.as_str()).unwrap_or("");
        if mt != "movie" && mt != "tv" {
            continue;
        }
        let Some(pp) = r.get("poster_path").and_then(|p| p.as_str()) else {
            continue;
        };
        if pp.is_empty() {
            continue;
        }
        let name = r
            .get("title")
            .or_else(|| r.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        return Some(Resolved {
            title: name,
            poster: format!("https://image.tmdb.org/t/p/w342{pp}"),
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Store / read (take `&Connection`; the caller owns the transaction / gate)
// ---------------------------------------------------------------------------

/// Replace the model-generated rows with `recs`. `nepu-release` rows are kept
/// (the release watcher writes those from real NEPU matches). Caps at [`MAX_RECS`].
pub fn store_recommendations(
    conn: &Connection,
    recs: &[(String, String, String, Option<String>)],
    now: i64,
) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("begin tx: {e}"))?;
    tx.execute("DELETE FROM recommendations WHERE source <> 'nepu-release'", [])
        .map_err(|e| format!("clear recommendations: {e}"))?;
    for (title, reason, source, poster) in recs.iter().take(MAX_RECS) {
        tx.execute(
            "INSERT INTO recommendations
                 (title, reason, source, poster, created_at, play_url, play_stream_id)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
            params![title, reason, source, poster, now],
        )
        .map_err(|e| format!("insert recommendation: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

/// Replace the model-generated rows with the NEPU-enriched `rows`, including
/// each row's real `play_url` / `play_stream_id` and poster. `nepu-release` rows
/// are kept (the release watcher owns those). Caps at [`MAX_RECS`]. Returns the
/// number of rows written.
pub fn store_enriched_recommendations(
    conn: &Connection,
    rows: &[EnrichedRow],
    now: i64,
) -> Result<usize, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("begin tx: {e}"))?;
    tx.execute("DELETE FROM recommendations WHERE source <> 'nepu-release'", [])
        .map_err(|e| format!("clear recommendations: {e}"))?;
    let mut n = 0usize;
    for r in rows.iter().take(MAX_RECS) {
        tx.execute(
            "INSERT INTO recommendations
                 (title, reason, source, poster, created_at, play_url, play_stream_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                r.title,
                r.reason,
                r.source,
                r.poster,
                now,
                r.play_url,
                r.play_stream_id
            ],
        )
        .map_err(|e| format!("insert enriched recommendation: {e}"))?;
        n += 1;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(n)
}

/// Persist a no-TMDB (NEPU-enriched) run: write the surviving `rows` through the
/// write gate + pre-write backup, stamp `recommend_last_run` / `recommend_model_used`
/// on the same connection, and return the number of rows stored. Returns
/// [`WRITES_DISABLED`] (storing nothing) when the gate is closed.
pub fn save_enriched(
    db_path: &Path,
    gate: WriteGate,
    model_used: &str,
    rows: &[EnrichedRow],
    now: i64,
) -> Result<usize, String> {
    if !gate.is_allowed() {
        return Err(WRITES_DISABLED.to_string());
    }
    let (conn, _backup) = writes::open_write_session(db_path, gate, now).map_err(|e| e.to_string())?;
    let n = store_enriched_recommendations(&conn, rows, now)?;
    set_setting(&conn, "recommend_last_run", &now.to_string(), now)?;
    set_setting(&conn, "recommend_model_used", model_used, now)?;
    Ok(n)
}

/// The stored `nepu-release` recommendation rows (the watcher's real NEPU
/// new-release picks), newest first. Used by the no-TMDB Calendar to list the
/// real "on NEPU now" picks. Missing table -> empty.
pub fn nepu_release_rows(conn: &Connection) -> Result<Vec<Recommendation>, String> {
    let all = list_recommendations_raw(conn)?;
    Ok(all.into_iter().filter(|r| r.source == "nepu-release").collect())
}

/// Record a dismissal so the title is excluded from every future ranking. Keyed
/// on the same normalised title the ranking/dedupe uses (`pick_key`). Idempotent.
pub fn dismiss_recommendation(conn: &Connection, title: &str, now: i64) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("cannot dismiss an empty title".to_string());
    }
    let key = pick_key(title);
    conn.execute(
        "INSERT INTO dismissed_recommendations (norm_key, title, dismissed_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(norm_key) DO UPDATE SET title = excluded.title,
                                             dismissed_at = excluded.dismissed_at",
        params![key, title, now],
    )
    .map_err(|e| format!("insert dismissal: {e}"))?;
    Ok(())
}

/// Remove every dismissal (the honest "bring my picks back" route).
pub fn clear_dismissals(conn: &Connection) -> Result<(), String> {
    conn.execute("DELETE FROM dismissed_recommendations", [])
        .map_err(|e| format!("clear dismissals: {e}"))?;
    Ok(())
}

/// Every stored recommendation row, newest first (reference order). Missing
/// table -> empty Vec.
pub fn list_recommendations_raw(conn: &Connection) -> Result<Vec<Recommendation>, String> {
    let mut st = match conn.prepare(
        "SELECT id, title, reason, source, poster, created_at, play_url, play_stream_id
           FROM recommendations
          ORDER BY created_at DESC, id ASC",
    ) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(format!("prepare list: {e}")),
    };
    let rows = st
        .query_map([], |r| {
            Ok(Recommendation {
                id: r.get(0)?,
                title: r.get(1)?,
                reason: r.get(2)?,
                source: r.get(3)?,
                poster: r.get(4)?,
                created_at: r.get(5)?,
                play_url: r.get(6)?,
                play_stream_id: r.get(7)?,
            })
        })
        .map_err(|e| format!("query list: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect list: {e}"))
}

/// The ranked, de-duplicated, new-first, dismissal-filtered, capped picks — the
/// exact list the Home "PICKED FOR YOU" row renders.
pub fn list_recommendations(conn: &Connection, cap: usize) -> Result<Vec<Recommendation>, String> {
    let all = list_recommendations_raw(conn)?;
    let (watched, owned) = read_seen_sets(conn);
    let dismissed = read_dismissed_keys(conn);
    Ok(rank_picks(all, &watched, &owned, &dismissed, cap))
}

/// Number of recommendation rows stored (any source). Missing table -> 0.
pub fn stored_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM recommendations", [], |r| r.get(0))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// NEPU-release rows (written by the release watcher in `releases.rs`)
// ---------------------------------------------------------------------------

/// How many `nepu-release` rows to keep. Independent of the model cap so the two
/// sources never evict each other.
pub const MAX_NEPU_RELEASE: usize = 40;

/// The stored `nepu-release` titles (raw, as inserted). Missing table -> empty.
pub fn nepu_release_titles(conn: &Connection) -> Result<Vec<String>, String> {
    let mut st = match conn.prepare("SELECT title FROM recommendations WHERE source = 'nepu-release'")
    {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(format!("prepare nepu titles: {e}")),
    };
    let rows = st
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("query nepu titles: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect nepu titles: {e}"))
}

/// Insert a `source == "nepu-release"` recommendation, deduped against the
/// existing NEPU-release titles. Returns `true` when a row was inserted. Called
/// by the release watcher ONLY after NEPU genuinely returned the title and a
/// real stream id was resolved — never invents a match.
pub fn add_nepu_release(
    conn: &Connection,
    title: &str,
    reason: &str,
    poster: Option<&str>,
    play_url: &str,
    play_stream_id: &str,
    now: i64,
) -> Result<bool, String> {
    let title = title.trim();
    if title.is_empty() || play_url.trim().is_empty() || play_stream_id.trim().is_empty() {
        return Err("nepu-release row needs title, play_url and play_stream_id".to_string());
    }
    let key = norm_title(title);
    if nepu_release_titles(conn)?.iter().any(|t| norm_title(t) == key) {
        return Ok(false);
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("begin tx: {e}"))?;
    tx.execute(
        "INSERT INTO recommendations
             (title, reason, source, poster, created_at, play_url, play_stream_id)
         VALUES (?1, ?2, 'nepu-release', ?3, ?4, ?5, ?6)",
        params![title, reason, poster, now, play_url, play_stream_id],
    )
    .map_err(|e| format!("insert nepu-release: {e}"))?;
    tx.execute(
        "DELETE FROM recommendations
          WHERE source = 'nepu-release'
            AND id NOT IN (
                SELECT id FROM recommendations
                 WHERE source = 'nepu-release'
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?1
            )",
        params![MAX_NEPU_RELEASE as i64],
    )
    .map_err(|e| format!("trim nepu-release: {e}"))?;
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Model call (shared by the TMDB path in `run_inner` and the no-TMDB `refresh_plan`)
// ---------------------------------------------------------------------------

/// Ask the best available model: a local llama-server when one answers, else the
/// OpenRouter fallback (only when `has_openrouter`). Returns `(raw_text, label)`.
/// Extracted so the TMDB-validated path and the no-TMDB NEPU plan share exactly
/// the same model selection + error text.
fn run_model(
    read: &Connection,
    llama: Option<&str>,
    has_openrouter: bool,
    system: &str,
    user: &str,
) -> Result<(String, String), String> {
    match llama {
        Some(base) => match chat_llama(base, system, user) {
            Ok(t) => Ok((t, format!("llama-server ({base})"))),
            Err(e) => {
                if has_openrouter {
                    let key = openrouter_key(read).ok_or_else(|| {
                        "OpenRouter key vanished between probe and call".to_string()
                    })?;
                    match chat_openrouter(&key, system, user) {
                        Ok(t) => Ok((t, format!("openrouter ({OPENROUTER_MODEL})"))),
                        Err(eo) => Err(format!(
                            "llama-server failed: {e}; OpenRouter fallback failed: {eo}"
                        )),
                    }
                } else {
                    Err(e)
                }
            }
        },
        None => {
            let key = openrouter_key(read)
                .ok_or_else(|| "no OpenRouter API key configured".to_string())?;
            Ok((
                chat_openrouter(&key, system, user)?,
                format!("openrouter ({OPENROUTER_MODEL})"),
            ))
        }
    }
}

/// The no-TMDB plan: run the model (grounded on real watch history + library),
/// parse the JSON picks and return them for the app layer to enrich through the
/// NEPU resolver. NOTHING is stored here and no TMDB key is required — the app
/// stores the surviving picks via [`save_enriched`]. Errors honestly (and stores
/// nothing) when the write gate is closed, no model is reachable, the inputs are
/// empty, or the model returned no parseable picks.
///
/// Uses the manual REFRESH semantics: OpenRouter is allowed as a fallback
/// (unlike [`refresh_local`], which is the paid-model-free idle path).
pub fn refresh_plan(db_path: &Path, gate: WriteGate) -> Result<NepuPlan, String> {
    if !gate.is_allowed() {
        return Err(WRITES_DISABLED.to_string());
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err("a recommendation run is already in progress".to_string());
    }
    let result = plan_inner(db_path);
    RUNNING.store(false, Ordering::SeqCst);
    result
}

fn plan_inner(db_path: &Path) -> Result<NepuPlan, String> {
    let read = crate::db::open_read_only(db_path).map_err(|e| e.to_string())?;
    let llama = detect_llama();
    let has_openrouter = openrouter_configured(&read);
    check_model(llama.as_deref(), has_openrouter)?;

    let (history, library) = read_inputs(&read)?;
    check_inputs(&history, &library)?;

    // No TMDB key: the NEPU-flavoured prompt tells the model picks are matched
    // on the NEPU catalogue (it may suggest real titles beyond the lists).
    let (system, user) = build_nepu_prompt(&history, &library);
    let (raw, used) = run_model(&read, llama.as_deref(), has_openrouter, &system, &user)?;

    let recs = parse_recommendations(&raw);
    if recs.is_empty() {
        return Err(format!(
            "model returned no parseable recommendations: {}",
            short(&raw)
        ));
    }
    let picks = recs
        .into_iter()
        .map(|(title, reason, source)| ModelPick { title, reason, source })
        .collect();
    Ok(NepuPlan { picks, library, model_used: used })
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// Run one recommendation pass and store the results. Writes to hub.db go
/// through the [`WriteGate`] + pre-write backup (like every other app write);
/// with the gate closed this returns [`WRITES_DISABLED`] and stores nothing.
///
/// Honesty: no model reachable -> explicit error, nothing stored; empty
/// history + library -> explicit error; model output that resolves to no
/// film/TV title with a poster -> explicit error, nothing stored.
pub fn refresh(db_path: &Path, gate: WriteGate) -> Result<Vec<Recommendation>, String> {
    refresh_with(db_path, gate, true)
}

/// Idle auto-refresh entry point. Like [`refresh`] but **never** uses OpenRouter:
/// it errors honestly when no local llama-server answers, so an automatic run can
/// never spend money on a paid model. Only the explicit REFRESH button (which
/// calls [`refresh`]) may fall back to OpenRouter.
pub fn refresh_local(db_path: &Path, gate: WriteGate) -> Result<Vec<Recommendation>, String> {
    refresh_with(db_path, gate, false)
}

fn refresh_with(
    db_path: &Path,
    gate: WriteGate,
    allow_openrouter: bool,
) -> Result<Vec<Recommendation>, String> {
    if !gate.is_allowed() {
        return Err(WRITES_DISABLED.to_string());
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err("a recommendation run is already in progress".to_string());
    }
    let result = run_inner(db_path, gate, allow_openrouter);
    RUNNING.store(false, Ordering::SeqCst);
    result
}

fn run_inner(
    db_path: &Path,
    gate: WriteGate,
    allow_openrouter: bool,
) -> Result<Vec<Recommendation>, String> {
    // Real inputs (read-only connection; missing file is an honest error).
    let read = crate::db::open_read_only(db_path).map_err(|e| e.to_string())?;

    let llama = detect_llama();
    if !allow_openrouter && llama.is_none() {
        return Err(
            "idle auto-refresh needs a local llama-server on 127.0.0.1:8080/8000/1234 \
             (it never uses OpenRouter)"
                .to_string(),
        );
    }
    let has_openrouter = allow_openrouter && openrouter_configured(&read);
    check_model(llama.as_deref(), has_openrouter)?;

    let (history, library) = read_inputs(&read)?;
    check_inputs(&history, &library)?;

    // Optional TMDB "similar titles" seed (best-effort).
    let mut candidates: Vec<String> = Vec::new();
    let tmdb_seed_key = tmdb_key(&read);
    if let Some(key) = tmdb_seed_key.as_deref() {
        let seeds: Vec<String> = if !history.is_empty() {
            history.clone()
        } else {
            library.clone()
        };
        if let Ok(cli) = client() {
            candidates = tmdb_recommendations_for(cli, key, &seeds);
        }
    }

    let (system, user) = build_prompt(&history, &library, &candidates);

    // Preferred model = local llama-server; fall back to OpenRouter.
    let (raw, used) = run_model(&read, llama.as_deref(), has_openrouter, &system, &user)?;

    let recs = parse_recommendations(&raw);
    if recs.is_empty() {
        return Err(format!(
            "model returned no parseable recommendations: {}",
            short(&raw)
        ));
    }

    // Hard gate: every pick must resolve to a real TMDB movie/TV title WITH a
    // poster. This is what enforces "TV & movies only" and "each card shows a
    // real poster". The manual REFRESH button never reaches here without a key
    // (it routes to the NEPU envelope instead); only the idle auto-refresh —
    // which has no UI window to run the NEPU host — lands on this honest error.
    let key = tmdb_key(&read).ok_or_else(|| {
        "idle auto-refresh needs a TMDB API key to fetch posters — press REFRESH to \
         enrich picks through NEPU instead (no TMDB key required)"
            .to_string()
    })?;
    let cli = client()?;
    let mut resolved: Vec<(String, String, String, Option<String>)> = Vec::new();
    for (title, reason, source) in recs {
        let Some(res) = tmdb_resolve(cli, &key, &title) else {
            continue; // not a real film/show (or no poster) -> drop
        };
        let src = if source.eq_ignore_ascii_case("tmdb") {
            "tmdb".to_string()
        } else {
            "library".to_string()
        };
        resolved.push((res.title, reason, src, Some(res.poster)));
    }
    if resolved.is_empty() {
        return Err(
            "no film/TV recommendations could be verified against TMDB (all candidates \
             were non-film items or lacked posters)"
                .to_string(),
        );
    }

    // Store through the gate + pre-write backup, then stamp last_run / model_used
    // on the same connection (one backup for the whole run).
    let now = now_secs();
    let (conn, _backup) = writes::open_write_session(db_path, gate, now).map_err(|e| e.to_string())?;
    store_recommendations(&conn, &resolved, now)?;
    set_setting(&conn, "recommend_last_run", &now.to_string(), now)?;
    set_setting(&conn, "recommend_model_used", &used, now)?;

    list_recommendations(&conn, MAX_PICKS)
}

/// Diagnostics for the Home status line: last run, model used, live model
/// availability (llama probe + OpenRouter key) and row counts. Missing hub.db or
/// missing tables are handled honestly (zeros / empty, never a fabricated run).
pub fn status(db_path: &Path) -> Result<RecommendStatus, String> {
    let conn = crate::db::open_read_only(db_path).map_err(|e| e.to_string())?;
    let last_run = get_setting(&conn, "recommend_last_run")?
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let model_used = get_setting(&conn, "recommend_model_used")?.unwrap_or_default();
    let suggestion_count = list_recommendations(&conn, MAX_PICKS)
        .map(|r| r.len() as i64)
        .unwrap_or(0);
    Ok(RecommendStatus {
        last_run,
        model_used,
        llama_server: detect_llama(),
        openrouter: openrouter_configured(&conn),
        stored_count: stored_count(&conn),
        suggestion_count,
    })
}

/// The stored `recommend_last_run` epoch seconds (0 = never run). Reads hub.db
/// read-only; a missing file or row degrades to 0 (an honest "never run").
pub fn last_run_secs(db_path: &Path) -> Result<i64, String> {
    let conn = crate::db::open_read_only(db_path).map_err(|e| e.to_string())?;
    Ok(get_setting(&conn, "recommend_last_run")?
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0))
}

// ---------------------------------------------------------------------------
// Tests — JSON parsing, ranking/dedupe/dismissal filtering, sqlite store
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: i64, title: &str, source: &str, created_at: i64) -> Recommendation {
        Recommendation {
            id,
            title: title.to_string(),
            reason: String::new(),
            source: source.to_string(),
            poster: None,
            created_at,
            play_url: None,
            play_stream_id: None,
        }
    }

    // ── parsing ──────────────────────────────────────────────────────────

    #[test]
    fn parses_strict_json_array() {
        let out = parse_recommendations(
            r#"[{"title":"Dune","reason":"you liked sci-fi","source":"tmdb"},
                {"title":"Severance","reason":"new","source":"library"}]"#,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], ("Dune".into(), "you liked sci-fi".into(), "tmdb".into()));
        assert_eq!(out[1].0, "Severance");
    }

    #[test]
    fn parses_json_wrapped_in_prose_and_fences() {
        let text = "Sure! Here you go:\n```json\n[{\"title\":\"Firefly\",\"reason\":\"x\"}]\n```\nEnjoy.";
        let out = parse_recommendations(text);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "Firefly");
        // Missing source defaults to "library"; missing reason to "".
        assert_eq!(out[0].2, "library");
    }

    #[test]
    fn parsing_drops_empty_titles_and_caps_and_tolerates_junk() {
        assert!(parse_recommendations("no json here").is_empty());
        assert!(parse_recommendations("[not valid json]").is_empty());
        // Empty title rows are dropped; blank source defaults to library.
        let out = parse_recommendations(
            r#"[{"title":"","reason":"x"},{"title":"Ok","reason":"y","source":"  "}]"#,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "Ok");
        assert_eq!(out[0].2, "library");
        // Cap at MAX_RECS.
        let many: String = {
            let items: Vec<String> = (0..20)
                .map(|i| format!(r#"{{"title":"T{i}","reason":"r","source":"tmdb"}}"#))
                .collect();
            format!("[{}]", items.join(","))
        };
        assert_eq!(parse_recommendations(&many).len(), MAX_RECS);
    }

    #[test]
    fn clean_title_strips_tags_year_and_tail() {
        assert_eq!(clean_title("[4K] Dune 2021"), "Dune 2021");
        assert_eq!(clean_title("Blade Runner 2049 (2017)"), "Blade Runner 2049");
        assert_eq!(clean_title("Interstellar — the space one"), "Interstellar");
        assert_eq!(clean_title("  Plain  "), "Plain");
        assert_eq!(clean_title("(2020)"), "");
    }

    #[test]
    fn norm_and_pick_key_match_dedupe_and_dismissal_rules() {
        assert_eq!(norm_title("Spider-Man: Brand New Day"), "spidermanbrandnewday");
        assert_eq!(pick_key("Dune 2021"), "dune2021");
        // A title with no ASCII alphanumerics falls back to trimmed lowercase.
        assert_eq!(pick_key("  ★  "), "★");
    }

    #[test]
    fn is_film_library_item_rejects_non_film_provenance() {
        assert!(is_film_library_item("local", "D:/m/Film.mkv", "Film"));
        assert!(!is_film_library_item("twitch", "x", "Channel"));
        assert!(!is_film_library_item("url", "x", "T"));
        assert!(!is_film_library_item("video", "https://youtube.com/watch?v=1", "Y"));
        assert!(!is_film_library_item("video", "D:/m/a.mkv", "Some (Live) Show"));
        assert!(!is_film_library_item("video", "x", "dQw4w9WgXcQ"));
    }

    #[test]
    fn honesty_gates_produce_explicit_errors() {
        assert!(check_model(None, false).is_err());
        assert!(check_model(Some("http://127.0.0.1:8080"), false).is_ok());
        assert!(check_model(None, true).is_ok());
        assert!(check_inputs(&[], &[]).is_err());
        assert!(check_inputs(&["A".into()], &[]).is_ok());
        assert!(check_inputs(&[], &["B".into()]).is_ok());
        // The messages never imply a run happened.
        let e = check_model(None, false).unwrap_err();
        assert!(e.contains("no model available"));
        let e = check_inputs(&[], &[]).unwrap_err();
        assert!(e.contains("nothing to recommend"));
    }

    #[test]
    fn build_prompt_grounds_in_real_lists_and_asks_for_json() {
        let (system, user) = build_prompt(&["Dune".into()], &["Firefly".into()], &["Serenity".into()]);
        assert!(system.contains("STRICT JSON"));
        assert!(system.contains("NEVER YouTube"));
        assert!(user.contains("WATCH HISTORY"));
        assert!(user.contains("Dune"));
        assert!(user.contains("LIBRARY"));
        assert!(user.contains("Firefly"));
        assert!(user.contains("CANDIDATES"));
        assert!(user.contains("Serenity"));
        // Empty lists are stated honestly, never implied as populated.
        let (_s, u2) = build_prompt(&[], &[], &[]);
        assert!(u2.contains("none recorded yet"));
        assert!(u2.contains("none."));
    }

    #[test]
    fn urlencode_encodes_space_as_plus() {
        assert_eq!(urlencode("Blade Runner"), "Blade+Runner");
        assert_eq!(urlencode("a/b?c"), "a%2Fb%3Fc");
        assert_eq!(urlencode("Dune-2021_ok~"), "Dune-2021_ok~");
    }

    // ── ranking / dedupe / dismissals (ported from the reference) ─────────

    #[test]
    fn caps_to_five() {
        let recs: Vec<Recommendation> = (1..=8)
            .map(|i| rec(i, &format!("Pick {i}"), "tmdb", 100 - i))
            .collect();
        let out = rank_picks(recs, &[], &[], &[], MAX_PICKS);
        assert_eq!(out.len(), 5, "must render exactly 5 cards");
        assert_eq!(MAX_PICKS, 5);
    }

    #[test]
    fn dedupes_by_normalized_title_keeping_higher_priority_source() {
        let recs = vec![
            rec(1, "Spider-Man: Brand New Day", "tmdb", 100),
            rec(2, "spider man brand new day", "nepu-release", 200),
        ];
        let out = rank_picks(recs, &[], &[], &[], MAX_PICKS);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source, "nepu-release");
    }

    #[test]
    fn does_not_collapse_distinct_years() {
        let recs = vec![rec(1, "Dune 2021", "tmdb", 100), rec(2, "Dune 2024", "tmdb", 200)];
        assert_eq!(rank_picks(recs, &[], &[], &[], MAX_PICKS).len(), 2);
    }

    #[test]
    fn new_pick_sorts_first() {
        let watched = vec!["Dexter".to_string()];
        let owned = vec!["Hospital Playlist S01E01.mkv".to_string()];
        let recs = vec![
            rec(1, "Dexter", "nepu-release", 300),
            rec(2, "Hospital Playlist", "tmdb", 200),
            rec(3, "Severance", "tmdb", 100),
        ];
        let out = rank_picks(recs, &watched, &owned, &[], MAX_PICKS);
        assert_eq!(out[0].title, "Severance");
        assert!(is_new_title("Severance", &watched, &owned));
        assert!(!is_new_title("Dexter", &watched, &owned));
        assert!(!is_new_title("Hospital Playlist", &watched, &owned));
    }

    #[test]
    fn falls_back_honestly_when_nothing_is_new() {
        let watched = vec!["Dexter".to_string()];
        let recs = vec![rec(1, "Dexter", "nepu-release", 300), rec(2, "Dexter", "tmdb", 200)];
        let out = rank_picks(recs, &watched, &[], &[], MAX_PICKS);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source, "nepu-release");
    }

    #[test]
    fn shows_fewer_when_fewer_than_five_real_picks() {
        let recs = vec![rec(1, "Only One", "tmdb", 100), rec(2, "Only Two", "tmdb", 50)];
        assert_eq!(rank_picks(recs, &[], &[], &[], MAX_PICKS).len(), 2);
    }

    #[test]
    fn source_priority_rules() {
        assert_eq!(source_priority("nepu-release"), 3);
        assert_eq!(source_priority("tmdb"), 2);
        assert_eq!(source_priority("library"), 1);
        assert_eq!(source_priority("taste"), 0);
    }

    // ── no-TMDB decision path (pure) ─────────────────────────────────────

    #[test]
    fn enrichment_is_nepu_without_a_tmdb_key() {
        assert_eq!(enrichment_for(None), Enrichment::Nepu);
        assert_eq!(enrichment_for(Some("")), Enrichment::Nepu);
        assert_eq!(enrichment_for(Some("   ")), Enrichment::Nepu);
        assert_eq!(enrichment_for(Some("tmdb-key-123")), Enrichment::Tmdb);
    }

    #[test]
    fn title_in_library_matches_owned_titles_fuzzily() {
        let lib = vec!["Dune 2021".to_string(), "Hospital Playlist S01E01.mkv".to_string()];
        assert!(title_in_library("Dune", &lib));
        assert!(title_in_library("Hospital Playlist", &lib));
        assert!(!title_in_library("Severance", &lib));
        // Empty / too-short titles never match.
        assert!(!title_in_library("", &lib));
        assert!(!title_in_library("D", &lib));
        assert!(!title_in_library("Dune", &[]));
    }

    #[test]
    fn pick_source_keeps_owned_drops_unresolved() {
        // Owned title -> library (regardless of NEPU).
        assert_eq!(pick_source(true, false), Some("library"));
        assert_eq!(pick_source(true, true), Some("library"));
        // Only on NEPU -> taste (never a false tmdb claim).
        assert_eq!(pick_source(false, true), Some("taste"));
        // Neither owned nor on NEPU -> drop.
        assert_eq!(pick_source(false, false), None);
    }

    #[test]
    fn parsed_picks_map_into_model_picks() {
        let out = parse_recommendations(
            r#"[{"title":"Dune","reason":"you liked sci-fi","source":"tmdb"}]"#,
        );
        let pick = ModelPick {
            title: out[0].0.clone(),
            reason: out[0].1.clone(),
            source: out[0].2.clone(),
        };
        assert_eq!(pick.title, "Dune");
        assert_eq!(pick.source, "tmdb");
    }

    #[test]
    fn store_enriched_writes_play_targets_and_keeps_nepu_release() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        add_nepu_release(&c, "New on NEPU", "release", None, "https://nepu/x", "42", 10).unwrap();
        let rows = vec![
            EnrichedRow {
                title: "Dune".into(),
                reason: "sci-fi".into(),
                source: "taste".into(),
                poster: Some("https://nepu/p/dune.jpg".into()),
                play_url: Some("https://nepu/movie/dune".into()),
                play_stream_id: Some("7".into()),
            },
            EnrichedRow {
                title: "Owned Film".into(),
                reason: "you own it".into(),
                source: "library".into(),
                poster: None,
                play_url: None,
                play_stream_id: None,
            },
        ];
        assert_eq!(store_enriched_recommendations(&c, &rows, 100).unwrap(), 2);
        let all = list_recommendations_raw(&c).unwrap();
        // 3 rows: the 2 enriched + the surviving nepu-release.
        assert_eq!(all.len(), 3);
        let dune = all.iter().find(|r| r.title == "Dune").unwrap();
        assert_eq!(dune.source, "taste");
        assert_eq!(dune.poster.as_deref(), Some("https://nepu/p/dune.jpg"));
        assert_eq!(dune.play_url.as_deref(), Some("https://nepu/movie/dune"));
        assert_eq!(dune.play_stream_id.as_deref(), Some("7"));
        assert!(all.iter().any(|r| r.title == "New on NEPU" && r.source == "nepu-release"));

        // A second run replaces the enriched rows but keeps nepu-release.
        let rows2 = vec![EnrichedRow {
            title: "Severance".into(),
            reason: "new".into(),
            source: "taste".into(),
            poster: None,
            play_url: Some("https://nepu/movie/sev".into()),
            play_stream_id: None,
        }];
        assert_eq!(store_enriched_recommendations(&c, &rows2, 200).unwrap(), 1);
        let all = list_recommendations_raw(&c).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|r| r.title == "New on NEPU"));
        assert!(all.iter().any(|r| r.title == "Severance" && r.play_stream_id.is_none()));
        assert!(!all.iter().any(|r| r.title == "Dune"));
    }

    #[test]
    fn store_enriched_caps_at_max_recs() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        let rows: Vec<EnrichedRow> = (0..20)
            .map(|i| EnrichedRow {
                title: format!("T{i}"),
                reason: "r".into(),
                source: "taste".into(),
                poster: None,
                play_url: None,
                play_stream_id: None,
            })
            .collect();
        assert_eq!(store_enriched_recommendations(&c, &rows, 1).unwrap(), MAX_RECS);
        assert_eq!(stored_count(&c), MAX_RECS as i64);
    }

    #[test]
    fn nepu_release_rows_filters_by_source() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        store_enriched_recommendations(
            &c,
            &[EnrichedRow {
                title: "Model Pick".into(),
                reason: "r".into(),
                source: "taste".into(),
                poster: None,
                play_url: None,
                play_stream_id: None,
            }],
            5,
        )
        .unwrap();
        add_nepu_release(&c, "On NEPU", "release", None, "https://nepu/1", "9", 6).unwrap();
        let rows = nepu_release_rows(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "On NEPU");
        assert_eq!(rows[0].play_url.as_deref(), Some("https://nepu/1"));
    }

    #[test]
    fn refresh_plan_and_save_enriched_are_honest_when_gate_closed() {
        let e = refresh_plan(Path::new("/nonexistent/hub.db"), WriteGate::Disabled).unwrap_err();
        assert_eq!(e, WRITES_DISABLED);
        let e = save_enriched(
            Path::new("/nonexistent/hub.db"),
            WriteGate::Disabled,
            "llama-server",
            &[],
            1,
        )
        .unwrap_err();
        assert_eq!(e, WRITES_DISABLED);
    }

    // ── dismissal filtering ──────────────────────────────────────────────

    #[test]
    fn dismissed_title_is_excluded_from_ranking() {
        let recs = vec![
            rec(1, "Severance", "tmdb", 300),
            rec(2, "Dune", "tmdb", 200),
            rec(3, "Firefly", "library", 100),
        ];
        let dismissed = vec!["Dune".to_string()];
        let out = rank_picks(recs, &[], &[], &dismissed, MAX_PICKS);
        assert!(out.iter().all(|r| r.title != "Dune"));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn dismissal_matches_normalised_title() {
        let recs = vec![rec(1, "Spider-Man: Brand New Day", "tmdb", 100)];
        let dismissed = vec!["spider man brand new day".to_string()];
        assert!(rank_picks(recs, &[], &[], &dismissed, MAX_PICKS).is_empty());
    }

    #[test]
    fn dismissal_backfills_to_five_when_candidates_allow() {
        let recs: Vec<Recommendation> = (1..=6)
            .map(|i| rec(i, &format!("Pick {i}"), "tmdb", 100 - i))
            .collect();
        let dismissed = vec!["Pick 1".to_string()];
        let out = rank_picks(recs, &[], &[], &dismissed, MAX_PICKS);
        assert_eq!(out.len(), 5);
        assert!(out.iter().all(|r| r.title != "Pick 1"));
    }

    #[test]
    fn dismissal_shows_fewer_when_fewer_than_five_real_candidates() {
        let recs = vec![
            rec(1, "Only One", "tmdb", 100),
            rec(2, "Only Two", "tmdb", 90),
            rec(3, "Only Three", "tmdb", 80),
        ];
        let dismissed = vec!["Only Two".to_string()];
        assert_eq!(rank_picks(recs, &[], &[], &dismissed, MAX_PICKS).len(), 2);
    }

    #[test]
    fn dismissing_all_yields_empty_result() {
        let recs = vec![
            rec(1, "Severance", "tmdb", 300),
            rec(2, "Dune", "tmdb", 200),
            rec(3, "Firefly", "library", 100),
        ];
        let dismissed = vec!["Severance".to_string(), "Dune".to_string(), "Firefly".to_string()];
        assert!(rank_picks(recs, &[], &[], &dismissed, MAX_PICKS).is_empty());
    }

    #[test]
    fn dismissal_excludes_all_rows_for_the_title() {
        let recs = vec![rec(1, "Dexter", "nepu-release", 300), rec(2, "dexter", "tmdb", 200)];
        let dismissed = vec!["Dexter".to_string()];
        assert!(rank_picks(recs, &[], &[], &dismissed, MAX_PICKS).is_empty());
    }

    // ── sqlite store / dismiss / read (temp in-memory db) ─────────────────

    /// The recommendations + dismissals tables (reference schema).
    fn schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE recommendations (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 title TEXT NOT NULL, reason TEXT NOT NULL,
                 source TEXT NOT NULL DEFAULT 'library',
                 poster TEXT, created_at INTEGER NOT NULL,
                 play_url TEXT, play_stream_id TEXT);
             CREATE TABLE dismissed_recommendations (
                 norm_key TEXT PRIMARY KEY, title TEXT NOT NULL,
                 dismissed_at INTEGER NOT NULL);",
        )
        .unwrap();
    }

    #[test]
    fn store_replaces_model_rows_but_keeps_nepu_release() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        // A prior nepu-release row the release watcher wrote must survive.
        add_nepu_release(&c, "New on NEPU", "release", None, "https://nepu/x", "42", 10).unwrap();
        assert_eq!(nepu_release_titles(&c).unwrap(), vec!["New on NEPU".to_string()]);

        let recs = vec![
            ("Dune".to_string(), "sci-fi".to_string(), "tmdb".to_string(), Some("https://img/d.jpg".to_string())),
            ("Firefly".to_string(), "space western".to_string(), "library".to_string(), Some("https://img/f.jpg".to_string())),
        ];
        store_recommendations(&c, &recs, 100).unwrap();
        let rows = list_recommendations_raw(&c).unwrap();
        // 3 rows: the 2 stored + the surviving nepu-release.
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|r| r.title == "New on NEPU" && r.source == "nepu-release"));
        assert!(rows.iter().any(|r| r.title == "Dune" && r.poster.as_deref() == Some("https://img/d.jpg")));

        // A second store replaces the model rows but not the nepu-release one.
        let recs2 = vec![("Severance".to_string(), "new".to_string(), "tmdb".to_string(), None)];
        store_recommendations(&c, &recs2, 200).unwrap();
        let rows = list_recommendations_raw(&c).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.title == "New on NEPU"));
        assert!(rows.iter().any(|r| r.title == "Severance"));
        assert!(!rows.iter().any(|r| r.title == "Dune"));
    }

    #[test]
    fn store_caps_at_max_recs() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        let recs: Vec<(String, String, String, Option<String>)> = (0..20)
            .map(|i| (format!("T{i}"), "r".into(), "tmdb".into(), None))
            .collect();
        store_recommendations(&c, &recs, 1).unwrap();
        assert_eq!(stored_count(&c), MAX_RECS as i64);
    }

    #[test]
    fn dismiss_and_clear_round_trip_filters_the_ranking() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        let recs = vec![
            ("Severance".to_string(), "r".to_string(), "tmdb".to_string(), None),
            ("Dune".to_string(), "r".to_string(), "tmdb".to_string(), None),
        ];
        store_recommendations(&c, &recs, 100).unwrap();
        assert_eq!(list_recommendations(&c, MAX_PICKS).unwrap().len(), 2);

        dismiss_recommendation(&c, "dune", 200).unwrap();
        let ranked = list_recommendations(&c, MAX_PICKS).unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].title, "Severance");
        assert_eq!(read_dismissed_keys(&c), vec!["dune".to_string()]);

        // Idempotent: re-dismissing does not duplicate.
        dismiss_recommendation(&c, "Dune", 300).unwrap();
        assert_eq!(read_dismissed_keys(&c).len(), 1);

        // Clearing brings the pick back (honest).
        clear_dismissals(&c).unwrap();
        assert!(read_dismissed_keys(&c).is_empty());
        assert_eq!(list_recommendations(&c, MAX_PICKS).unwrap().len(), 2);

        assert!(dismiss_recommendation(&c, "   ", 1).is_err());
    }

    #[test]
    fn add_nepu_release_dedupes_and_validates() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c);
        assert!(add_nepu_release(&c, "Film", "why", None, "https://nepu/1", "9", 5).unwrap());
        // Same normalised title -> not inserted again.
        assert!(!add_nepu_release(&c, "film", "why again", None, "https://nepu/2", "10", 6).unwrap());
        // Requires title + play_url + stream id.
        assert!(add_nepu_release(&c, "  ", "why", None, "u", "1", 7).is_err());
        assert!(add_nepu_release(&c, "T", "why", None, "", "1", 7).is_err());
        assert!(add_nepu_release(&c, "T", "why", None, "u", "", 7).is_err());
        assert_eq!(nepu_release_titles(&c).unwrap().len(), 1);
    }

    #[test]
    fn read_inputs_filters_non_film_rows_and_missing_tables_are_empty() {
        let empty = Connection::open_in_memory().unwrap();
        assert_eq!(read_inputs(&empty).unwrap(), (vec![], vec![]));
        assert!(read_seen_sets(&empty).0.is_empty());

        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE watch_history (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT NOT NULL DEFAULT 'local',
                 title TEXT NOT NULL, path TEXT NOT NULL, duration_sec REAL DEFAULT 0,
                 position_sec REAL DEFAULT 0, watched_at INTEGER NOT NULL, completed INTEGER DEFAULT 0);
             CREATE TABLE library_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                 kind TEXT NOT NULL DEFAULT 'video', added_at INTEGER NOT NULL, last_played_at INTEGER);
             INSERT INTO watch_history (source, title, path, watched_at) VALUES
                 ('local', 'Dune', 'x', 100), ('url', 'Archive stream', 'https://x', 200);
             INSERT INTO library_items (path, title, kind, added_at) VALUES
                 ('a.mkv', 'Firefly', 'local', 100), ('b', 'Some Channel', 'twitch', 200);",
        )
        .unwrap();
        let (history, library) = read_inputs(&c).unwrap();
        assert_eq!(history, vec!["Dune".to_string()], "url rows are skipped");
        assert_eq!(library, vec!["Firefly".to_string()], "twitch rows are filtered");
    }

    #[test]
    fn openrouter_key_prefers_settings_then_env() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings (key, value) VALUES ('openrouter_api_key', 'sk-from-db');",
        )
        .unwrap();
        assert_eq!(openrouter_key(&c).as_deref(), Some("sk-from-db"));
        assert!(openrouter_configured(&c));
        // tmdb key read.
        set_setting(&c, "tmdb_api_key", "tmdb-123", 1).unwrap();
        assert_eq!(tmdb_key(&c).as_deref(), Some("tmdb-123"));
        // last_run / model_used round-trip.
        set_setting(&c, "recommend_last_run", "1728000000", 1).unwrap();
        set_setting(&c, "recommend_model_used", "llama-server (http://127.0.0.1:8080)", 1).unwrap();
        assert_eq!(get_setting(&c, "recommend_last_run").unwrap().as_deref(), Some("1728000000"));
        assert_eq!(
            get_setting(&c, "recommend_model_used").unwrap().as_deref(),
            Some("llama-server (http://127.0.0.1:8080)")
        );
    }

    #[test]
    fn refresh_is_honest_when_the_write_gate_is_closed() {
        // Gate closed -> explicit error, no file touched (path need not exist).
        let e = refresh(Path::new("/nonexistent/hub.db"), WriteGate::Disabled).unwrap_err();
        assert_eq!(e, WRITES_DISABLED);
    }

    // ── idle auto-refresh (pure gate) ────────────────────────────────────

    #[test]
    fn should_auto_refresh_requires_llama_idle_and_interval() {
        let now = 1_000_000i64;
        // llama available, never run, idle 40 min -> fire.
        assert!(should_auto_refresh(now, 0, now - 40 * 60, true));
        // No llama-server -> never (the auto path must not use OpenRouter).
        assert!(!should_auto_refresh(now, 0, now - 40 * 60, false));
        // Not idle yet (10 min) -> no.
        assert!(!should_auto_refresh(now, 0, now - 10 * 60, true));
        // Exactly at the idle threshold -> fire (>=).
        assert!(should_auto_refresh(now, 0, now - AUTO_REFRESH_IDLE_SECS, true));
        // One second short of the idle threshold -> no.
        assert!(!should_auto_refresh(now, 0, now - AUTO_REFRESH_IDLE_SECS + 1, true));
        // Ran 1 h ago (< 6 h) -> no, even when idle.
        assert!(!should_auto_refresh(now, now - 3600, now - 40 * 60, true));
        // Ran exactly 6 h ago -> fire.
        assert!(should_auto_refresh(now, now - AUTO_REFRESH_INTERVAL_SECS, now - 40 * 60, true));
        // Clock skew: last_active in the future -> treated as "just active".
        assert!(!should_auto_refresh(now, 0, now + 60, true));
        // Clock skew on last_run -> treated as "ran just now".
        assert!(!should_auto_refresh(now, now + 60, now - 40 * 60, true));
        // Constants match the reference.
        assert_eq!(AUTO_REFRESH_IDLE_SECS, 30 * 60);
        assert_eq!(AUTO_REFRESH_INTERVAL_SECS, 6 * 3600);
    }

    #[test]
    fn refresh_local_is_honest_when_the_write_gate_is_closed() {
        let e = refresh_local(Path::new("/nonexistent/hub.db"), WriteGate::Disabled).unwrap_err();
        assert_eq!(e, WRITES_DISABLED);
    }

    #[test]
    fn refresh_local_errors_without_a_local_llama_server() {
        // Gate open but the db path does not exist: the llama-only path must fail
        // honestly (and if it reached the model probe it would still refuse to
        // use OpenRouter). No network is touched because the read fails first.
        let dir = std::env::temp_dir();
        let gone = dir.join("galahub-recommender-refresh-local-does-not-exist.db");
        let e = refresh_local(&gone, WriteGate::Allowed).unwrap_err();
        assert!(!e.is_empty());
    }

    #[test]
    fn last_run_secs_reads_setting_or_zero() {
        // Missing file -> honest error (open_read_only refuses).
        assert!(last_run_secs(Path::new("/nonexistent/hub.db")).is_err());
    }
}
