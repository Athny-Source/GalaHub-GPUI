//! RSS Watch page model (UI half of `galahub_core::rss_watch`).
//!
//! Pure formatting / presentation helpers for the Watchlist RSS surface,
//! mirroring the reference `RssWatch.tsx` copy (`ACTION_LABEL`, `fmtWhen`, the
//! status-count line and the poll-summary line). Everything here is pure so it
//! is unit-tested directly; the shell owns the actual hub.db reads and gated
//! writes.

use galahub_core::rss_watch::{RssItem, RssStatus, PollSummary};

/// Friendly badge text for a recorded entry action (reference `ACTION_LABEL`,
/// plus this port's `matched` outcome).
pub fn action_label(action: &str) -> &'static str {
    match action {
        "baseline" => "Seen (baseline)",
        "matched" => "★ Matched",
        "torrent" => "Torrent",
        "seen" => "New (seen)",
        "skipped" => "Skipped",
        "error" => "Error",
        _ => "Seen",
    }
}

/// Whether an action should be shown with the accent (matched / torrent / seen)
/// rather than the dim baseline/skip styling.
pub fn action_is_active(action: &str) -> bool {
    matches!(action, "matched" | "torrent" | "seen" | "download")
}

/// `YYYY-MM-DD HH:MM` (UTC) for a unix timestamp, via the Calendar module's
/// civil-date math (no chrono dependency).
fn stamp_utc(epoch: i64) -> String {
    let days = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400);
    let (y, m, d) = crate::releases::civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// Relative "last checked" text (reference `fmtWhen`): `never` for a missing
/// stamp, `just now` / `N min ago` / `N h ago`, else an absolute UTC stamp.
pub fn fmt_when(epoch: Option<i64>, now: i64) -> String {
    let Some(ts) = epoch.filter(|t| *t > 0) else {
        return "never".to_string();
    };
    let diff = now - ts;
    if diff < 0 || diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{} min ago", diff / 60)
    } else if diff < 86_400 {
        format!("{} h ago", diff / 3600)
    } else {
        stamp_utc(ts)
    }
}

/// Feed display title: the name when set, else the URL (reference
/// `f.name || f.url`).
pub fn feed_title(name: &str, url: &str) -> String {
    let n = name.trim();
    if n.is_empty() {
        url.to_string()
    } else {
        n.to_string()
    }
}

/// The header count line (reference `.mh-rss-statuscount`).
pub fn status_line(status: &RssStatus, now: i64) -> String {
    format!(
        "{} feed(s) · {} item(s) · last check {}",
        status.feeds,
        status.items,
        fmt_when(status.last_check, now)
    )
}

/// The honest result line after a forced poll (reference `pollNow` message).
pub fn poll_summary_line(summary: &PollSummary) -> String {
    let mut parts = vec![
        format!("{} feed(s) polled", summary.feeds),
        format!("{} new", summary.new_items),
        format!("{} dup", summary.duplicates),
        format!("{} matched", summary.matched),
        format!("{} skipped", summary.skipped),
    ];
    if !summary.errors.is_empty() {
        parts.push(format!("{} error(s): {}", summary.errors.len(), summary.errors[0]));
    }
    parts.join(" · ")
}

/// The honest "added" line after a subscribe (reference `addFeed` message).
pub fn add_result_line(item_count: i64, last_error: Option<&str>) -> String {
    match last_error {
        Some(e) => format!("Added, but first fetch failed: {e}"),
        None => format!(
            "Subscribed — {} entr{} seen (baseline; new items will be flagged).",
            item_count,
            if item_count == 1 { "y" } else { "ies" }
        ),
    }
}

/// How many recorded items are genuinely matched watchlist entries.
pub fn matched_count(items: &[RssItem]) -> usize {
    items.iter().filter(|i| i.is_matched()).count()
}

/// Whether a typed feed URL is acceptable to submit (http(s), non-empty). The
/// core re-validates; this only gates the button.
pub fn is_submittable(url: &str) -> bool {
    let u = url.trim();
    u.starts_with("http://") || u.starts_with("https://")
}

