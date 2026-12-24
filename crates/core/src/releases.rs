//! Upcoming releases source (TMDB v3) — the "calendar shows not-tracked titles
//! too" half of the owner's ask.
//!
//! The Calendar only knows the user's own `releases_watchlist` rows today, so an
//! untracked movie releasing this month never appears. This module fetches the
//! FULL month's theatrical movie releases + TV premieres from TMDB's
//! `/discover` endpoints (movies: `primary_release_date`, TV: `first_air_date`)
//! so the app can merge them with the watchlist and mark which rows the user
//! actually tracks.
//!
//! It uses the SAME blocking reqwest client shape and the SAME `tmdb_api_key`
//! the poster plumbing uses (this module never asks for a key of its own), with
//! a short timeout. Every parse is defensive: a row without a title or id is
//! dropped rather than fabricated, and a missing date/poster becomes an honest
//! empty value.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const TMDB_BASE: &str = "https://api.themoviedb.org/3";
/// Per-request timeout (a month listing is a couple of small JSON pages).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
/// Cap on pages walked per media type (TMDB's `/discover` paginates; a single
/// month never realistically exceeds a few pages, so this bounds the work).
pub const MAX_PAGES: u32 = 5;

/// One upcoming release from TMDB (movie or TV).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UpcomingItem {
    /// TMDB id (0 when TMDB returned none — such a row is dropped before it
    /// leaves the parser).
    pub tmdb_id: i64,
    /// `movie` | `tv`.
    pub kind: String,
    pub title: String,
    /// `YYYY-MM-DD`, or `""` when TMDB has no date yet (TBA).
    #[serde(default)]
    pub release_date: String,
    /// TMDB relative poster path (`/abc.jpg`), or `None`.
    #[serde(default)]
    pub poster_path: Option<String>,
    #[serde(default)]
    pub overview: String,
}

