//! Calendar page model (U5, I6 concept): the real `releases_watchlist` rows
//! grouped by release day, the month grid, and the filter chips.
//!
//! Pure civil-date math (no chrono dependency, same approach as
//! `library::fmt_date`). Dates are UTC `YYYY-MM-DD`; a row without a valid
//! date goes to an honest "No date confirmed" (TBA) group at the bottom — the
//! calendar never invents a date.

use galahub_core::db::WatchItem;
use galahub_core::releases::UpcomingItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarChip {
    All,
    Movies,
    Tv,
    Anime,
    Tracked,
}

/// Chips in I6 concept order. "In Cinemas" / "Streaming" (release medium) is
/// not stored in `releases_watchlist`, so it is not offered as a fake filter;
/// Tracked = `watched = 1` (the reference heart/track flag).
pub const CAL_CHIPS: [CalendarChip; 5] = [
    CalendarChip::All,
    CalendarChip::Movies,
    CalendarChip::Tv,
    CalendarChip::Anime,
    CalendarChip::Tracked,
];

impl CalendarChip {
    pub fn label(self) -> &'static str {
        match self {
            CalendarChip::All => "All",
            CalendarChip::Movies => "Movies",
            CalendarChip::Tv => "TV",
            CalendarChip::Anime => "Anime",
            CalendarChip::Tracked => "Tracked",
        }
    }

    pub fn matches(self, w: &WatchItem) -> bool {
        match self {
            CalendarChip::All => true,
            CalendarChip::Movies => w.kind.eq_ignore_ascii_case("movie"),
            CalendarChip::Tv => w.kind.eq_ignore_ascii_case("tv"),
            CalendarChip::Anime => w.kind.eq_ignore_ascii_case("anime"),
            CalendarChip::Tracked => w.watched,
        }
    }
}

/// Pill label for a row's `kind` (`movie` -> `Movie`, `tv` -> `TV`, ...).
pub fn kind_label(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "movie" => "Movie".to_string(),
        "tv" => "TV".to_string(),
        "anime" => "Anime".to_string(),
        "" => "Release".to_string(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => "Release".to_string(),
            }
        }
    }
}

/// `YYYY-MM-DD` (optionally followed by a time) -> `(y, m, d)`; `None` for
/// blank or malformed strings and impossible days (2026-02-30).
pub fn parse_ymd(s: &str) -> Option<(i32, u32, u32)> {
    let s = s.trim();
    if s.len() < 10 {
        return None;
    }
    let date = &s[..10];
    let mut parts = date.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    Some((y, m, d))
}

pub fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's civil-from-days inverse).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let m = m as i64;
    let d = d as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + if m <= 2 { 1 } else { 0 }) as i32, m as u32, d as u32)
}

/// Weekday with Monday = 0 ... Sunday = 6.
pub fn weekday_mon0(y: i32, m: u32, d: u32) -> usize {
    (days_from_civil(y, m, d) + 3).rem_euclid(7) as usize
}

pub const WEEKDAYS: [&str; 7] = [
    "MONDAY",
    "TUESDAY",
    "WEDNESDAY",
    "THURSDAY",
    "FRIDAY",
    "SATURDAY",
    "SUNDAY",
];

pub const MONTHS: [&str; 12] = [
    "JANUARY",
    "FEBRUARY",
    "MARCH",
    "APRIL",
    "MAY",
    "JUNE",
    "JULY",
    "AUGUST",
    "SEPTEMBER",
    "OCTOBER",
    "NOVEMBER",
    "DECEMBER",
];

/// "December 2026" (month pill / panel title).
pub fn month_label(y: i32, m: u32) -> String {
    let title = match m {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        _ => "December",
    };
    format!("{title} {y}")
}

/// "FRIDAY · 25 DECEMBER 2026" (group header).
pub fn day_header(y: i32, m: u32, d: u32) -> String {
    let m = m.clamp(1, 12) as usize;
    format!("{} · {} {} {}", WEEKDAYS[weekday_mon0(y, m as u32, d)], d, MONTHS[m - 1], y)
}