/// The honest note for an entry we cannot auto-grab on Linux (no torrent
/// client wired, no download queue wired from this page).
pub fn item_action_note(item: &RssItem) -> String {
    let link = item.link.clone().unwrap_or_default();
    if link.is_empty() {
        return format!("“{}” has no link to open.", item.title);
    }
    if link.starts_with("magnet:") || link.to_ascii_lowercase().contains(".torrent") {
        return format!(
            "“{}”: torrent link — no torrent client is wired on Linux; the link is stored in hub.db.",
            item.title
        );
    }
    format!("Playing “{}”…", item.title)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(action: &str) -> RssItem {
        RssItem {
            guid: "1:g".into(),
            feed_id: 1,
            title: "T".into(),
            link: Some("https://x/a".into()),
            magnet: None,
            pub_date: None,
            seen_at: 100,
            action: action.into(),
            action_detail: None,
        }
    }

    const NOW: i64 = 1_798_000_000; // 2026-12-23 08:26:40 UTC

    #[test]
    fn action_labels_and_active_flags() {
        assert_eq!(action_label("baseline"), "Seen (baseline)");
        assert_eq!(action_label("matched"), "★ Matched");
        assert_eq!(action_label("torrent"), "Torrent");
        assert_eq!(action_label("seen"), "New (seen)");
        assert_eq!(action_label("skipped"), "Skipped");
        assert_eq!(action_label("error"), "Error");
        assert_eq!(action_label("weird"), "Seen");
        assert!(action_is_active("matched") && action_is_active("torrent"));
        assert!(!action_is_active("baseline") && !action_is_active("skipped"));
    }

    #[test]
    fn fmt_when_is_relative_then_absolute() {
        assert_eq!(fmt_when(None, NOW), "never");
        assert_eq!(fmt_when(Some(0), NOW), "never");
        assert_eq!(fmt_when(Some(NOW), NOW), "just now");
        assert_eq!(fmt_when(Some(NOW - 5 * 60), NOW), "5 min ago");
        assert_eq!(fmt_when(Some(NOW - 3 * 3600), NOW), "3 h ago");
        // Older than a day -> absolute UTC stamp (NOW = 2026-12-23 04:26:40 UTC).
        assert_eq!(fmt_when(Some(NOW - 3 * 86_400), NOW), "2026-12-20 04:26");
        // A future stamp is treated as just-now (never a negative age).
        assert_eq!(fmt_when(Some(NOW + 100), NOW), "just now");
    }

    #[test]
    fn feed_title_and_status_line() {
        assert_eq!(feed_title("Nyaa", "https://x/rss"), "Nyaa");
        assert_eq!(feed_title("  ", "https://x/rss"), "https://x/rss");
        let st = RssStatus { feeds: 2, enabled: 1, items: 7, last_check: Some(NOW - 60) };
        assert_eq!(status_line(&st, NOW), "2 feed(s) · 7 item(s) · last check 1 min ago");
        let none = RssStatus { feeds: 0, enabled: 0, items: 0, last_check: None };
        assert_eq!(status_line(&none, NOW), "0 feed(s) · 0 item(s) · last check never");
    }

    #[test]
    fn poll_summary_and_add_lines_are_honest() {
        let s = PollSummary {
            feeds: 2,
            new_items: 3,
            duplicates: 5,
            matched: 1,
            skipped: 0,
            errors: vec![],
        };
        assert_eq!(poll_summary_line(&s), "2 feed(s) polled · 3 new · 5 dup · 1 matched · 0 skipped");
        let e = PollSummary { errors: vec!["https://x: HTTP 500".into()], ..Default::default() };
        assert!(poll_summary_line(&e).contains("1 error(s): https://x: HTTP 500"));

        assert_eq!(
            add_result_line(1, None),
            "Subscribed — 1 entry seen (baseline; new items will be flagged)."
        );
        assert!(add_result_line(7, None).contains("7 entries seen"));
        assert_eq!(add_result_line(0, Some("HTTP 404")), "Added, but first fetch failed: HTTP 404");
    }

    #[test]
    fn matched_count_and_submittable() {
        assert_eq!(matched_count(&[item("matched"), item("seen"), item("matched")]), 2);
        assert!(is_submittable("https://nyaa.si/?page=rss"));
        assert!(!is_submittable("nyaa.si/rss"));
        assert!(!is_submittable("   "));
        // Torrent links get an honest "no client wired" note.
        let mut t = item("torrent");
        t.link = Some("magnet:?xt=urn:btih:aa".into());
        assert!(item_action_note(&t).contains("no torrent client"));
        let mut none = item("skipped");
        none.link = None;
        assert!(item_action_note(&none).contains("no link"));
    }
}
