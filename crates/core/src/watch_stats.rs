//! Watch statistics ("Spotify-Wrapped"-style recap) for the Hub tab's STATS
//! sub-page — a Tauri-free port of `E:/MediaHub/src-tauri/src/stats.rs`.
//!
//! The reference module opened its OWN read-only connection to hub.db. Here the
//! caller passes an already-open [`Connection`] (the GPUI app holds one
//! read-only handle) plus the current unix time, so the aggregation is pure
//! over its inputs and unit-testable against an in-memory / temp fixture.
//!
//! Aggregates are computed with SQL over `watch_history` (optionally joined to
//! `library_items` on `path` for human titles). A row's watch time is its
//! `duration_sec` when `completed`, otherwise its `position_sec`. Nothing is
//! synthesized: an empty database yields zeros and `has_data = false` (the
//! frontend's honest empty state).

use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashSet;

/// One entry in the "top titles" ranking.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TopTitle {
    pub title: String,
    /// Total watch time for this title, in seconds.
    pub seconds: f64,
}

/// Aggregated watch statistics for the recap screen.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WatchStats {
    /// Total hours watched across all history (duration if completed, else
    /// position).
    pub total_hours_watched: f64,
    /// Number of distinct items watched.
    pub items_watched_count: i64,
    /// Hours watched since the start of the current (Mon-based, UTC) week.
    pub this_week_hours: f64,
    /// Top 5 titles by total watch time (join on `library_items.path`).
    pub top_titles: Vec<TopTitle>,
    /// Current consecutive-day watch streak, ending today or yesterday.
    pub streak_days: i64,
    /// False when the database has no watch history (drives the empty state).
    pub has_data: bool,
}

impl WatchStats {
    /// The honest empty state (no history / no `watch_history` table).
    pub fn empty() -> Self {
        WatchStats {
            total_hours_watched: 0.0,
            items_watched_count: 0,
            this_week_hours: 0.0,
            top_titles: Vec::new(),
            streak_days: 0,
            has_data: false,
        }
    }
}

const DAY_SECS: i64 = 86_400;

/// Watch time expression: completed rows contribute their full duration,
/// unfinished rows contribute their current position.
const WATCH_SECS_SQL: &str =
    "CASE WHEN wh.completed != 0 THEN wh.duration_sec ELSE wh.position_sec END";

/// Start (epoch secs) of the current week, Monday 00:00 UTC.
pub fn week_start_secs(now: i64) -> i64 {
    let days = now.div_euclid(DAY_SECS);
    // 1970-01-01 was a Thursday. Monday=0 weekday index for the epoch day.
    let weekday = (days + 3).rem_euclid(7);
    (days - weekday) * DAY_SECS
}

/// Longest run of consecutive days ending at `today` (or `today - 1`), given
/// the set of days that have any watch activity.
pub fn current_streak(days: &HashSet<i64>, today: i64) -> i64 {
    let mut cursor = if days.contains(&today) { today } else { today - 1 };
    let mut streak = 0;
    while days.contains(&cursor) {
        streak += 1;
        cursor -= 1;
    }
    streak
}

fn is_no_such_table(e: &rusqlite::Error) -> bool {
    e.to_string().contains("no such table")
}

