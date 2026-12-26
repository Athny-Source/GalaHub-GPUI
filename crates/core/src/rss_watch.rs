//! `rss_watch.rs` — RSS "watchlist" feed watcher (GPUI port).
//!
//! Ported from the Tauri app's `rss_watch.rs` (`E:/MediaHub/src-tauri/src
//! rss_watch.rs`). The user subscribes to RSS/Atom feeds (Nyaa show feeds,
//! podcast/YouTube feeds, …); each enabled feed is fetched, its
//! `<item>`/`<entry>` entries are parsed, de-duplicated by GUID (falling back
//! to link, then title), and each genuinely new entry is recorded with an
//! honest outcome.
//!
//! ## What changed on the GPUI/Linux port
//!
//! The Tauri build auto-dispatched new entries to a BitTorrent engine
//! (`torrent::torrent_add`) or the yt-dlp queue (`downloads::start_download`).
//! **Neither is wired from core here** — the torrent engine does not exist on
//! this branch and core cannot drive the app's download service. So this module
//! never claims to have queued anything. Instead it:
//!
//!   * records each new entry honestly (`baseline` / `matched` / `torrent` /
//!     `seen` / `skipped`), and
//!   * **matches** an entry's title against the user's watched/tracked release
//!     titles (`releases_watchlist`, the Calendar heart/track list) using the
//!     [`crate::release_watch`] canonical-title matcher, flagging it `matched`
//!     so the UI can surface it and offer a play/open action through the
//!     existing shell paths.
//!
//! ## HONESTY CONTRACT (kept from the reference)
//!
//! * The FIRST successful poll of a feed records its existing entries as
//!   `baseline` and treats NONE as new — subscribing to a Nyaa feed must not
//!   hoard its entire back-catalogue. Only entries that appear on a LATER poll
//!   are new. Every outcome plus a human detail string is persisted and shown.
//! * A feed that cannot be fetched is stored with its real error; the UI shows
//!   a "not connected" state rather than pretending it works. Nothing is
//!   fabricated: an entry with no downloadable link is recorded `skipped`.
//!
//! ## Persistence
//!
//! The same `rss_feeds` / `rss_items` tables the reference used (so a shared
//! `hub.db` stays compatible), created migration-safely. **All mutations go
//! through the [`crate::writes`] gate + backup path** — with the gate closed
//! nothing is opened or written. Reads never create tables (a hub.db without
//! them reports an honest empty list).

use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::release_watch::{self, nepu_title_match, HeartedTitle};
use crate::writes::{self, WriteError, WriteGate};

/// How often the reference background poller re-checks every enabled feed.
pub const POLL_INTERVAL_SECS: u64 = 20 * 60;
/// Per-feed HTTP timeout.
pub const FETCH_TIMEOUT_SECS: u64 = 30;
/// A browser-ish UA gets served real RSS by most trackers.
pub const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                      (KHTML, like Gecko) Chrome/124.0 Safari/537.36 GalaHub/0.1";

/// Public trackers attached to a magnet synthesized from a bare info-hash
/// (reference heuristic; DHT alone finds no peers reliably here).
pub const MAGNET_TRACKERS: [&str; 4] = [
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.tracker.cl:1337/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://exodus.desync.com:6969/announce",
];

/// Default page of items a listing returns.
pub const DEFAULT_ITEM_LIMIT: i64 = 300;
/// Hard clamp for [`list_items`].
pub const MAX_ITEM_LIMIT: i64 = 5000;

/// Reference `rss_feeds` schema (`E:/MediaHub/src-tauri/src/rss_watch.rs`).
pub const FEEDS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS rss_feeds (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    url           TEXT NOT NULL UNIQUE,
    name          TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1,
    auto_download INTEGER NOT NULL DEFAULT 1,
    last_check    INTEGER,
    last_error    TEXT,
    added_at      INTEGER NOT NULL,
    baseline_done INTEGER NOT NULL DEFAULT 0
)";

/// Reference `rss_items` schema.
pub const ITEMS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS rss_items (
    guid          TEXT PRIMARY KEY,
    feed_id       INTEGER NOT NULL,
    title         TEXT NOT NULL,
    link          TEXT,
    magnet        TEXT,
    pub_date      TEXT,
    seen_at       INTEGER NOT NULL,
    action        TEXT NOT NULL,
    action_detail TEXT
);
CREATE INDEX IF NOT EXISTS rss_items_feed ON rss_items(feed_id)";

// ---------------------------------------------------------------------------
// Wire types (reference shapes)
// ---------------------------------------------------------------------------

/// One subscribed feed (reference `RssFeed`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RssFeed {
    pub id: i64,
    pub url: String,
    pub name: String,
    pub enabled: bool,
    pub auto_download: bool,
    pub last_check: Option<i64>,
    pub last_error: Option<String>,
    pub item_count: i64,
    pub added_at: i64,
}

/// One recorded entry (reference `RssItem`). `action` is one of
/// `baseline | matched | torrent | seen | skipped`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RssItem {
    pub guid: String,
    pub feed_id: i64,
    pub title: String,
    pub link: Option<String>,
    pub magnet: Option<String>,
    pub pub_date: Option<String>,
    pub seen_at: i64,
    pub action: String,
    pub action_detail: Option<String>,
}

impl RssItem {
    /// A genuinely matched watchlist entry (action `matched`).
    pub fn is_matched(&self) -> bool {
        self.action == "matched"
    }
}

/// Feed/item counts (reference `RssStatus`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RssStatus {
    pub feeds: usize,
    pub enabled: usize,
    pub items: usize,
    pub last_check: Option<i64>,
}

#[cfg(test)]
impl RssStatus {
    fn empty() -> Self {
        RssStatus { feeds: 0, enabled: 0, items: 0, last_check: None }
    }
}