/// "25 DEC" (date block on a release row).
pub fn date_block(_y: i32, m: u32, d: u32) -> String {
    let m = m.clamp(1, 12) as usize;
    let short = &MONTHS[m - 1][..3];
    format!("{d} {short}")
}

/// `(year, month)` shifted by `delta` months (wraps across years).
pub fn shift_month(y: i32, m: u32, delta: i32) -> (i32, u32) {
    let idx = y * 12 + (m.clamp(1, 12) as i32 - 1) + delta;
    (idx.div_euclid(12), (idx.rem_euclid(12) + 1) as u32)
}

/// Today's UTC date from a unix timestamp (seconds).
pub fn ymd_from_unix(secs: i64) -> (i32, u32, u32) {
    civil_from_days(secs.div_euclid(86_400))
}

/// Normalize a `YYYY-MM-DD` string to zero-padded canonical form.
pub fn norm_date(s: &str) -> Option<String> {
    let (y, m, d) = parse_ymd(s)?;
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// One cell of the month grid (Monday first). `day == None` is a leading or
/// trailing blank; `has_release` marks days with a real watchlist release;
/// `is_today` marks the real current UTC day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayCell {
    pub day: Option<u32>,
    pub has_release: bool,
    pub is_today: bool,
}

/// Always 42 cells (6 weeks x 7 days) so the panel height is stable.
pub fn month_cells(
    y: i32,
    m: u32,
    items: &[WatchItem],
    today: (i32, u32, u32),
) -> Vec<DayCell> {
    let m = m.clamp(1, 12);
    let lead = weekday_mon0(y, m, 1);
    let total = days_in_month(y, m);
    let mut marked = vec![false; total as usize + 1];
    for w in items {
        if let Some((dy, dm, dd)) = parse_ymd(&w.release_date) {
            if dy == y && dm == m {
                marked[dd as usize] = true;
            }
        }
    }
    let mut out = Vec::with_capacity(42);
    for _ in 0..lead {
        out.push(DayCell { day: None, has_release: false, is_today: false });
    }
    for d in 1..=total {
        out.push(DayCell {
            day: Some(d),
            has_release: marked[d as usize],
            is_today: today == (y, m, d),
        });
    }
    while out.len() < 42 {
        out.push(DayCell { day: None, has_release: false, is_today: false });
    }
    out
}

/// One day group of release rows. `tba` groups rows with no confirmed date
/// (blank or malformed `release_date`) — always last, never given a fake date.
#[derive(Debug, Clone, PartialEq)]
pub struct DayGroup {
    pub date: String,
    pub header: String,
    pub rows: Vec<WatchItem>,
    pub tba: bool,
}