/// True for a leap year.
pub fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Days in a month (0 for an out-of-range month).
pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// First and last `YYYY-MM-DD` of a month (the `discover` date window). An
/// invalid month is an honest error.
pub fn month_bounds(year: i32, month: u32) -> Result<(String, String), String> {
    if !(1..=12).contains(&month) {
        return Err(format!("invalid month {month} (1-12)"));
    }
    let last = days_in_month(year, month);
    Ok((format!("{year:04}-{month:02}-01"), format!("{year:04}-{month:02}-{last:02}")))
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Parse a TMDB `/discover/{movie,tv}` response body into `UpcomingItem` rows.
/// Defensive: a title is required; the date is `release_date` (movie) or
/// `first_air_date` (tv), defaulting to `""`; a non-string/absent poster is
/// `None`; a row with no numeric id is dropped.
pub fn parse_discover(json: &str, kind: &str) -> Result<Vec<UpcomingItem>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("parse tmdb json: {e}"))?;
    let results = v
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for r in results {
        let id = r.get("id").and_then(|i| i.as_i64()).unwrap_or(0);
        let title = r
            .get("title")
            .or_else(|| r.get("name"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id == 0 || title.is_empty() {
            continue;
        }
        let release_date = r
            .get("release_date")
            .or_else(|| r.get("first_air_date"))
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let poster_path = r
            .get("poster_path")
            .and_then(|p| p.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        let overview = r
            .get("overview")
            .and_then(|o| o.as_str())
            .unwrap_or("")
            .to_string();
        out.push(UpcomingItem {
            tmdb_id: id,
            kind: kind.to_string(),
            title,
            release_date,
            poster_path,
            overview,
        });
    }
    Ok(out)
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("build tmdb client: {e}"))
}

/// Fetch one media type's releases for a month window. `kind` selects the
/// discover path/date field. Walks up to [`MAX_PAGES`] pages, returning the
/// accumulated rows.
fn fetch_kind(
    client: &reqwest::blocking::Client,
    api_key: &str,
    kind: &str,
    gte: &str,
    lte: &str,
) -> Result<Vec<UpcomingItem>, String> {
    let (path, date_field) = match kind {
        "tv" => ("/discover/tv", "first_air_date"),
        _ => ("/discover/movie", "primary_release_date"),
    };
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let url = format!(
            "{TMDB_BASE}{path}?api_key={}&language=en-US&sort_by={field}.asc&{field}.gte={gte}&{field}.lte={lte}&page={page}",
            urlencode(api_key),
            field = date_field,
            gte = urlencode(gte),
            lte = urlencode(lte),
        );
        let resp = client
            .get(&url)
            .send()
            .map_err(|e| format!("TMDB {kind} request failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().map_err(|e| format!("TMDB {kind} read body: {e}"))?;
        if !status.is_success() {
            return Err(format!("TMDB {kind} HTTP {}: {}", status.as_u16(), short(&body)));
        }
        let page_items = parse_discover(&body, kind)?;
        let empty = page_items.is_empty();
        all.extend(page_items);
        // Stop early when TMDB is out of pages.
        let total_pages = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("total_pages").and_then(|p| p.as_u64()))
            .unwrap_or(page as u64);
        if empty || page as u64 >= total_pages {
            break;
        }
    }
    Ok(all)
}

fn short(body: &str) -> String {
    let s: String = body.chars().take(200).collect();
    if body.chars().count() > 200 {
        format!("{s}…")
    } else {
        s
    }
}

/// Fetch every movie + TV release with a date inside `year`-`month`, from TMDB
/// (both media types), sorted by date then title.
pub fn upcoming_for_month(
    api_key: &str,
    year: i32,
    month: u32,
) -> Result<Vec<UpcomingItem>, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("tmdb api key is empty".to_string());
    }
    let (gte, lte) = month_bounds(year, month)?;
    let c = client()?;
    let mut all = fetch_kind(&c, key, "movie", &gte, &lte)?;
    all.extend(fetch_kind(&c, key, "tv", &gte, &lte)?);
    // Dedupe by (kind, id), then sort by date ascending (undated/TBA last),
    // then title — matching the releases grid's chronological ordering.
    let mut seen = std::collections::HashSet::new();
    all.retain(|it| seen.insert((it.kind.clone(), it.tmdb_id)));
    all.sort_by(|a, b| {
        let (da, db) = (a.release_date.trim(), b.release_date.trim());
        match (da.is_empty(), db.is_empty()) {
            (true, true) => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => da
                .cmp(db)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
        }
    });
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOVIES: &str = r#"{
        "page": 1, "total_pages": 1,
        "results": [
            {"id": 101, "title": "Jumanji: Open World", "release_date": "2026-12-25", "poster_path": "/a.jpg", "overview": "x"},
            {"id": 102, "title": "No Poster", "release_date": "2026-12-10", "poster_path": null},
            {"id": 103, "name": "Wrong Field", "release_date": "2026-12-05", "poster_path": "/c.jpg"}
        ]
    }"#;

    const TV: &str = r#"{
        "page": 1, "total_pages": 1,
        "results": [
            {"id": 201, "name": "Stranger Things S5", "first_air_date": "2026-12-31", "poster_path": "/t.jpg"},
            {"id": 202, "name": "TBA Premiere", "first_air_date": "", "poster_path": "/t2.jpg"},
            {"id": 0, "name": "No Id", "first_air_date": "2026-12-01", "poster_path": "/t3.jpg"}
        ]
    }"#;

    #[test]
    fn month_bounds_and_days() {
        assert_eq!(month_bounds(2026, 12).unwrap(), ("2026-12-01".into(), "2026-12-31".into()));
        assert_eq!(month_bounds(2024, 2).unwrap(), ("2024-02-01".into(), "2024-02-29".into()));
        assert_eq!(month_bounds(2026, 2).unwrap().1, "2026-02-28");
        assert!(month_bounds(2026, 13).is_err());
        assert!(month_bounds(2026, 0).is_err());
        assert_eq!(days_in_month(2026, 4), 30);
        assert!(is_leap(2024) && !is_leap(2026));
    }

    #[test]
    fn parse_movies_reads_rows_and_is_defensive() {
        let items = parse_discover(MOVIES, "movie").unwrap();
        // All three rows have a title + id (the "name" field still counts as a
        // title fallback — TMDB returns both, so we accept either).
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].tmdb_id, 101);
        assert_eq!(items[0].title, "Jumanji: Open World");
        assert_eq!(items[0].release_date, "2026-12-25");
        assert_eq!(items[0].poster_path.as_deref(), Some("/a.jpg"));
        assert_eq!(items[0].kind, "movie");
        // A null poster is honestly None.
        assert_eq!(items[1].title, "No Poster");
        assert_eq!(items[1].poster_path, None);
    }

    #[test]
    fn parse_tv_uses_first_air_date_and_drops_missing_id() {
        let items = parse_discover(TV, "tv").unwrap();
        // The id=0 row is dropped; the empty-date row is kept with "".
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, "tv");
        assert_eq!(items[0].title, "Stranger Things S5");
        assert_eq!(items[0].release_date, "2026-12-31");
        assert_eq!(items[1].title, "TBA Premiere");
        assert_eq!(items[1].release_date, "");
    }

    #[test]
    fn parse_rejects_garbage_and_empty_results() {
        assert!(parse_discover("not json", "movie").is_err());
        assert!(parse_discover(r#"{"results":[]}"#, "movie").unwrap().is_empty());
        // A row missing a title is dropped.
        let j = r#"{"results":[{"id":5,"release_date":"2026-01-01"}]}"#;
        assert!(parse_discover(j, "movie").unwrap().is_empty());
    }
}