/// Aggregate result of a poll (reference `PollSummary`, adapted: `matched`
/// replaces the Tauri build's `downloads_started` / `torrents_added`, which no
/// longer apply because core queues nothing).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PollSummary {
    pub feeds: usize,
    pub new_items: usize,
    pub duplicates: usize,
    pub matched: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// The whole read model a page needs in one round-trip.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RssSnapshot {
    pub feeds: Vec<RssFeed>,
    pub items: Vec<RssItem>,
    pub status: RssStatus,
}

// ---------------------------------------------------------------------------
// DB open / schema
// ---------------------------------------------------------------------------

/// Open hub.db read-only (a missing file is an honest error — the app creates
/// hub.db at startup; core never fabricates an empty file).
fn open_read(db: &Path) -> Result<Connection, String> {
    if !db.is_file() {
        return Err(format!("hub.db not found at {}", db.display()));
    }
    Connection::open(db).map_err(|e| format!("open {}: {e}", db.display()))
}

/// Create the `rss_feeds` / `rss_items` tables and apply the reference
/// `baseline_done` migration (add the column, backfill feeds that already have
/// items). Idempotent.
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(&format!("{FEEDS_SCHEMA};\n{ITEMS_SCHEMA};"))
        .map_err(|e| format!("init rss schema: {e}"))?;
    // Migration for DBs created before the baseline flag existed.
    let _ = conn.execute_batch(
        "ALTER TABLE rss_feeds ADD COLUMN baseline_done INTEGER NOT NULL DEFAULT 0",
    );
    conn.execute(
        "UPDATE rss_feeds SET baseline_done = 1
         WHERE baseline_done = 0 AND EXISTS (SELECT 1 FROM rss_items i WHERE i.feed_id = rss_feeds.id)",
        [],
    )
    .map_err(|e| format!("baseline backfill: {e}"))?;
    Ok(())
}

fn is_no_such_table(e: &rusqlite::Error) -> bool {
    e.to_string().contains("no such table")
}

// ---------------------------------------------------------------------------
// RSS / Atom parsing (dependency-free, namespace-tolerant) — ported verbatim
// ---------------------------------------------------------------------------

/// One parsed feed entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedEntry {
    pub title: String,
    pub link: Option<String>,
    pub guid: String,
    pub pub_date: Option<String>,
    pub info_hash: Option<String>,
}

fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let mut matched = false;
        for (ent, rep) in [
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&#39;", "'"),
            ("&apos;", "'"),
            ("&#34;", "\""),
            ("&nbsp;", " "),
        ] {
            if tail.starts_with(ent) {
                out.push_str(rep);
                rest = &tail[ent.len()..];
                matched = true;
                break;
            }
        }
        if !matched {
            // numeric entity &#NN; / &#xHH;
            if tail.len() > 3 && tail.as_bytes()[1] == b'#' {
                if let Some(semi) = tail.find(';') {
                    let num = &tail[2..semi];
                    let code = if let Some(hex) =
                        num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    };
                    if let Some(c) = code.and_then(char::from_u32) {
                        out.push(c);
                        rest = &tail[semi + 1..];
                        continue;
                    }
                }
            }
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Strip surrounding whitespace + a single CDATA wrapper and unescape entities.
fn clean_text(raw: &str) -> String {
    let mut t = raw.trim();
    if let Some(inner) = t.strip_prefix("<![CDATA[").and_then(|s| s.strip_suffix("]]>")) {
        t = inner.trim();
    }
    let collapsed: String = t
        .chars()
        .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
        .collect();
    html_unescape(collapsed.trim())
}

/// Find `<...localname ...>TEXT</...localname>` (namespace prefix tolerated,
/// case-insensitive) and return the cleaned inner text.
fn extract_text(block: &str, local: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let needle = local.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find('<') {
        let lt = from + p;
        let ns = lt + 1;
        if bytes.get(ns) == Some(&b'/') {
            from = lt + 1;
            continue;
        }
        let mut ne = ns;
        while ne < bytes.len() {
            let c = bytes[ne];
            if c == b'>' || c == b'/' || c.is_ascii_whitespace() {
                break;
            }
            ne += 1;
        }
        let name = &lower[ns..ne];
        let lname = name.rsplit(':').next().unwrap_or(name);
        if lname == needle {
            if let Some(gt_rel) = lower[ne..].find('>') {
                let content_start = ne + gt_rel + 1;
                let close_full = format!("</{name}>");
                let close_local = format!("</{lname}>");
                let rest_lower = &lower[content_start..];
                let cpos = rest_lower
                    .find(&close_full)
                    .or_else(|| rest_lower.find(&close_local));
                if let Some(cp) = cpos {
                    let raw = &block[content_start..content_start + cp];
                    return Some(clean_text(raw));
                }
            }
        }
        from = lt + 1;
    }
    None
}

/// Extract an attribute value from a tag: `<tag attr="value" …>`.
fn extract_attr(block: &str, tag_local: &str, attr: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let tneedle = format!("<{}", tag_local.to_ascii_lowercase());
    let mut from = 0usize;
    while let Some(p) = lower[from..].find(&tneedle) {
        let lt = from + p;
        let after = lt + tneedle.len();
        let b = lower.as_bytes().get(after).copied().unwrap_or(b'>');
        if !(b == b'>' || b == b'/' || b.is_ascii_whitespace()) {
            from = after;
            continue;
        }
        if let Some(gt) = lower[after..].find('>') {
            let tag = &block[lt..after + gt];
            if let Some(v) = attr_of(tag, attr) {
                return Some(v);
            }
        }
        from = after;
    }
    None
}