/// Group real watchlist rows by release day: dated groups ascending by date
/// (soonest first), rows inside a group by title, then the TBA group.
pub fn group(items: &[WatchItem]) -> Vec<DayGroup> {
    let mut dated: Vec<(String, WatchItem)> = Vec::new();
    let mut tba: Vec<WatchItem> = Vec::new();
    for w in items {
        match norm_date(&w.release_date) {
            Some(d) => dated.push((d, w.clone())),
            None => tba.push(w.clone()),
        }
    }
    if dated.is_empty() && tba.is_empty() {
        return Vec::new();
    }
    dated.sort_by(|a, b| {
        a.0.cmp(&b.0)
            // Tracked rows sort before untracked ones inside each date group.
            .then_with(|| b.1.watched.cmp(&a.1.watched))
            .then_with(|| a.1.title.to_lowercase().cmp(&b.1.title.to_lowercase()))
            .then_with(|| a.1.kind.cmp(&b.1.kind))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    let mut out: Vec<DayGroup> = Vec::new();
    for (d, w) in dated {
        let same = out.last().map(|g| g.date == d).unwrap_or(false);
        if !same {
            let header = parse_ymd(&d)
                .map(|(y, m, dd)| day_header(y, m, dd))
                .unwrap_or_else(|| d.clone());
            out.push(DayGroup { date: d.clone(), header, rows: Vec::new(), tba: false });
        }
        if let Some(g) = out.last_mut() {
            g.rows.push(w);
        }
    }
    if !tba.is_empty() {
        tba.sort_by(|a, b| {
            b.watched
                .cmp(&a.watched)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.id.cmp(&b.id))
        });
        out.push(DayGroup {
            date: String::new(),
            header: "TBA · NO DATE CONFIRMED".to_string(),
            rows: tba,
            tba: true,
        });
    }
    out
}

/// Filter rows by chip and a case-insensitive title substring (search box).
pub fn filter(items: &[WatchItem], chip: CalendarChip, query: &str) -> Vec<WatchItem> {
    let q = query.trim().to_lowercase();
    items
        .iter()
        .filter(|w| chip.matches(w))
        .filter(|w| q.is_empty() || w.title.to_lowercase().contains(&q))
        .cloned()
        .collect()
}

/// TMDB image CDN prefix for a release poster (w342, the size the on-disk
/// store keeps). Matches `galahub_core::poster_store::POSTER_SIZE`.
pub const TMDB_POSTER_PREFIX: &str = "https://image.tmdb.org/t/p/w342";

/// Build the TMDB w342 poster URL for a `releases_watchlist.poster_path` (a
/// TMDB relative path like `/abc.jpg`). Returns `None` for a blank value or one
/// that is already an absolute URL (some rows may store a full URL) — never a
/// fabricated path. The result maps straight onto the on-disk art store via
/// [`galahub_core::poster_store::key_from_url`].
pub fn release_poster_url(poster_path: &str) -> Option<String> {
    let p = poster_path.trim();
    if p.is_empty() {
        return None;
    }
    if p.starts_with("http://") || p.starts_with("https://") {
        return Some(p.to_string());
    }
    if p.starts_with('/') {
        return Some(format!("{TMDB_POSTER_PREFIX}{p}"));
    }
    None
}

/// One row of the merged Calendar view: either a tracked `releases_watchlist`
/// release or an *untracked* release sourced from TMDB for the shown month. The
/// `tracked` flag lets the UI distinguish a followed release from a "just
/// showing what's out this month" one — the owner's "show not-tracked movies
/// too" ask.
#[allow(dead_code)] // wired into the Calendar surface in wave 2
#[derive(Debug, Clone, PartialEq)]
pub struct CalendarRow {
    pub kind: String,
    pub tmdb_id: i64,
    pub title: String,
    /// `YYYY-MM-DD`, or `""` for a genuinely un-dated (TBA) release.
    pub release_date: String,
    pub poster_path: Option<String>,
    /// True when this release is on the user's `releases_watchlist`.
    pub tracked: bool,
}

#[allow(dead_code)] // wired into the Calendar surface in wave 2
impl CalendarRow {
    /// Present this row as a [`WatchItem`] so the existing calendar grouping /
    /// month-grid helpers can render the merged list unchanged.
    pub fn as_watch_item(&self) -> WatchItem {
        WatchItem {
            kind: self.kind.clone(),
            id: self.tmdb_id,
            title: self.title.clone(),
            poster_path: self.poster_path.clone(),
            release_date: self.release_date.clone(),
            watched: self.tracked,
            added_at: 0,
            notify: false,
            notified: false,
        }
    }
}

/// Canonicalise a title for matching: drop bracketed tags / years (`[4K]`,
/// `(2022)`) but keep sequel numerals ("Night 2" ≠ "Night"), then reduce to
/// lowercase ASCII alphanumerics. Mirrors the reference `canonTitle` in
/// `Nepu.tsx` so a Home pick matches the same card the calendar would.
#[allow(dead_code)] // wired into the Calendar surface in wave 2
pub fn norm_title(s: &str) -> String {
    let mut cleaned = String::new();
    let mut depth: i32 = 0;
    for ch in s.chars() {
        match ch {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = (depth - 1).max(0),
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    cleaned
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Locate an existing merged row for a release, matching by TMDB id first and
/// falling back to normalised `(title, date)`. This is the dedupe predicate.
#[allow(dead_code)] // wired into the Calendar surface in wave 2
fn locate(rows: &[CalendarRow], id: i64, title: &str, date: &str) -> Option<usize> {
    let td = format!(
        "{}|{}",
        norm_title(title),
        norm_date(date).unwrap_or_else(|| date.trim().to_string())
    );
    rows.iter().position(|r| {
        (id > 0 && r.tmdb_id == id)
            || format!(
                "{}|{}",
                norm_title(&r.title),
                norm_date(&r.release_date).unwrap_or_else(|| r.release_date.trim().to_string())
            ) == td
    })
}

/// Merge the user's tracked `releases_watchlist` rows with the month's TMDB
/// upcoming releases into one chronological calendar list.
///
/// A release present in BOTH sources is one row, flagged `tracked = true` (its
/// poster/date are filled from whichever source has them). Dedupe is by TMDB id,
/// or by normalised title + date when no id is available. Dated rows sort
/// soonest-first; un-dated rows fall to the honest TBA tail.
#[allow(dead_code)] // wired into the Calendar surface in wave 2
pub fn merge_upcoming(watchlist: &[WatchItem], upcoming: &[UpcomingItem]) -> Vec<CalendarRow> {
    let mut rows: Vec<CalendarRow> = Vec::new();
    // 1) The user's tracked releases first (so their poster/date win).
    for w in watchlist {
        if locate(&rows, w.id, &w.title, &w.release_date).is_some() {
            continue;
        }
        rows.push(CalendarRow {
            kind: w.kind.clone(),
            tmdb_id: w.id,
            title: w.title.clone(),
            release_date: norm_date(&w.release_date)
                .unwrap_or_else(|| w.release_date.trim().to_string()),
            poster_path: w.poster_path.clone(),
            tracked: true,
        });
    }
    // 2) The month's TMDB releases — tracked when they match a watchlist row.
    for u in upcoming {
        if let Some(i) = locate(&rows, u.tmdb_id, &u.title, &u.release_date) {
            let r = &mut rows[i];
            r.tracked = true;
            if r.poster_path.is_none() {
                r.poster_path = u.poster_path.clone();
            }
            if r.release_date.trim().is_empty() {
                r.release_date = u.release_date.trim().to_string();
            }
            if r.kind.trim().is_empty() {
                r.kind = u.kind.clone();
            }
            if r.title.trim().is_empty() {
                r.title = u.title.clone();
            }
            continue;
        }
        rows.push(CalendarRow {
            kind: u.kind.clone(),
            tmdb_id: u.tmdb_id,
            title: u.title.clone(),
            release_date: u.release_date.trim().to_string(),
            poster_path: u.poster_path.clone(),
            tracked: false,
        });
    }
    rows.sort_by(|a, b| {
        let (da, db) = (a.release_date.trim(), b.release_date.trim());
        match (da.is_empty(), db.is_empty()) {
            (true, true) => b
                .tracked
                .cmp(&a.tracked)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => da
                .cmp(db)
                // Tracked rows sort before untracked ones within a date group.
                .then_with(|| b.tracked.cmp(&a.tracked))
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
        }
    });
    rows
}

/// The TMDB w342 poster URL for an upcoming item's `poster_path`, reusing the
/// module's existing CDN base ([`release_poster_url`]). `None` for a blank path
/// — no fabricated poster.
#[allow(dead_code)] // wired into the Calendar surface in wave 2
pub fn upcoming_poster_url(poster_path: Option<&str>) -> Option<String> {
    poster_path.and_then(release_poster_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(kind: &str, id: i64, title: &str, date: &str, watched: bool) -> WatchItem {
        WatchItem {
            kind: kind.into(),
            id,
            title: title.into(),
            poster_path: None,
            release_date: date.into(),
            watched,
            added_at: 1,
            notify: false,
            notified: false,
        }
    }

    #[test]
    fn parse_ymd_is_strict() {
        assert_eq!(parse_ymd("2026-12-25"), Some((2026, 12, 25)));
        assert_eq!(parse_ymd(" 2027-01-08 10:00"), Some((2027, 1, 8)));
        assert_eq!(parse_ymd("2024-02-29"), Some((2024, 2, 29)));
        for bad in ["", "soon", "2026-13-01", "2026-02-29", "2026-02-30", "2026-12", "2026-00-10", "2026-12-00"] {
            assert_eq!(parse_ymd(bad), None, "{bad:?} must be rejected");
        }
        assert_eq!(norm_date("2026-1-5"), None);
        assert_eq!(norm_date("2026-12-25"), Some("2026-12-25".into()));
    }

    #[test]
    fn civil_roundtrip_and_weekdays() {
        for (y, m, d) in [(1970, 1, 1), (2024, 2, 29), (2026, 12, 23), (2026, 12, 25), (2027, 1, 8)] {
            let z = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(z), (y, m, d));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday_mon0(1970, 1, 1), 3); // Thursday
        assert_eq!(weekday_mon0(2026, 12, 25), 4); // Friday
        assert_eq!(weekday_mon0(2026, 12, 23), 2); // Wednesday
        assert_eq!(ymd_from_unix(0), (1970, 1, 1));
        assert_eq!(ymd_from_unix(days_from_civil(2026, 12, 23) * 86_400 + 3600), (2026, 12, 23));
    }

    #[test]
    fn labels_match_the_concept() {
        assert_eq!(month_label(2026, 12), "December 2026");
        assert_eq!(day_header(2026, 12, 25), "FRIDAY · 25 DECEMBER 2026");
        assert_eq!(day_header(2026, 12, 31), "THURSDAY · 31 DECEMBER 2026");
        assert_eq!(day_header(2027, 1, 8), "FRIDAY · 8 JANUARY 2027");
        assert_eq!(date_block(2026, 12, 25), "25 DEC");
        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
        assert_eq!(shift_month(2026, 6, -13), (2025, 5));
        assert_eq!(kind_label("movie"), "Movie");
        assert_eq!(kind_label("tv"), "TV");
        assert_eq!(kind_label("anime"), "Anime");
        assert_eq!(kind_label(""), "Release");
        assert_eq!(kind_label("special"), "Special");
    }

    #[test]
    fn month_cells_marks_real_release_days_and_today() {
        let rows = vec![
            w("movie", 1, "A", "2026-12-25", true),
            w("tv", 2, "B", "2027-01-08", true),
            w("anime", 3, "C", "", false),
            w("movie", 4, "D", "2026-12-25", false),
        ];
        let cells = month_cells(2026, 12, &rows, (2026, 12, 23));
        assert_eq!(cells.len(), 42);
        assert_eq!(cells[0].day, None);
        assert_eq!(cells[1].day, Some(1)); // 1 Dec 2026 is a Tuesday
        assert_eq!(cells[1].has_release, false);
        let day = |n: u32| *cells.iter().find(|c| c.day == Some(n)).unwrap();
        assert!(day(25).has_release);
        assert!(!day(24).has_release);
        assert!(day(23).is_today);
        assert!(!day(25).is_today);
        assert_eq!(cells[31].day, Some(31));
        assert!(cells[32..].iter().all(|c| c.day.is_none()));
        // A month not shown in December does not leak marks.
        assert!(!cells.iter().any(|c| c.day == Some(8) && c.has_release));
    }

    #[test]
    fn group_sorts_by_date_and_puts_tba_last() {
        assert!(group(&[]).is_empty());
        let rows = vec![
            w("tv", 5, "Stranger Things S5", "2026-12-31", true),
            w("movie", 2, "The Bride!", "", false),
            w("movie", 1, "Jumanji: Open World", "2026-12-25", true),
            w("anime", 9, "Aura: Genesis", "2027-01-08", true),
        ];
        let g = group(&rows);
        assert_eq!(g.len(), 4);
        assert_eq!(g[0].header, "FRIDAY · 25 DECEMBER 2026");
        assert_eq!(g[1].header, "THURSDAY · 31 DECEMBER 2026");
        assert_eq!(g[2].header, "FRIDAY · 8 JANUARY 2027");
        assert!(g[3].tba);
        assert_eq!(g[3].header, "TBA · NO DATE CONFIRMED");
        assert_eq!(g[3].rows[0].title, "The Bride!");
        assert!(!g[0].tba && g[0].date == "2026-12-25");

        let same_day = group(&[
            w("tv", 2, "zeta", "2026-12-25", false),
            w("movie", 1, "Alpha", "2026-12-25", false),
        ]);
        assert_eq!(same_day.len(), 1);
        assert_eq!(same_day[0].rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Alpha", "zeta"]);
    }

    #[test]
    fn tracked_rows_sort_before_untracked_within_a_day() {
        // Tracked status beats title order inside one date group: the tracked
        // "zeta" comes before the untracked "Alpha", not after it.
        let g = group(&[
            w("movie", 1, "Alpha", "2026-12-25", false),
            w("tv", 2, "zeta", "2026-12-25", true),
            w("movie", 3, "Beta", "2026-12-25", false),
        ]);
        assert_eq!(g.len(), 1);
        assert_eq!(
            g[0].rows.iter().map(|r| (r.title.as_str(), r.watched)).collect::<Vec<_>>(),
            [("zeta", true), ("Alpha", false), ("Beta", false)]
        );
        // And inside the TBA group too.
        let tba = group(&[
            w("movie", 1, "Alpha", "", false),
            w("tv", 2, "zeta", "", true),
        ]);
        assert_eq!(tba[0].rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["zeta", "Alpha"]);
    }

    #[test]
    fn chips_and_search_filter_real_rows() {
        let rows = vec![
            w("movie", 1, "Jumanji", "2026-12-25", true),
            w("tv", 2, "Stranger Things S5", "2026-12-31", false),
            w("anime", 3, "Aura: Genesis", "2027-01-08", true),
        ];
        let labels: Vec<&str> = CAL_CHIPS.iter().map(|c| c.label()).collect();
        assert_eq!(labels, ["All", "Movies", "TV", "Anime", "Tracked"]);
        let ids = |c: CalendarChip, q: &str| -> Vec<i64> {
            filter(&rows, c, q).iter().map(|w| w.id).collect()
        };
        assert_eq!(ids(CalendarChip::All, ""), vec![1, 2, 3]);
        assert_eq!(ids(CalendarChip::Movies, ""), vec![1]);
        assert_eq!(ids(CalendarChip::Tv, ""), vec![2]);
        assert_eq!(ids(CalendarChip::Anime, ""), vec![3]);
        assert_eq!(ids(CalendarChip::Tracked, ""), vec![1, 3]);
        assert_eq!(ids(CalendarChip::All, "  STRANGER "), vec![2]);
        assert!(filter(&rows, CalendarChip::All, "nothing").is_empty());
    }

    #[test]
    fn release_poster_url_uses_tmdb_w342_or_none() {
        assert_eq!(
            release_poster_url("/ntjF2gemedf3ZcWzARGt6cuZlnJ.jpg").as_deref(),
            Some("https://image.tmdb.org/t/p/w342/ntjF2gemedf3ZcWzARGt6cuZlnJ.jpg")
        );
        // An already-absolute URL is passed through.
        assert_eq!(
            release_poster_url("https://image.tmdb.org/t/p/w342/x.jpg").as_deref(),
            Some("https://image.tmdb.org/t/p/w342/x.jpg")
        );
        // Blank / relative-without-slash are honest None (no fabricated path).
        assert_eq!(release_poster_url(""), None);
        assert_eq!(release_poster_url("   "), None);
        assert_eq!(release_poster_url("poster.jpg"), None);
    }

    // ---- merged calendar (watchlist + TMDB upcoming) -----------------------

    fn up(kind: &str, id: i64, title: &str, date: &str, poster: Option<&str>) -> UpcomingItem {
        UpcomingItem {
            tmdb_id: id,
            kind: kind.into(),
            title: title.into(),
            release_date: date.into(),
            poster_path: poster.map(|s| s.to_string()),
            overview: String::new(),
        }
    }

    #[test]
    fn merge_marks_tracked_and_adds_untracked() {
        let wl = vec![w("movie", 101, "Jumanji: Open World", "2026-12-25", true)];
        let up = vec![
            up("movie", 101, "Jumanji: Open World", "2026-12-25", Some("/j.jpg")),
            up("movie", 999, "Untracked Indie", "2026-12-20", Some("/u.jpg")),
            up("tv", 201, "Stranger Things S5", "2026-12-31", None),
        ];
        let rows = merge_upcoming(&wl, &up);
        assert_eq!(rows.len(), 3);
        let by = |t: &str| rows.iter().find(|r| r.title == t).unwrap().clone();
        assert!(by("Jumanji: Open World").tracked);
        // The watchlist row had no poster; the TMDB one filled it.
        assert_eq!(by("Jumanji: Open World").poster_path.as_deref(), Some("/j.jpg"));
        assert!(!by("Untracked Indie").tracked);
        assert_eq!(by("Untracked Indie").tmdb_id, 999);
        // Sorted soonest-first.
        assert_eq!(
            rows.iter().map(|r| r.release_date.as_str()).collect::<Vec<_>>(),
            ["2026-12-20", "2026-12-25", "2026-12-31"]
        );
    }

    #[test]
    fn merge_dedupes_by_title_and_date_when_ids_differ() {
        // The watchlist row has id 0 (unknown); the TMDB row has a real id.
        let wl = vec![w("movie", 0, "Mystery Film [4K]", "2026-12-10", true)];
        let up = vec![up("movie", 555, "Mystery Film", "2026-12-10", Some("/m.jpg"))];
        let rows = merge_upcoming(&wl, &up);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].tracked);
        assert_eq!(rows[0].tmdb_id, 0, "the tracked watchlist row's id is kept");
        assert_eq!(rows[0].poster_path.as_deref(), Some("/m.jpg"));
    }

    #[test]
    fn merge_puts_tba_last_and_keeps_untracked_undated_rows() {
        let wl = vec![w("movie", 1, "Dated", "2026-12-01", true)];
        let up = vec![up("movie", 2, "No Date", "", Some("/n.jpg"))];
        let rows = merge_upcoming(&wl, &up);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "Dated");
        assert_eq!(rows[1].title, "No Date");
        assert!(rows[1].release_date.is_empty());
        assert!(!rows[1].tracked);
    }

    #[test]
    fn merge_empty_sources_and_poster_helper() {
        assert!(merge_upcoming(&[], &[]).is_empty());
        let rows = merge_upcoming(&[], &[up("movie", 7, "Solo", "2026-12-05", None)]);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].tracked);
        assert_eq!(
            upcoming_poster_url(Some("/x.jpg")).as_deref(),
            Some("https://image.tmdb.org/t/p/w342/x.jpg")
        );
        assert_eq!(upcoming_poster_url(None), None);
        assert_eq!(upcoming_poster_url(Some("")), None);
        assert!(!rows[0].as_watch_item().watched, "tracked flag flows to the WatchItem");
        assert_eq!(norm_title("A Quiet Place (2018) [4K]"), "aquietplace");
        assert_eq!(norm_title("Night 2"), "night2");
    }
}