/// Compute watch statistics from an open connection as of `now` (unix secs).
///
/// A hub.db whose `watch_history` table is absent (an old / partial database)
/// yields the honest empty state rather than an error — the same tolerance the
/// other hub.db readers apply. Any other schema failure surfaces verbatim.
pub fn compute(conn: &Connection, now: i64) -> Result<WatchStats, String> {
    let week_start = week_start_secs(now);
    let today = now.div_euclid(DAY_SECS);

    // Total watch time (all history).
    let total_secs: f64 = match conn.query_row(
        &format!("SELECT COALESCE(SUM({WATCH_SECS_SQL}), 0) FROM watch_history wh"),
        [],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(e) if is_no_such_table(&e) => return Ok(WatchStats::empty()),
        Err(e) => return Err(format!("total: {e}")),
    };

    // Distinct items watched.
    let items_watched_count: i64 = conn
        .query_row("SELECT COUNT(DISTINCT path) FROM watch_history", [], |r| {
            r.get(0)
        })
        .map_err(|e| format!("items: {e}"))?;

    let has_data = items_watched_count > 0;

    // Watch time this week.
    let week_secs: f64 = conn
        .query_row(
            &format!(
                "SELECT COALESCE(SUM({WATCH_SECS_SQL}), 0)
                   FROM watch_history wh
                  WHERE wh.watched_at >= ?1"
            ),
            params![week_start],
            |r| r.get(0),
        )
        .map_err(|e| format!("week: {e}"))?;

    // Top 5 titles by total watch time, joined to the library for titles.
    let mut top_titles = Vec::new();
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT li.title, COALESCE(SUM({WATCH_SECS_SQL}), 0) AS secs
                   FROM watch_history wh
                   JOIN library_items li ON li.path = wh.path
                  GROUP BY li.path
                  ORDER BY secs DESC, li.title ASC
                  LIMIT 5"
            ))
            .map_err(|e| format!("top prepare: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(TopTitle {
                    title: r.get(0)?,
                    seconds: r.get(1)?,
                })
            })
            .map_err(|e| format!("top query: {e}"))?;
        for row in rows {
            top_titles.push(row.map_err(|e| format!("top row: {e}"))?);
        }
    }

    // Distinct activity days for the streak.
    let mut days: HashSet<i64> = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT DISTINCT watched_at / ?1 FROM watch_history")
            .map_err(|e| format!("days prepare: {e}"))?;
        let rows = stmt
            .query_map(params![DAY_SECS], |r| r.get::<_, i64>(0))
            .map_err(|e| format!("days query: {e}"))?;
        for d in rows {
            days.insert(d.map_err(|e| format!("days row: {e}"))?);
        }
    }
    let streak_days = current_streak(&days, today);

    Ok(WatchStats {
        total_hours_watched: total_secs / 3600.0,
        items_watched_count,
        this_week_hours: week_secs / 3600.0,
        top_titles,
        streak_days,
        has_data,
    })
}

/// `WatchStats.tsx` `fmtHours`: `0` for non-finite/non-positive, integer ≥100,
/// one decimal ≥10, else two decimals.
pub fn fmt_hours(h: f64) -> String {
    if !h.is_finite() || h <= 0.0 {
        return "0".to_string();
    }
    if h >= 100.0 {
        format!("{}", h.round())
    } else if h >= 10.0 {
        format!("{h:.1}")
    } else {
        format!("{h:.2}")
    }
}