fn attr_of(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let an = attr.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find(&an) {
        let pos = from + p;
        let prev_ok = pos == 0 || lower.as_bytes()[pos - 1].is_ascii_whitespace();
        let after = pos + an.len();
        let mut q = after;
        while q < lower.len() && lower.as_bytes()[q].is_ascii_whitespace() {
            q += 1;
        }
        if prev_ok && lower.as_bytes().get(q) == Some(&b'=') {
            let mut v = q + 1;
            while v < lower.len() && lower.as_bytes()[v].is_ascii_whitespace() {
                v += 1;
            }
            if let Some(qc) = lower.as_bytes().get(v).copied() {
                if qc == b'"' || qc == b'\'' {
                    let val_start = v + 1;
                    if let Some(end_rel) = tag[val_start..].find(qc as char) {
                        return Some(
                            html_unescape(&tag[val_start..val_start + end_rel]).trim().to_string(),
                        );
                    }
                }
            }
        }
        from = after;
    }
    None
}

/// Split the document into `<item>…</item>` blocks (or `<entry>` for Atom).
fn extract_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{}", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(p) = lower[from..].find(&open) {
        let s = from + p;
        let after = s + open.len();
        let b = lower.as_bytes().get(after).copied().unwrap_or(b'>');
        if !(b == b'>' || b.is_ascii_whitespace()) {
            from = after;
            continue;
        }
        if let Some(ep) = lower[after..].find(&close) {
            let e = after + ep;
            out.push(&xml[s..e + close.len()]);
            from = e + close.len();
        } else {
            break;
        }
    }
    out
}

/// Parse an RSS 2.0 or Atom document into entries. Returns an empty vec for a
/// valid-but-empty feed; callers decide how to report that honestly.
pub fn parse_feed(xml: &str) -> Vec<ParsedEntry> {
    let mut blocks = extract_blocks(xml, "item");
    if blocks.is_empty() {
        blocks = extract_blocks(xml, "entry");
    }
    let mut out = Vec::new();
    for b in blocks {
        let title = extract_text(b, "title").unwrap_or_default();
        let pub_date = extract_text(b, "pubDate")
            .or_else(|| extract_text(b, "published"))
            .or_else(|| extract_text(b, "updated"));
        let guid_raw = extract_text(b, "guid").or_else(|| extract_text(b, "id"));
        let info_hash = extract_text(b, "infoHash")
            .or_else(|| extract_text(b, "infohash"))
            .or_else(|| extract_text(b, "btih"))
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| {
                (h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit()))
                    || (h.len() == 32 && h.chars().all(|c| c.is_ascii_hexdigit()))
            });
        let link = extract_text(b, "link")
            .or_else(|| extract_attr(b, "link", "href"))
            .or_else(|| extract_attr(b, "enclosure", "url"));
        let guid = guid_raw
            .filter(|g| !g.trim().is_empty())
            .or_else(|| link.clone())
            .unwrap_or_else(|| title.clone());
        if title.is_empty() && guid.is_empty() {
            continue;
        }
        out.push(ParsedEntry { title, link, guid, pub_date, info_hash });
    }
    out
}

// ---------------------------------------------------------------------------
// Magnets
// ---------------------------------------------------------------------------

/// Percent-encode a string for use inside a magnet URI (`unreserved` kept).
pub fn percent_encode(s: &str) -> String {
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

/// Build a magnet from a bare info-hash, attaching public trackers.
pub fn magnet_from_hash(hash: &str, name: &str) -> String {
    let mut m = format!(
        "magnet:?xt=urn:btih:{}&dn={}",
        hash.trim().to_ascii_lowercase(),
        percent_encode(name)
    );
    for tr in MAGNET_TRACKERS {
        m.push_str("&tr=");
        m.push_str(&percent_encode(tr));
    }
    m
}

/// Classify a link: true when it is something a torrent client would take (a
/// magnet, or a `.torrent` URL), as opposed to a yt-dlp media/page URL.
pub fn looks_torrent(link: &str) -> bool {
    let l = link.trim().to_ascii_lowercase();
    l.starts_with("magnet:") || l.ends_with(".torrent") || l.contains(".torrent?")
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

const FEED_SELECT: &str = "SELECT f.id, f.url, f.name, f.enabled, f.auto_download, \
     f.last_check, f.last_error, f.added_at, \
     (SELECT COUNT(*) FROM rss_items i WHERE i.feed_id = f.id) \
     FROM rss_feeds f ORDER BY f.added_at DESC, f.id DESC";

fn row_to_feed(r: &rusqlite::Row) -> rusqlite::Result<RssFeed> {
    Ok(RssFeed {
        id: r.get(0)?,
        url: r.get(1)?,
        name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        enabled: r.get::<_, i64>(3)? != 0,
        auto_download: r.get::<_, i64>(4)? != 0,
        last_check: r.get(5)?,
        last_error: r.get(6)?,
        added_at: r.get(7)?,
        item_count: r.get(8)?,
    })
}

/// All feeds, newest first. A hub.db without the `rss_feeds` table yields an
/// honest empty list (never an invented row).
pub fn list_feeds(conn: &Connection) -> Result<Vec<RssFeed>, String> {
    let mut stmt = match conn.prepare(FEED_SELECT) {
        Ok(s) => s,
        Err(e) if is_no_such_table(&e) => return Ok(Vec::new()),
        Err(e) => return Err(format!("prepare feeds: {e}")),
    };
    let rows = stmt
        .query_map([], row_to_feed)
        .map_err(|e| format!("query feeds: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect feeds: {e}"))?;
    Ok(rows)
}

fn row_to_item(r: &rusqlite::Row) -> rusqlite::Result<RssItem> {
    Ok(RssItem {
        guid: r.get(0)?,
        feed_id: r.get(1)?,
        title: r.get(2)?,
        link: r.get(3)?,
        magnet: r.get(4)?,
        pub_date: r.get(5)?,
        seen_at: r.get(6)?,
        action: r.get(7)?,
        action_detail: r.get(8)?,
    })
}

/// Recorded items, newest first, optionally scoped to one feed. A missing table
/// yields an honest empty list.
pub fn list_items(conn: &Connection, feed_id: Option<i64>, limit: i64) -> Result<Vec<RssItem>, String> {
    let limit = limit.clamp(1, MAX_ITEM_LIMIT);
    let cols = "SELECT guid, feed_id, title, link, magnet, pub_date, seen_at, action, action_detail FROM rss_items";
    let mut out: Vec<RssItem> = match feed_id {
        Some(fid) => {
            let mut stmt = match conn.prepare(&format!("{cols} WHERE feed_id = ?1 ORDER BY seen_at DESC, rowid DESC LIMIT ?2")) {
                Ok(s) => s,
                Err(e) if is_no_such_table(&e) => return Ok(Vec::new()),
                Err(e) => return Err(format!("prepare items: {e}")),
            };
            stmt.query_map(params![fid, limit], row_to_item)
                .map_err(|e| format!("query items: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect items: {e}"))?
        }
        None => {
            let mut stmt = match conn.prepare(&format!("{cols} ORDER BY seen_at DESC, rowid DESC LIMIT ?1")) {
                Ok(s) => s,
                Err(e) if is_no_such_table(&e) => return Ok(Vec::new()),
                Err(e) => return Err(format!("prepare items: {e}")),
            };
            stmt.query_map(params![limit], row_to_item)
                .map_err(|e| format!("query items: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("collect items: {e}"))?
        }
    };
    out.shrink_to_fit();
    Ok(out)
}

/// Feed/item counts.
pub fn status(conn: &Connection) -> Result<RssStatus, String> {
    let count = |sql: &str| -> Result<i64, String> {
        match conn.query_row(sql, [], |r| r.get::<_, i64>(0)) {
            Ok(n) => Ok(n),
            Err(e) if is_no_such_table(&e) => Ok(0),
            Err(e) => Err(format!("count {sql}: {e}")),
        }
    };
    let feeds = count("SELECT COUNT(*) FROM rss_feeds")?;
    let enabled = count("SELECT COUNT(*) FROM rss_feeds WHERE enabled = 1")?;
    let items = count("SELECT COUNT(*) FROM rss_items")?;
    let last_check: Option<i64> = match conn.query_row("SELECT MAX(last_check) FROM rss_feeds", [], |r| r.get(0)) {
        Ok(v) => v,
        Err(e) if is_no_such_table(&e) => None,
        Err(e) => return Err(format!("last_check: {e}")),
    };
    Ok(RssStatus {
        feeds: feeds as usize,
        enabled: enabled as usize,
        items: items as usize,
        last_check,
    })
}

/// The whole read model in one round-trip: feeds + the (optionally scoped)
/// item page + counts. Missing tables yield honest empties.
pub fn load(db: &Path, feed_id: Option<i64>, limit: i64) -> Result<RssSnapshot, String> {
    let conn = open_read(db)?;
    Ok(RssSnapshot {
        feeds: list_feeds(&conn)?,
        items: list_items(&conn, feed_id, limit)?,
        status: status(&conn)?,
    })
}

/// The matched (`action = 'matched'`) items, newest first — the "matched
/// releases" list the UI surfaces.
pub fn matched_items(conn: &Connection, limit: i64) -> Result<Vec<RssItem>, String> {
    let limit = limit.clamp(1, MAX_ITEM_LIMIT);
    let mut stmt = match conn.prepare(
        "SELECT guid, feed_id, title, link, magnet, pub_date, seen_at, action, action_detail
           FROM rss_items WHERE action = 'matched' ORDER BY seen_at DESC, rowid DESC LIMIT ?1",
    ) {
        Ok(s) => s,
        Err(e) if is_no_such_table(&e) => return Ok(Vec::new()),
        Err(e) => return Err(format!("prepare matched: {e}")),
    };
    stmt.query_map(params![limit], row_to_item)
        .map_err(|e| format!("query matched: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect matched: {e}"))
}

// ---------------------------------------------------------------------------
// Fetching
// ---------------------------------------------------------------------------

/// A feed transport seam so the poller is unit-testable offline.
pub trait FeedFetcher {
    /// Fetch one feed URL's body or an honest error string.
    fn fetch(&self, url: &str) -> Result<String, String>;
}

/// The real blocking HTTP fetcher (browser UA, [`FETCH_TIMEOUT_SECS`] timeout).
pub struct HttpFetcher;

impl FeedFetcher for HttpFetcher {
    fn fetch(&self, url: &str) -> Result<String, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
            .user_agent(UA)
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        let resp = client.get(url).send().map_err(|e| format!("request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        resp.text().map_err(|e| format!("read body: {e}"))
    }
}

// ---------------------------------------------------------------------------
// Entry classification (pure)
// ---------------------------------------------------------------------------

/// The honest action + detail recorded for one new entry, given the user's
/// watched/tracked titles. Pure so it is unit-tested directly.
///
/// * a title matching a watched release -> `matched`;
/// * an entry carrying an info-hash or a torrent link -> `torrent` (honest:
///   no torrent engine on this branch);
/// * any other http(s) link -> `seen`;
/// * nothing usable -> `skipped`.
pub fn classify_entry(entry: &ParsedEntry, watched: &[HeartedTitle]) -> (String, String) {
    if let Some(w) = watched.iter().find(|w| nepu_title_match(&w.title, &entry.title)) {
        return (
            "matched".to_string(),
            format!("matches watched release: {}", w.title),
        );
    }
    if let Some(h) = entry.info_hash.as_ref() {
        return (
            "torrent".to_string(),
            format!("info-hash {h} — torrent engine not ported on Linux; use the link"),
        );
    }
    let link = entry.link.clone().unwrap_or_default();
    if link.is_empty() {
        return ("skipped".to_string(), "no link or info-hash in feed entry".to_string());
    }
    if looks_torrent(&link) {
        return ("torrent".to_string(), "torrent link — no torrent client wired on Linux".to_string());
    }
    if link.starts_with("http://") || link.starts_with("https://") {
        return ("seen".to_string(), "new — ready to play / download".to_string());
    }
    ("skipped".to_string(), format!("unsupported link scheme: {link}"))
}

// ---------------------------------------------------------------------------
// Writes (gated)
// ---------------------------------------------------------------------------

fn validate_feed_url(url: &str) -> Result<String, WriteError> {
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err(WriteError::BadValue("empty feed URL".into()));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(WriteError::BadValue("feed URL must be http(s)".into()));
    }
    Ok(url)
}

/// Subscribe to a feed (or update an existing row's `auto_download`, reference
/// upsert). Returns the stored feed id. Gate closed -> [`WriteError::Disabled`]
/// and nothing is opened.
pub fn add_feed(
    db: &Path,
    gate: WriteGate,
    url: &str,
    name: Option<&str>,
    auto_download: bool,
    now_unix: i64,
) -> Result<i64, WriteError> {
    let url = validate_feed_url(url)?;
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let (conn, _backup) = writes::open_write_session(db, gate, now_unix)?;
    ensure_schema(&conn).map_err(WriteError::Db)?;
    conn.execute(
        "INSERT INTO rss_feeds (url, name, enabled, auto_download, added_at)
         VALUES (?1, ?2, 1, ?3, ?4)
         ON CONFLICT(url) DO UPDATE SET auto_download = excluded.auto_download",
        params![url, name.unwrap_or(""), auto_download as i64, now_unix],
    )
    .map_err(|e| WriteError::Db(format!("add feed: {e}")))?;
    conn.query_row("SELECT id FROM rss_feeds WHERE url = ?1", params![url], |r| r.get(0))
        .map_err(|e| WriteError::Db(format!("feed id: {e}")))
}

/// Set a feed's enabled flag. Returns whether a row changed.
pub fn set_enabled(db: &Path, gate: WriteGate, id: i64, enabled: bool, now_unix: i64) -> Result<bool, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let (conn, _b) = writes::open_write_session(db, gate, now_unix)?;
    ensure_schema(&conn).map_err(WriteError::Db)?;
    let n = conn
        .execute("UPDATE rss_feeds SET enabled = ?1 WHERE id = ?2", params![enabled as i64, id])
        .map_err(|e| WriteError::Db(format!("set enabled: {e}")))?;
    Ok(n > 0)
}

/// Set a feed's auto-download flag.
pub fn set_auto_download(db: &Path, gate: WriteGate, id: i64, auto: bool, now_unix: i64) -> Result<bool, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let (conn, _b) = writes::open_write_session(db, gate, now_unix)?;
    ensure_schema(&conn).map_err(WriteError::Db)?;
    let n = conn
        .execute("UPDATE rss_feeds SET auto_download = ?1 WHERE id = ?2", params![auto as i64, id])
        .map_err(|e| WriteError::Db(format!("set auto: {e}")))?;
    Ok(n > 0)
}

/// Remove a feed and its recorded items (reference deletes items first).
pub fn remove_feed(db: &Path, gate: WriteGate, id: i64, now_unix: i64) -> Result<bool, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let (conn, _b) = writes::open_write_session(db, gate, now_unix)?;
    ensure_schema(&conn).map_err(WriteError::Db)?;
    conn.execute("DELETE FROM rss_items WHERE feed_id = ?1", params![id])
        .map_err(|e| WriteError::Db(format!("remove items: {e}")))?;
    let n = conn
        .execute("DELETE FROM rss_feeds WHERE id = ?1", params![id])
        .map_err(|e| WriteError::Db(format!("remove feed: {e}")))?;
    Ok(n > 0)
}

/// Fetch and process every enabled feed through `fetcher`, then persist honest
/// outcomes. Gate closed -> [`WriteError::Disabled`], nothing opened.
///
/// Gated + backed up once for the whole run. A per-feed fetch failure is stored
/// as that feed's `last_error` and reported in `errors` — never swallowed.
pub fn check_now_with(
    db: &Path,
    gate: WriteGate,
    fetcher: &dyn FeedFetcher,
    now_unix: i64,
) -> Result<PollSummary, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let (conn, _b) = writes::open_write_session(db, gate, now_unix)?;
    ensure_schema(&conn).map_err(WriteError::Db)?;

    let feeds: Vec<(i64, String, bool)> = {
        let mut stmt = conn
            .prepare("SELECT id, url, auto_download FROM rss_feeds WHERE enabled = 1 ORDER BY id")
            .map_err(|e| WriteError::Db(format!("prepare feeds: {e}")))?;
        stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0)))
            .map_err(|e| WriteError::Db(format!("query feeds: {e}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| WriteError::Db(format!("collect feeds: {e}")))?
    };

    let watched = release_watch::hearted_titles(&conn).unwrap_or_default();
    let mut total = PollSummary::default();
    for (id, url, auto) in feeds {
        let s = poll_feed_conn(&conn, &id, &url, auto, fetcher, &watched, now_unix)?;
        total.feeds += s.feeds;
        total.new_items += s.new_items;
        total.duplicates += s.duplicates;
        total.matched += s.matched;
        total.skipped += s.skipped;
        total.errors.extend(s.errors);
    }
    Ok(total)
}

/// The real network poll of every enabled feed.
pub fn check_now(db: &Path, gate: WriteGate, now_unix: i64) -> Result<PollSummary, WriteError> {
    check_now_with(db, gate, &HttpFetcher, now_unix)
}

/// Process one feed on an already-open write connection: baseline on first
/// successful poll, de-dupe by `feed_id:guid`, classify new entries, persist.
fn poll_feed_conn(
    conn: &Connection,
    feed_id: &i64,
    url: &str,
    auto_download: bool,
    fetcher: &dyn FeedFetcher,
    watched: &[HeartedTitle],
    now_unix: i64,
) -> Result<PollSummary, WriteError> {
    let mut sum = PollSummary { feeds: 1, ..Default::default() };

    let body = match fetcher.fetch(url) {
        Ok(b) => b,
        Err(e) => {
            conn.execute(
                "UPDATE rss_feeds SET last_check = ?1, last_error = ?2 WHERE id = ?3",
                params![now_unix, e, feed_id],
            )
            .map_err(|e| WriteError::Db(format!("store feed error: {e}")))?;
            sum.errors.push(format!("{url}: {e}"));
            return Ok(sum);
        }
    };
    let entries = parse_feed(&body);

    let baseline_done: i64 = conn
        .query_row("SELECT baseline_done FROM rss_feeds WHERE id = ?1", [feed_id], |r| r.get(0))
        .unwrap_or(0);
    let baseline = baseline_done == 0;

    for entry in &entries {
        let key = format!("{feed_id}:{}", entry.guid);
        let already: bool = conn
            .query_row("SELECT 1 FROM rss_items WHERE guid = ?1", [&key], |_| Ok(true))
            .optional()
            .map_err(|e| WriteError::Db(format!("dedupe lookup: {e}")))?
            .unwrap_or(false);
        if already {
            sum.duplicates += 1;
            continue;
        }
        sum.new_items += 1;

        let (action, detail) = if baseline {
            ("baseline".to_string(), "seen on subscribe (not downloaded)".to_string())
        } else if auto_download {
            classify_entry(entry, watched)
        } else {
            ("seen".to_string(), "new — auto-download off for this feed".to_string())
        };
        if action == "matched" {
            sum.matched += 1;
        } else if action == "skipped" {
            sum.skipped += 1;
        }

        let magnet = entry.info_hash.as_ref().map(|h| magnet_from_hash(h, &entry.title));
        conn.execute(
            "INSERT OR IGNORE INTO rss_items
                (guid, feed_id, title, link, magnet, pub_date, seen_at, action, action_detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                key,
                feed_id,
                entry.title,
                entry.link,
                magnet,
                entry.pub_date,
                now_unix,
                action,
                detail
            ],
        )
        .map_err(|e| WriteError::Db(format!("insert item: {e}")))?;
    }

    conn.execute(
        "UPDATE rss_feeds SET last_check = ?1, last_error = NULL, baseline_done = 1 WHERE id = ?2",
        params![now_unix, feed_id],
    )
    .map_err(|e| WriteError::Db(format!("update feed: {e}")))?;
    Ok(sum)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const NYAA_SAMPLE: &str = r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0">
      <channel><title>t</title>
        <item>
          <title>[Yameii] ONE PIECE - S23E07 [Dub] [720p] [B0026919]</title>
          <link>https://nyaa.si/download/2192607.torrent</link>
          <guid isPermaLink="true">https://nyaa.si/view/2192607</guid>
          <pubDate>Tue, 01 Dec 2026 22:42:42 -0000</pubDate>
          <nyaa:infoHash>d4c9341eed76dee4edbc9580ebb3cb87d936e79d</nyaa:infoHash>
          <nyaa:size>704.7 MiB</nyaa:size>
        </item>
        <item>
          <title><![CDATA[Sub &amp; Group - Ep 12 &amp; more]]></title>
          <link>https://nyaa.si/download/2192600.torrent</link>
          <guid isPermaLink="false">second-guid</guid>
          <nyaa:infoHash>0123456789abcdef0123456789abcdef01234567</nyaa:infoHash>
        </item>
      </channel></rss>"#;

    /// A fake fetcher: an exact-match URL map, else an honest error.
    struct FakeFetcher(std::collections::HashMap<String, String>);
    impl FeedFetcher for FakeFetcher {
        fn fetch(&self, url: &str) -> Result<String, String> {
            self.0.get(url).cloned().ok_or_else(|| format!("HTTP 404 for {url}"))
        }
    }

    fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("galahub_rss_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.db");
        (dir, db)
    }

    /// A hub.db with the settings + watchlist tables (so RSS + matching work).
    fn seed_base(db: &Path) {
        let c = Connection::open(db).unwrap();
        c.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE releases_watchlist (
                 kind TEXT NOT NULL, id INTEGER NOT NULL, title TEXT NOT NULL,
                 poster_path TEXT, release_date TEXT NOT NULL DEFAULT '',
                 watched INTEGER NOT NULL DEFAULT 1, added_at INTEGER NOT NULL,
                 PRIMARY KEY (kind, id));",
        )
        .unwrap();
    }

    const NOW: i64 = 1_798_000_000;

    // ── parsing (ported from the reference) ─────────────────────────────

    #[test]
    fn parses_nyaa_items() {
        let e = parse_feed(NYAA_SAMPLE);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].guid, "https://nyaa.si/view/2192607");
        assert_eq!(e[0].info_hash.as_deref(), Some("d4c9341eed76dee4edbc9580ebb3cb87d936e79d"));
        assert!(e[0].link.as_deref().unwrap().ends_with(".torrent"));
        assert_eq!(e[0].pub_date.as_deref(), Some("Tue, 01 Dec 2026 22:42:42 -0000"));
        // CDATA + entity handling.
        assert_eq!(e[1].title, "Sub & Group - Ep 12 & more");
        assert_eq!(e[1].guid, "second-guid");
    }

    #[test]
    fn parses_atom_entries() {
        let atom = r#"<feed><entry>
            <title>Hi</title>
            <id>yt:video:abc</id>
            <link rel="alternate" href="https://www.youtube.com/watch?v=abc"/>
            <published>2026-01-01T00:00:00Z</published>
        </entry></feed>"#;
        let e = parse_feed(atom);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].guid, "yt:video:abc");
        assert_eq!(e[0].link.as_deref(), Some("https://www.youtube.com/watch?v=abc"));
        assert_eq!(e[0].pub_date.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn atom_enclosure_and_empty_feed() {
        let enc = r#"<feed><entry><title>Pod</title><id>g1</id>
            <enclosure url="https://cdn.example/ep.mp3" type="audio/mpeg"/></entry></feed>"#;
        let e = parse_feed(enc);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].link.as_deref(), Some("https://cdn.example/ep.mp3"));
        // A valid but empty feed parses to nothing (honest empty).
        assert!(parse_feed("<rss><channel><title>t</title></channel></rss>").is_empty());
        assert!(parse_feed("not xml at all").is_empty());
    }

    #[test]
    fn magnet_builds_with_trackers() {
        let m = magnet_from_hash("d4c9341eed76dee4edbc9580ebb3cb87d936e79d", "Ep 7");
        assert!(m.starts_with("magnet:?xt=urn:btih:d4c9341eed76dee4edbc9580ebb3cb87d936e79d"));
        assert!(m.contains("&dn=Ep%207"));
        assert!(m.contains("&tr=udp%3A%2F%2Ftracker.opentrackr.org"));
        // Percent encoding of the dn matches the reference.
        assert_eq!(percent_encode("a b&c"), "a%20b%26c");
    }

    #[test]
    fn torrent_link_classification() {
        assert!(looks_torrent("magnet:?xt=urn:btih:aa"));
        assert!(looks_torrent("https://nyaa.si/download/1.torrent"));
        assert!(looks_torrent("https://x/y.torrent?foo=1"));
        assert!(!looks_torrent("https://www.youtube.com/watch?v=x"));
        assert!(!looks_torrent("https://example.com/video.mp4"));
    }

    #[test]
    fn html_unescape_handles_named_and_numeric_entities() {
        assert_eq!(html_unescape("A &amp; B &lt;x&gt; &#39;q&#39; &#x2764;"), "A & B <x> 'q' ❤");
        assert_eq!(html_unescape("100% &nope; done"), "100% &nope; done");
        // clean_text collapses whitespace + unwraps CDATA.
        assert_eq!(clean_text("<![CDATA[a\nb]]>"), "a b");
    }

    // ── classification (pure, new on this branch) ───────────────────────

    fn entry(title: &str, link: Option<&str>, hash: Option<&str>) -> ParsedEntry {
        ParsedEntry {
            title: title.into(),
            link: link.map(str::to_string),
            guid: title.into(),
            pub_date: None,
            info_hash: hash.map(str::to_string),
        }
    }

    #[test]
    fn classify_matches_watched_then_falls_through_honestly() {
        let watched = vec![
            HeartedTitle { title: "Violent Night 2".into(), poster_path: None },
            HeartedTitle { title: "Dune: Part Two".into(), poster_path: None },
        ];
        // [4K] tag + year are canonicalized away; match wins over link type.
        let (a, d) = classify_entry(&entry("[DUB] Violent Night 2 (2025)", Some("https://nyaa.si/download/9.torrent"), None), &watched);
        assert_eq!(a, "matched");
        assert!(d.contains("Violent Night 2"));
        // A sequel is NOT the predecessor.
        let (a, _) = classify_entry(&entry("Violent Night", Some("https://x/a.mkv"), None), &watched);
        assert_eq!(a, "seen");
        // info-hash -> torrent (honest, engine not ported).
        let (a, d) = classify_entry(&entry("Some Ep", None, Some("0123456789abcdef0123456789abcdef01234567")), &[]);
        assert_eq!(a, "torrent");
        assert!(d.contains("not ported"));
        // .torrent URL -> torrent.
        assert_eq!(classify_entry(&entry("X", Some("https://nyaa.si/download/1.torrent"), None), &[]).0, "torrent");
        // plain http -> seen.
        assert_eq!(classify_entry(&entry("X", Some("https://youtu.be/abc"), None), &[]).0, "seen");
        // no link, no hash -> skipped.
        assert_eq!(classify_entry(&entry("X", None, None), &[]).0, "skipped");
        // unsupported scheme -> skipped.
        assert_eq!(classify_entry(&entry("X", Some("ftp://host/a"), None), &[]).0, "skipped");
    }

    // ── gated writes + polling ──────────────────────────────────────────

    #[test]
    fn add_feed_validates_and_upserts_through_the_gate() {
        let (dir, db) = temp_db("add");
        seed_base(&db);

        // Gate closed: nothing written, nothing created.
        assert!(matches!(
            add_feed(&db, WriteGate::Disabled, "https://nyaa.si/?page=rss", Some("Nyaa"), true, NOW),
            Err(WriteError::Disabled)
        ));
        // Bad URLs are rejected before the gate matters.
        for bad in ["", "   ", "ftp://x", "nyaa.si/rss"] {
            assert!(matches!(
                add_feed(&db, WriteGate::Allowed, bad, None, true, NOW),
                Err(WriteError::BadValue(_))
            ), "{bad:?}");
        }
        let id = add_feed(&db, WriteGate::Allowed, "https://nyaa.si/?page=rss", Some("Nyaa"), true, NOW).unwrap();
        assert!(id > 0);
        // Upsert on the same URL flips auto_download but keeps one row.
        let id2 = add_feed(&db, WriteGate::Allowed, "https://nyaa.si/?page=rss", Some("ignored"), false, NOW + 400).unwrap();
        assert_eq!(id2, id);
        let c = Connection::open(&db).unwrap();
        let feeds = list_feeds(&c).unwrap();
        assert_eq!(feeds.len(), 1);
        assert!(!feeds[0].auto_download);
        assert_eq!(feeds[0].name, "Nyaa");
        assert!(dir.exists());
    }

    #[test]
    fn first_poll_records_baseline_and_second_poll_is_honest() {
        let (dir, db) = temp_db("poll");
        seed_base(&db);
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch("INSERT INTO releases_watchlist (kind,id,title,release_date,watched,added_at) VALUES ('anime',1,'Sub & Group - Ep 12 & more','',1,10);").unwrap();
        }
        let url = "https://feed.test/rss";
        add_feed(&db, WriteGate::Allowed, url, Some("F"), true, NOW).unwrap();

        let mut map = std::collections::HashMap::new();
        map.insert(url.to_string(), NYAA_SAMPLE.to_string());
        let fetcher = FakeFetcher(map);

        // First poll: baseline — every existing entry recorded, none "new" beyond count.
        let s1 = check_now_with(&db, WriteGate::Allowed, &fetcher, NOW).unwrap();
        assert_eq!(s1.feeds, 1);
        assert_eq!(s1.new_items, 2);
        assert_eq!(s1.matched, 0);
        assert!(s1.errors.is_empty());
        {
            let c = Connection::open(&db).unwrap();
            let items = list_items(&c, None, 50).unwrap();
            assert_eq!(items.len(), 2);
            assert!(items.iter().all(|i| i.action == "baseline"));
        }

        // Second poll of the SAME feed: both entries are now duplicates.
        let s2 = check_now_with(&db, WriteGate::Allowed, &fetcher, NOW + 400).unwrap();
        assert_eq!(s2.new_items, 0);
        assert_eq!(s2.duplicates, 2);
        assert_eq!(list_items(&Connection::open(&db).unwrap(), None, 50).unwrap().len(), 2);

        // A feed with a matching NEW entry (post-baseline) is classified matched.
        let body2 = NYAA_SAMPLE.replace("second-guid", "third-guid");
        let mut map2 = std::collections::HashMap::new();
        // Make entry 2 (which matches the watched title) genuinely new by changing its guid.
        map2.insert(url.to_string(), body2);
        let f2 = FakeFetcher(map2);
        let s3 = check_now_with(&db, WriteGate::Allowed, &f2, NOW + 900).unwrap();
        assert_eq!(s3.duplicates, 1);
        assert_eq!(s3.new_items, 1);
        assert_eq!(s3.matched, 1);
        let matched = matched_items(&Connection::open(&db).unwrap(), 50).unwrap();
        assert_eq!(matched.len(), 1);
        assert!(matched[0].is_matched());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_stores_fetch_errors_and_status_counts() {
        let (dir, db) = temp_db("err");
        seed_base(&db);
        let url = "https://dead.test/rss";
        add_feed(&db, WriteGate::Allowed, url, None, true, NOW).unwrap();
        let empty = FakeFetcher(std::collections::HashMap::new());
        let s = check_now_with(&db, WriteGate::Allowed, &empty, NOW).unwrap();
        assert_eq!(s.errors.len(), 1);
        assert!(s.errors[0].contains("404"));
        let c = Connection::open(&db).unwrap();
        let feeds = list_feeds(&c).unwrap();
        assert!(feeds[0].last_error.as_deref().unwrap().contains("404"));
        assert_eq!(feeds[0].last_check, Some(NOW));
        let st = status(&c).unwrap();
        assert_eq!((st.feeds, st.enabled, st.items), (1, 1, 0));
        assert_eq!(st.last_check, Some(NOW));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_and_mutations_respect_the_gate() {
        let (dir, db) = temp_db("gate");
        seed_base(&db);
        // Seed one feed directly so a closed-gate poll has something to skip.
        {
            let c = Connection::open(&db).unwrap();
            ensure_schema(&c).unwrap();
            c.execute("INSERT INTO rss_feeds (url,name,enabled,auto_download,added_at) VALUES ('https://f/rss','',1,1,1)", []).unwrap();
        }
        let before = std::fs::read(&db).unwrap();
        let empty = FakeFetcher(std::collections::HashMap::new());
        assert!(matches!(check_now_with(&db, WriteGate::Disabled, &empty, NOW), Err(WriteError::Disabled)));
        assert!(matches!(set_enabled(&db, WriteGate::Disabled, 1, false, NOW), Err(WriteError::Disabled)));
        assert!(matches!(remove_feed(&db, WriteGate::Disabled, 1, NOW), Err(WriteError::Disabled)));
        assert!(matches!(set_auto_download(&db, WriteGate::Disabled, 1, false, NOW), Err(WriteError::Disabled)));
        assert_eq!(std::fs::read(&db).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_enabled_auto_and_remove_work_under_the_gate() {
        let (dir, db) = temp_db("mut");
        seed_base(&db);
        let id = add_feed(&db, WriteGate::Allowed, "https://f/rss", Some("F"), true, NOW).unwrap();
        assert!(set_enabled(&db, WriteGate::Allowed, id, false, NOW).unwrap());
        assert!(set_auto_download(&db, WriteGate::Allowed, id, false, NOW).unwrap());
        {
            let c = Connection::open(&db).unwrap();
            let f = &list_feeds(&c).unwrap()[0];
            assert!(!f.enabled && !f.auto_download);
        }
        // A disabled feed is skipped by check_now (0 feeds polled).
        let empty = FakeFetcher(std::collections::HashMap::new());
        let s = check_now_with(&db, WriteGate::Allowed, &empty, NOW).unwrap();
        assert_eq!(s.feeds, 0);
        // Remove deletes the row + items.
        assert!(remove_feed(&db, WriteGate::Allowed, id, NOW).unwrap());
        assert!(list_feeds(&Connection::open(&db).unwrap()).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readers_tolerate_a_missing_rss_schema() {
        let (dir, db) = temp_db("noreads");
        seed_base(&db); // no rss_* tables
        let c = Connection::open(&db).unwrap();
        assert!(list_feeds(&c).unwrap().is_empty());
        assert!(list_items(&c, None, 50).unwrap().is_empty());
        assert!(matched_items(&c, 50).unwrap().is_empty());
        assert_eq!(status(&c).unwrap(), RssStatus::empty());
        let snap = load(&db, None, 50).unwrap();
        assert!(snap.feeds.is_empty() && snap.items.is_empty() && snap.status.items == 0);
        // load on a missing file is an honest error, not an empty model.
        assert!(load(&dir.join("nope.db"), None, 50).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