/// `WatchStats.tsx` `fmtDuration`: `Hh Mm`, `Mm`, or `Ns`.
pub fn fmt_duration(seconds: f64) -> String {
    let total = seconds.round() as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{total}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "galahub_watch_stats_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.db");
        (dir, db)
    }

    fn fixture(tag: &str) -> (PathBuf, PathBuf, Connection) {
        let (dir, db) = temp_db(tag);
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE library_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'video', added_at INTEGER NOT NULL,
                last_played_at INTEGER);
             CREATE TABLE watch_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source TEXT NOT NULL DEFAULT 'local', title TEXT NOT NULL,
                path TEXT NOT NULL, duration_sec REAL NOT NULL DEFAULT 0,
                position_sec REAL NOT NULL DEFAULT 0, watched_at INTEGER NOT NULL,
                completed INTEGER NOT NULL DEFAULT 0);
             INSERT INTO library_items (path, title, kind, added_at) VALUES
               ('a.mp4', 'Big Movie', 'video', 1),
               ('b.mp4', 'Small Show', 'video', 2),
               ('c.mp4', 'Never Watched', 'video', 3);",
        )
        .unwrap();
        (dir, db, c)
    }

    // 2026-12-23 08:26:40 UTC (a Wednesday).
    const NOW: i64 = 1_798_000_000;

    #[test]
    fn week_start_is_monday_utc() {
        // 1970-01-01 (Thursday) -> the week started 1969-12-29 (Monday).
        assert_eq!(week_start_secs(0), -3 * DAY_SECS);
        // A Monday 00:00 maps to itself.
        let mon = 4 * DAY_SECS; // 1970-01-05 is a Monday
        assert_eq!(week_start_secs(mon), mon);
        // Known: NOW is a Wednesday; the Monday that week is 2 days earlier.
        let now_days = NOW.div_euclid(DAY_SECS);
        let weekday = (now_days + 3).rem_euclid(7);
        assert_eq!(weekday, 2, "NOW should be a Wednesday (Mon=0)");
        assert_eq!(week_start_secs(NOW), (now_days - 2) * DAY_SECS);
    }

    #[test]
    fn streak_counts_consecutive_days_ending_today_or_yesterday() {
        let today = 100;
        let d = |v: i64| v;
        // Empty -> 0.
        assert_eq!(current_streak(&HashSet::new(), today), 0);
        // Today + two prior days -> 3.
        let mut s = HashSet::new();
        s.extend([d(100), d(99), d(98)]);
        assert_eq!(current_streak(&s, today), 3);
        // A gap breaks it.
        s.insert(d(96));
        assert_eq!(current_streak(&s, today), 3);
        // Ending yesterday (nothing today) still counts.
        let mut y = HashSet::new();
        y.extend([d(99), d(98)]);
        assert_eq!(current_streak(&y, today), 2);
        // Nothing today or yesterday -> 0.
        assert_eq!(current_streak(&HashSet::new(), today), 0);
        let mut old = HashSet::new();
        old.insert(d(50));
        assert_eq!(current_streak(&old, today), 0);
    }

    #[test]
    fn empty_history_is_the_honest_empty_state() {
        let (_dir, _db, c) = fixture("empty");
        let s = compute(&c, NOW).unwrap();
        assert!(!s.has_data);
        assert_eq!(s.items_watched_count, 0);
        assert_eq!(s.total_hours_watched, 0.0);
        assert!(s.top_titles.is_empty());
    }

    #[test]
    fn missing_watch_history_table_is_empty_not_an_error() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE library_items (id INTEGER PRIMARY KEY, path TEXT);")
            .unwrap();
        let s = compute(&c, NOW).unwrap();
        assert!(!s.has_data);
    }

    #[test]
    fn aggregates_match_the_reference_sql() {
        let (_dir, _db, c) = fixture("agg");
        // Big Movie: completed 7200s (2h). Small Show: unfinished 1800s (0.5h).
        // A stray path with no library row contributes to totals but not top.
        c.execute_batch(&format!(
            "INSERT INTO watch_history (source,title,path,duration_sec,position_sec,watched_at,completed) VALUES
               ('local','Big Movie','a.mp4',7200.0,7200.0,{},1),
               ('local','Small Show','b.mp4',3600.0,1800.0,{},0),
               ('nepu','Big Movie','a.mp4',7200.0,7200.0,{},1),
               ('local','Stray','gone.mp4',60.0,60.0,{},1);",
            NOW - 100,  // this week (Wed)
            NOW - DAY_SECS - 100, // yesterday
            NOW - 2 * DAY_SECS,   // two days ago
            NOW - 9 * DAY_SECS,   // last week
        ))
        .unwrap();
        let s = compute(&c, NOW).unwrap();
        assert!(s.has_data);
        // 7200 + 1800 + 7200 + 60 = 16260s = 4.51666...h
        assert!((s.total_hours_watched - 16260.0 / 3600.0).abs() < 1e-9);
        // Distinct paths: a.mp4, b.mp4, gone.mp4.
        assert_eq!(s.items_watched_count, 3);
        // This week (Mon..Wed): the three recent rows (NOW-100, NOW-1d, NOW-2d)
        // fall on Wed/Tue/Mon -> 7200 + 1800 + 7200 = 16200s = 4.5h.
        assert!((s.this_week_hours - 4.5).abs() < 1e-9);
        // Top titles: Big Movie 14400s, Small Show 1800s (Stray has no lib row).
        assert_eq!(s.top_titles.len(), 2);
        assert_eq!(s.top_titles[0].title, "Big Movie");
        assert!((s.top_titles[0].seconds - 14400.0).abs() < 1e-9);
        assert_eq!(s.top_titles[1].title, "Small Show");
        // Streak: rows on days NOW, NOW-1, NOW-2 -> 3 (NOW-9 is a gap).
        assert_eq!(s.streak_days, 3);
    }

    #[test]
    fn fmt_helpers_match_the_tsx() {
        assert_eq!(fmt_hours(0.0), "0");
        assert_eq!(fmt_hours(-3.0), "0");
        assert_eq!(fmt_hours(f64::NAN), "0");
        assert_eq!(fmt_hours(3.14159), "3.14");
        assert_eq!(fmt_hours(12.34), "12.3");
        assert_eq!(fmt_hours(123.9), "124");
        assert_eq!(fmt_duration(0.0), "0s");
        assert_eq!(fmt_duration(45.0), "45s");
        assert_eq!(fmt_duration(125.0), "2m");
        assert_eq!(fmt_duration(3725.0), "1h 2m");
    }
}
