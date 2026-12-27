//! GalaHub GPUI shell — navy/gold "stream" chrome (U1), Home (U3), Library (U2).
//!
//! Slim 64px icon-only rail, page top strip (`GALA HUB / <TAB>` tag + a real
//! search field wired to `db::list_library_page`), and a floating now-playing
//! pill that only renders while something is actually playing (MP3 supplies
//! that state; until then it never shows).
//!
//! The Library page reads the real `%APPDATA%/media-hub/hub.db` read-only
//! through `galahub-core`: rotating movie showcase banner, filter chips, and a
//! 5-column poster wall with badges/progress/selection. The Downloads tab (W2-C)
//! is wired to the real queue via `downloads_service`. Poster art is rendered
//! from the on-disk poster cache when present; a tile with no art says "no
//! poster yet" rather than faking an image.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use galahub_core::arbitration;
use galahub_core::archiveorg;
use galahub_core::autodl;
use galahub_core::downloads;
use galahub_core::downloads_runner::STATUS_PAUSED;
use galahub_core::db::{
    self, HistoryEntry, LibraryItem, Recommendation, SpeedRow, WatchItem, WatchProgress,
};
use galahub_core::domain_probe;
use galahub_core::iptv;
use galahub_core::irc;
use galahub_core::movy;
use galahub_core::mpv_ipc::MediaPrefs;
use galahub_core::mpv_window::{self, MpvWindow};
use galahub_core::nepu;
use galahub_core::paths;
use galahub_core::player::{PlayerSession, PlayState};
use galahub_core::playlists;
use galahub_core::plutotv;
use galahub_core::posters;
use galahub_core::poster_store;
use galahub_core::watch_stats;
use galahub_core::recommender;
use galahub_core::rss_watch;
use galahub_core::stremio;
use galahub_core::system::{self, SystemSnapshot};
use galahub_core::twitch;
use galahub_core::writes;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, ElementId, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseMoveEvent, ObjectFit, ParentElement as _, Render,
    ScrollDelta, ScrollEvent, ScrollHandle, StatefulInteractiveElement as _,
    Styled, StyledImage as _, Window, div, img, linear_color_stop, linear_gradient, px, relative,
    rgb, rgba,
};

use crate::art;
use crate::autodl_ui;
use crate::browse::{self, AnimeAudio, AnimeChip, TvChip};
use crate::catalog::{self, CatalogState, CatalogTab, CatalogView};
use crate::catalog_filters::{self, CatalogSelection};
use crate::discover::{self, DiscoverChip, Sort};
use crate::downloads_service::{DownloadsService, ResolvedJob, ServiceConfig};
use crate::downloads_ui;
use crate::downloads_ui::{
    counts_line, download_action, finished_ticks, DownloadAction, JobCard, QueueView, Section,
};
use crate::releases::{self, CalendarChip};
use crate::rss_ui;
use crate::resolver_host::{self, HostId, IpcInbox, ResolveGate, ResolveOutcome, ResolverPump, ResolverService};
use crate::settings;
use crate::sources_ui::{self, SpeedSample};
use crate::titles;
use crate::webview::{self, WebviewHost, WebviewOpts};
use crate::home;
use crate::iptv_ui::{self, IptvView};
use crate::library::{self, CHIPS, Chip, POSTER_COLS, Showcase};
use crate::player_bar;
use crate::player_bar::{ControlAction, MpvCtl};
use crate::playlists_ui::{self, LibraryTab, PlaylistField};
use crate::prefs::Prefs;
use crate::theme::{self, Theme};
use crate::twitch_chat::{self, ChatEvent, ChatStatus};
use crate::twitch_ui::{self, DiscoverTab};
use crate::webview::player_ctrl::{
    self, Decision, PlayerLayout, PlayerLocation, PlayerLocationState, PlayerPrefs,
    PlayerSessionGate, PlayerView, WindowMode,
};
use galahub_core::releases::UpcomingItem;

pub const TITLE: &str = "GalaHub";
/// Tag shown at the left of every page top strip.
pub const TAG_ROOT: &str = "GALA HUB";

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn now_seed() -> u64 {
    library::seed_from_nanos(now_nanos())
}

/// Parse `#RRGGBB` (or `#RGB`) into an `Rgba` for a coloured chatter name. An
/// unparseable string falls back to white (the chat colours originate in
/// [`galahub_core::irc`], which only ever returns a valid hex, so this is a
/// defensive default).
fn hex_to_rgb(hex: &str) -> gpui_kit::Rgba {
    let h = hex.trim().trim_start_matches('#');
    match u32::from_str_radix(h, 16) {
        Ok(v) if h.len() == 6 => rgb(v),
        _ => rgb(0xffffff),
    }
}

/// An empty [`twitch::PlaySample`] for a probe whose second sample could not be
/// read (the player went away): reports "nothing loaded", never a fabricated
/// advancing/frozen timeline.
fn empty_play_sample() -> twitch::PlaySample {
    twitch::PlaySample {
        loaded: false,
        video_pts: f64::NAN,
        audio_pts: f64::NAN,
        fps: 0.0,
        paused_for_cache: false,
        paused: false,
        eof: false,
        idle: true,
        time_pos: 0.0,
        duration: 0.0,
    }
}

/// Edit a single-line text buffer from a key event — the same rules as the
/// top-strip search field (append, Backspace, Escape clears, Space, cap 96).
/// Returns whether the buffer changed. Shared by the Stremio/Archive source
/// page inputs.
fn edit_line(buf: &mut String, ev: &KeyDownEvent) -> bool {
    let ks = &ev.keystroke;
    match ks.key.as_str() {
        "backspace" => return buf.pop().is_some(),
        "escape" => {
            if !buf.is_empty() {
                buf.clear();
                return true;
            }
            return false;
        }
        "enter" | "tab" | "up" | "down" | "left" | "right" | "home" | "end" | "delete" => {
            return false;
        }
        "space" => {
            if !ks.modifiers.control && !ks.modifiers.alt && buf.chars().count() < 96 {
                buf.push(' ');
                return true;
            }
            return false;
        }
        _ => {}
    }
    if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
        let typed = ks.key_char.as_deref().or_else(|| {
            if ks.key.chars().count() == 1 {
                Some(ks.key.as_str())
            } else {
                None
            }
        });
        if let Some(s) = typed {
            if buf.chars().count() < 96 && !s.chars().any(|c| c.is_control()) {
                buf.push_str(s);
                return true;
            }
        }
    }
    false
}

/// Which source-page text field a [`AppView::source_field`] element edits.
#[derive(Clone, Copy)]
enum SourceField {
    StremioTmdb,
    ArchiveQuery,
    TwitchChannel,
    IptvUrl,
    IptvFile,
    /// IPTV tab: the URL field (adds via the tab's own reload path).
    IptvUrlTab,
    /// IPTV tab: the local-file field.
    IptvFileTab,
    /// IPTV tab: the channel-search buffer (edits reload the channel page).
    IptvSearch,
    /// IPTV tab: the category-sidebar filter (client-side only).
    IptvGroupSearch,
    /// TWITCH tab: the Shorts source input (blank = the built-in default).
    TwitchShortsSource,
}

/// Honest note for a gated favourite toggle (U7c). `want` is the state the
/// click asked for; the receipt comes straight from `writes::favourite_set`.
pub fn favourite_note(title: &str, want: bool, r: &writes::ToggleReceipt) -> String {
    let on = if want { "added to favourites" } else { "removed from favourites" };
    if r.changed {
        let backup = r
            .backup
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "hub.db.bak".into());
        return format!("“{title}”: {on} · pre-write backup {backup}");
    }
    if !r.found {
        return format!("“{title}”: no matching library_items row — nothing was written.");
    }
    format!("“{title}”: favourite already {} — nothing was written.", if want { "on" } else { "off" })
}

/// Honest note for a gated Calendar Track/untrack (`writes::watchlist_toggle`).
pub fn watchlist_note(title: &str, r: &writes::WatchlistReceipt) -> String {
    if r.changed {
        let backup = r
            .backup
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "hub.db.bak".into());
        return if r.on_list {
            format!("Tracked “{title}” · pre-write backup {backup}")
        } else {
            format!("Untracked “{title}” (row kept with watched = 0) · pre-write backup {backup}")
        };
    }
    if r.on_list {
        format!("“{title}” is already tracked — nothing was written.")
    } else {
        format!("“{title}” was not tracked — nothing was written.")
    }
}

#[derive(Clone, Copy)]
struct NavItem {
    id: &'static str,
    label: &'static str,
    icon: &'static str,
}

/// Rail destinations (owner wave 2b): Home, Calendar, Library, Movies,
/// Anime, Downloads, Settings. The standalone **Sources** tab was removed — its
/// pages now live under Settings — and TV/Live TV are gone too (the TV NEPU
/// catalog remains reachable in code).
const NAV: [NavItem; 7] = [
    NavItem { id: "home", label: "Home", icon: "⌂" },
    NavItem { id: "calendar", label: "Calendar", icon: "▦" },
    NavItem { id: "library", label: "Library", icon: "▤" },
    NavItem { id: "movies", label: "Movies", icon: "▶" },
    NavItem { id: "anime", label: "Anime", icon: "◈" },
    NavItem { id: "downloads", label: "Downloads", icon: "⇩" },
    NavItem { id: "settings", label: "Settings", icon: "⚙" },
];

/// Home hero slideshow + paged-row sizing (owner wave 1). The hero shows up to
/// `HERO_MAX_SLIDES` real picks, auto-advancing every `HERO_INTERVAL_SECS`;
/// PICKED FOR YOU is one row of `PICKS_PER_ROW`; the paged rows show
/// `*_PER_PAGE` cards and step by that amount.
const HERO_MAX_SLIDES: usize = 5;
const HERO_INTERVAL_SECS: u64 = 6;
const PICKS_PER_ROW: usize = 5;
const CONTINUE_PER_PAGE: usize = 3;
const WATCHLIST_PER_PAGE: usize = 3;

/// The `GALA HUB / <TAB>` tag text, e.g. `GALA HUB / MOVIES`.
#[allow(dead_code)] // whole-tag form for page titles (strip renders it two-tone)
pub fn page_tag(page: &'static str) -> String {
    match NAV.iter().find(|n| n.id == page) {
        Some(n) => format!("{TAG_ROOT} / {}", n.label.to_uppercase()),
        None if page == "rss" => format!("{TAG_ROOT} / WATCHLIST RSS"),
        None => TAG_ROOT.to_string(),
    }
}

/// The visible status line shown while a resolve is running (W2-D).
pub fn resolving_note(query: &str) -> String {
    format!("Resolving “{query}” via Cinejoy → Movy → NEPU…")
}

/// The route a resolve takes, for the honest note: a movie, or an episode
/// (`S<nn>E<nn>`). Pure so it is unit-testable.
pub fn resolve_route(episode: Option<(u32, u32)>) -> String {
    match episode {
        Some((s, e)) => format!("S{s:02}E{e:02}"),
        None => "movie".to_string(),
    }
}

/// Honest note for a [`ResolveOutcome::Playable`]: which source/lane served it and
/// the quality tier. Source headers are reported but the mpv session does not
/// forward them yet (play_path takes only a path), so the note says so rather
/// than implying a header-carrying load.
pub fn playable_note(
    title: &str,
    source: &arbitration::SourceKind,
    quality: arbitration::Quality,
    resolved_from: &str,
    headers: &str,
) -> String {
    let hdr = if headers.trim().is_empty() {
        "no source headers needed"
    } else {
        "source headers (Referer/User-Agent) forwarded to mpv"
    };
    format!(
        "Resolved “{title}” via {src} ({q}) from {resolved_from} — {hdr}.",
        src = source.as_str(),
        q = quality.as_str(),
    )
}

/// Honest note for a [`ResolveOutcome::Failed`]: every attempted source's error
/// text, in attempt order (Cinejoy → Movy → NEPU), plus any arbitration error.
pub fn failed_note(title: &str, attempts: &[(String, String)]) -> String {
    if attempts.is_empty() {
        return format!("Resolve “{title}”: no source returned a candidate.");
    }
    let parts: Vec<String> = attempts.iter().map(|(s, e)| format!("{s}: {e}")).collect();
    format!("Resolve “{title}” failed — {}", parts.join(" · "))
}

/// TMDB id for a resolve query, read via the `tmdb_api_key` setting in hub.db
/// (read-only). `None` on any failure — Movy then reports its honest
/// "numeric tmdb id is required" error, never a guessed id.
fn tmdb_id_for(query: &str) -> Option<String> {
    let path = galahub_core::paths::default_db_path().ok()?;
    let conn = galahub_core::db::open_read_only(&path).ok()?;
    let key = galahub_core::db::settings_get(&conn, "tmdb_api_key").ok().flatten()?;
    galahub_core::posters::tmdb_id_for_title(query, &key)
        .ok()
        .flatten()
        .map(|n| n.to_string())
}

/// Whether a stored `path` is playable directly by mpv: a direct http(s) URL, or
/// a non-empty local file that exists. Anything else (empty, or a bare source
/// id) must go through the source resolvers. Pure over `file_exists` so it is
/// unit-testable without touching the filesystem.
fn is_direct_target(path: &str, file_exists: bool) -> bool {
    sources_ui::is_direct_url(Some(path)) || (file_exists && !path.trim().is_empty())
}

/// Whether a library row's title is worth a TMDB poster lookup: a real title,
/// not junk like "Untitled file" / "Video stream" (those keep the honest
/// "no poster yet" placeholder tile).
fn library_poster_searchable(title: &str) -> bool {
    let q = titles::search_query(title);
    !q.is_empty() && q != titles::UNTITLED_FILE && q != titles::VIDEO_STREAM
}

/// Whether a `YYYY-MM-DD` release date falls in `(y, m)` (L5). A blank or
/// malformed date (a TBA row that belongs to no month) is kept visible, so the
/// calendar's month filter never silently drops undated rows.
pub fn date_in_month(date: &str, y: i32, m: u32) -> bool {
    match releases::parse_ymd(date) {
        Some((dy, dm, _)) => dy == y && dm == m,
        None => true,
    }
}


/// The Hub tab's two sub-sections (Tauri `HubTab`): STATS · RELEASES.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HubTab {
    Stats,
    Releases,
}

impl HubTab {
    const ALL: [HubTab; 2] = [HubTab::Stats, HubTab::Releases];

    fn label(self) -> &'static str {
        match self {
            HubTab::Stats => "STATS",
            HubTab::Releases => "RELEASES",
        }
    }
}

/// Which TMDB upcoming feed the Hub → RELEASES grid is showing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ReleaseKind {
    Movie,
    Tv,
}

impl ReleaseKind {
    fn as_str(self) -> &'static str {
        match self {
            ReleaseKind::Movie => "movie",
            ReleaseKind::Tv => "tv",
        }
    }
}

/// How long a recently-released title stays in the "Recently released" group
/// (reference `RECENT_WINDOW_DAYS`). Older titles are dropped entirely so stale
/// catalogue rows never sit above the upcoming ones.
const RELEASE_RECENT_WINDOW_DAYS: i64 = 60;

/// The reference `groupMedia` split: `released` (dated ≤ today, within the
/// recent window, newest first), `upcoming` (dated > today, soonest first), and
/// `tba` (undated, title order). Pure: takes the two ISO day strings so it is
/// unit-testable without the clock.
#[derive(Debug, Default, PartialEq)]
struct ReleaseGroups {
    released: Vec<UpcomingItem>,
    upcoming: Vec<UpcomingItem>,
    tba: Vec<UpcomingItem>,
}

fn group_release_media(items: Vec<UpcomingItem>, today: &str, cutoff: &str) -> ReleaseGroups {
    let mut g = ReleaseGroups::default();
    for it in items {
        let d = it.release_date.trim();
        if d.is_empty() {
            g.tba.push(it);
        } else if d > today {
            g.upcoming.push(it);
        } else if d >= cutoff {
            g.released.push(it);
        }
        // else: released before the window — intentionally omitted.
    }
    g.released
        .sort_by(|a, b| b.release_date.trim().cmp(a.release_date.trim()));
    g.upcoming
        .sort_by(|a, b| a.release_date.trim().cmp(b.release_date.trim()));
    g.tba
        .sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    g
}

/// A bordered honest panel (an empty/loading/error line) shared by the Hub panes.
fn hub_panel(t: &Theme, msg: &str) -> AnyElement {
    div()
        .p(px(16.))
        .rounded(px(theme::RADIUS_CARD))
        .bg(t.bg2)
        .border_1()
        .border_color(t.border)
        .text_size(px(11.5))
        .text_color(t.text_dim)
        .child(msg.to_string())
        .into_any_element()
}

/// What a hearted-release → NEPU check actually produced (reference
/// `ReleaseCheckResult`, minus the fields the GPUI grid does not show).
#[derive(Debug, Default)]
struct ReleaseCheckReport {
    /// Titles newly matched on NEPU with a real stream id (ready to store).
    found: Vec<galahub_core::release_watch::NewRelease>,
    /// Titles NEPU searched but did not have (yet).
    not_found: Vec<String>,
    /// Per-title errors (NEPU unreachable / challenge not cleared, etc.).
    errors: Vec<String>,
}

/// Minimal percent-encoding for a search query value (mirrors the reference's
/// `releases.rs::urlencode`).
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

/// The blocking core of the hearted-release → NEPU check (reference
/// `check_hearted_impl`). For each hearted `(title, poster_path)` it runs a real
/// NEPU search, requires a genuine title match, browses the matched detail page
/// for a real stream id, and returns a `nepu-release` candidate. Nothing is
/// fabricated: an unmatched title lands in `not_found`, a page without sources
/// in `errors`. Runs off the UI thread over an already bridged
/// [`ResolverService`]; only `String` data crosses back, so it is `Send`.
fn check_hearted_core(
    svc: &mut ResolverService,
    hearted: &[(String, Option<String>)],
) -> ReleaseCheckReport {
    let mut out = ReleaseCheckReport::default();
    for (title, poster) in hearted {
        let query = galahub_core::release_watch::clean_release_title(title);
        let query = if query.is_empty() { title.clone() } else { query };
        let search_url = format!(
            "{}/search/{}",
            galahub_core::nepu::DEFAULT_DOMAIN,
            urlencode(&query)
        );
        let page = match svc.nepu_browse(&search_url) {
            Ok(p) => p,
            Err(e) => {
                out.errors.push(format!("{title}: search failed: {e}"));
                continue;
            }
        };
        let items: Vec<galahub_core::release_watch::NepuCandidate> = page
            .items
            .iter()
            .map(|i| galahub_core::release_watch::NepuCandidate {
                title: i.title.clone(),
                href: i.href.clone(),
                year: i.year.clone(),
            })
            .collect();
        let idx = match galahub_core::release_watch::best_match_index(title, &items) {
            Some(i) => i,
            None => {
                out.not_found.push(title.clone());
                continue;
            }
        };
        let item = &page.items[idx];
        let detail = match svc.nepu_browse(&item.href) {
            Ok(d) => d,
            Err(e) => {
                out.errors
                    .push(format!("{title}: matched '{}' but detail browse failed: {e}", item.title));
                continue;
            }
        };
        let stream = match detail.streams.first() {
            Some(s) => s,
            None => {
                out.errors.push(format!(
                    "{title}: NEPU page '{}' has no playable sources",
                    item.href
                ));
                continue;
            }
        };
        let reason = format!(
            "Hearted release — now on NEPU{}",
            if item.year.trim().is_empty() {
                String::new()
            } else {
                format!(" ({})", item.year.trim())
            }
        );
        out.found.push(galahub_core::release_watch::NewRelease {
            title: title.clone(),
            reason,
            poster: releases::upcoming_poster_url(poster.as_deref()),
            play_url: item.href.clone(),
            play_stream_id: stream.stream_id.clone(),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// No-TMDB recommender enrichment: resolve each model pick through the SAME
// off-screen NEPU host the catalog / RELEASES use (mirror of
// `check_hearted_core`). A pick survives when it is genuinely on NEPU (real
// poster URL + playable page target) OR already in the user's library; a pick
// in neither is dropped and reported. Nothing is fabricated — an unmatched or
// source-less title is dropped, never invented.
// ---------------------------------------------------------------------------

/// What a no-TMDB NEPU enrichment run produced.
#[derive(Default)]
struct NepuPickReport {
    /// The rows to store (owned library picks + genuine NEPU matches).
    rows: Vec<galahub_core::recommender::EnrichedRow>,
    /// Titles dropped: neither in the library nor resolvable on NEPU.
    dropped: Vec<String>,
    /// Per-title NEPU errors (search failures) — surfaced honestly, first only.
    errors: Vec<String>,
    /// How many model picks were considered.
    total: usize,
}

/// The blocking core of the no-TMDB recommender enrichment. For each model pick
/// it runs a real NEPU search, requires a genuine title match (canonical
/// equality, the same rule the release watcher uses), and resolves the matched
/// detail page for a real stream id. A pick already in the library survives even
/// without a NEPU card. Runs off the UI thread over an already bridged
/// [`ResolverService`] (only `String`/`Path` data crosses back, so it is `Send`).
fn nepu_enrich_picks_core(
    svc: &mut ResolverService,
    plan: &galahub_core::recommender::NepuPlan,
    poster_dir: Option<&std::path::Path>,
) -> NepuPickReport {
    let base = nepu::DEFAULT_DOMAIN;
    let mut out = NepuPickReport::default();
    let mut prefetch: Vec<poster_store::PrefetchItem> = Vec::new();
    let mut seen_posters: HashSet<String> = HashSet::new();
    for pick in &plan.picks {
        out.total += 1;
        let in_library = galahub_core::recommender::title_in_library(&pick.title, &plan.library);
        let query = galahub_core::recommender::clean_title(&pick.title);
        let query = if query.is_empty() { pick.title.clone() } else { query };

        let mut poster: Option<String> = None;
        let mut play_url: Option<String> = None;
        let mut play_stream_id: Option<String> = None;
        let mut nepu_resolved = false;
        match svc.nepu_search(&query, base) {
            Ok(page) => {
                let items: Vec<galahub_core::release_watch::NepuCandidate> = page
                    .items
                    .iter()
                    .map(|i| galahub_core::release_watch::NepuCandidate {
                        title: i.title.clone(),
                        href: i.href.clone(),
                        year: i.year.clone(),
                    })
                    .collect();
                if let Some(idx) =
                    galahub_core::release_watch::best_match_index(&pick.title, &items)
                {
                    let item = &page.items[idx];
                    nepu_resolved = true;
                    play_url = Some(item.href.clone());
                    // The card's own poster URL is a real image; prefetch it into
                    // the on-disk store exactly like the catalog browse does.
                    if !item.poster_url.trim().is_empty() {
                        poster = Some(item.poster_url.clone());
                        if let Some(key) = poster_store::key_from_url(&item.poster_url)
                            && seen_posters.insert(key.clone())
                        {
                            prefetch.push(poster_store::PrefetchItem {
                                key,
                                kind: poster_store::ArtKind::Poster,
                                url: item.poster_url.clone(),
                            });
                        }
                    }
                    // The detail page carries the real stream id (play target).
                    if let Ok(detail) = svc.nepu_browse(&item.href)
                        && let Some(s) = detail.streams.first()
                    {
                        play_stream_id = Some(s.stream_id.clone());
                    }
                }
            }
            Err(e) => out
                .errors
                .push(format!("{}: NEPU search failed: {e}", pick.title)),
        }

        match galahub_core::recommender::pick_source(in_library, nepu_resolved) {
            Some(source) => out.rows.push(galahub_core::recommender::EnrichedRow {
                title: pick.title.clone(),
                reason: pick.reason.clone(),
                source: source.to_string(),
                poster,
                play_url,
                play_stream_id,
            }),
            None => out.dropped.push(pick.title.clone()),
        }
    }
    if !prefetch.is_empty()
        && let Some(dir) = poster_dir
        && let Ok(idx) = poster_store::ArtIndex::open(
            &poster_store::index_db_path(dir),
            &poster_store::posters_root(dir),
        )
    {
        let _ = poster_store::prefetch(
            &idx,
            &prefetch,
            poster_store::DEFAULT_WORKERS,
            poster_store::now(),
        );
    }
    out
}

/// The full no-TMDB run result handed back to the main thread: rows stored, the
/// honest per-outcome report, and a fresh recommender status (for the status line).
struct NepuRun {
    stored: usize,
    report: NepuPickReport,
    status: Option<recommender::RecommendStatus>,
}



/// Rewrite a NEPU URL's `nepu.us` host to the prefs domain override (when one
/// is set) so a moved NEPU domain is honoured for catalog browsing. Only the
/// core default host is rewritten; any other host (or a missing override) is
/// left untouched. Pure so it is unit-tested.
pub fn apply_nepu_domain(url: &str, override_host: Option<&str>) -> String {
    const DEFAULT_HOST: &str = "nepu.us";
    let host = match override_host {
        Some(h) if !h.trim().is_empty() => h.trim(),
        _ => return url.to_string(),
    };
    match url.find("://nepu.us") {
        Some(i) => {
            let head = &url[..i + 3]; // through "://"
            let tail = &url[i + 3 + DEFAULT_HOST.len()..];
            format!("{head}{host}{tail}")
        }
        None => url.to_string(),
    }
}

/// The build's default host for a source with a real domain (used as the
/// `current_domain` hint for the OpenRouter domain autofetch). Pure.
pub fn source_default_domain(id: &str) -> &'static str {
    match id {
        "nepu" => "nepu.us",
        "movy" => "movy.sc",
        "cinejoy" => "cinejoy.pk",
        _ => "",
    }
}

/// User-agent for the hidden resolver pages, so source sites serve their full
/// desktop markup rather than a bot/minimal page.
pub const RESOLVER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";

/// The honest live-status line shown under every resolve control: the path is
/// wired, but whether it can resolve is only knowable against a live WebView2.
pub const RESOLVER_LIVE_NOTE: &str =
    "Resolve runs Cinejoy (HTTP) → Movy → NEPU off the UI thread, through the hidden wry WebView2 \
     host (pumped by a short timer, so the window keeps responding). NEPU/Movy sit behind \
     Cloudflare, so a resolve may still fail; every source's real error is shown. (Live WebView2 \
     behaviour is unverified without a live WebView2 session.)";

/// A1-12: ticks a loaded player may sit idle (no `idle-active == false` yet)
/// before the 250 ms poll loop gives up and stops, so it is never immortal.
// The player tick keeps polling for this many 250 ms ticks after a load before
// giving up while idle. It must outlast a slow CDN HLS *connect*: the resolver
// hands mpv a manifest on a throttling/307-redirecting host, and mpv can sit in
// `idle-active` (manifest not yet loaded) for well over a minute before the
// first frame. The old 40 ticks (10 s) expired first, so `player_playing` never
// flipped true and the video child stayed hidden even though mpv did play.
const PLAYER_LOOP_IDLE_GRACE_TICKS: u32 = 600; // 600 × 250 ms = 150 s

/// Height (logical px) of the player control bar at the bottom of the player
/// view — the strip `PlayerLayout` reserves for the video child window.
const PLAYER_BAR_H: f32 = 72.0;
/// The Library showcase ("FROM YOUR LIBRARY") auto-rotate interval.
const SHOWCASE_INTERVAL_SECS: u64 = 8;
/// Cap on the one-shot library poster fill (bounded network lookups).
const LIBRARY_POSTER_FILL_MAX: usize = 60;
/// Vertical space (logical px) the player's ⚙ settings panel needs above the
/// control bar; the mpv child window is shrunk by this while it is open so the
/// panel (GPUI, below the child) is not covered by the video.
const PLAYER_SETTINGS_RESERVE_H: f32 = 286.0;

/// MP2: the win32 child window that hosts mpv's video output. `Pending` until
/// the first render reads the GPUI window's HWND; `Failed` carries the honest
/// reason (visible in the probe log, never a fake "playing" state).
/// The native window id GPUI's window exposes for child-window embedding:
/// the Win32 HWND on Windows, the X11/XCB window id on X11 (incl. XWayland).
/// A pure Wayland surface has no embeddable id, so that is an honest error.
fn native_window_id(window: &Window) -> Result<isize, String> {
    use raw_window_handle::RawWindowHandle;
    let h = raw_window_handle::HasWindowHandle::window_handle(window)
        .map_err(|e| format!("window handle unavailable: {e:?}"))?;
    match h.as_raw() {
        #[cfg(target_os = "windows")]
        RawWindowHandle::Win32(w) => Ok(w.hwnd.get()),
        #[cfg(not(target_os = "windows"))]
        RawWindowHandle::Xcb(w) => Ok(w.window.get() as isize),
        #[cfg(not(target_os = "windows"))]
        RawWindowHandle::Xlib(w) => Ok(w.window as isize),
        #[cfg(not(target_os = "windows"))]
        RawWindowHandle::Wayland(_) => Err(
            "window is a Wayland surface with no X11 id — mpv video embedding needs the X11 (XWayland) backend"
                .to_string(),
        ),
        _ => Err("window handle is not a supported native window id".to_string()),
    }
}

enum VideoHost {
    Pending,
    Failed(String),
    Ready(MpvWindow),
}

/// Parse `--probe [secs]` / `--probe=secs` from the command line (MP2 manual
/// visual check): opens the shell, shows the hidden video child window, and
/// quits after `secs` (default 5, clamped 1..=600). `None` = normal run.
pub fn probe_secs_from_args(args: &[String]) -> Option<u64> {
    let mut found = false;
    let mut secs: u64 = 5;
    for (i, a) in args.iter().enumerate() {
        if a == "--probe" {
            found = true;
            if let Some(next) = args.get(i + 1) {
                if let Ok(n) = next.parse::<u64>() {
                    secs = n;
                }
            }
        } else if let Some(rest) = a.strip_prefix("--probe=") {
            found = true;
            if let Ok(n) = rest.parse::<u64>() {
                secs = n;
            }
        }
    }
    found.then(|| secs.clamp(1, 600))
}

/// `galahub-gpui <file>`: a positional argument naming an existing local file
/// asks the shell to play it at startup (opening a media file from a file
/// manager / shell). Anything else (flags, missing files) is ignored — the
/// play path itself reports a missing file honestly.
pub fn startup_play_from_args(args: &[String]) -> Option<String> {
    let mut skip_next = false;
    for a in args.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--probe" {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') {
            continue;
        }
        if std::path::Path::new(a).is_file() {
            return Some(a.clone());
        }
    }
    None
}

pub struct AppView {
    theme: Theme,
    page: &'static str,
    db_path: String,
    /// Search-filtered rows from `db::list_library_page` (or the read error).
    library: Result<Vec<LibraryItem>, String>,
    /// Latest `watch_history` progress per path (progress bars / Unwatched).
    progress: HashMap<String, WatchProgress>,
    chip: Chip,
    selected: Option<i64>,
    search: String,
    search_focus: FocusHandle,
    /// Rotating banner over the library's movie rows.
    showcase: Showcase,
    /// Top stored recommendation (Home Spotlight) or its read error.
    rec: Result<Option<Recommendation>, String>,
    /// ALL stored picks, newest run first — the Home "PICKED FOR YOU" lane.
    recs: Result<Vec<Recommendation>, String>,
    /// Recommender status line: last run / model used / live model availability
    /// (from `recommender::status`). `None` until the first background probe.
    rec_status: Option<recommender::RecommendStatus>,
    /// Honest text for the Home PICKED FOR YOU status/refresh line ("Asking the
    /// model…", a result summary, or a failure).
    rec_note: Option<String>,
    /// Whether a background recommender refresh is in flight (guards a dup click).
    rec_refreshing: bool,
    /// Whether the idle auto-refresh timer is running (started once from the
    /// shell; it lives for the whole app session).
    auto_refresh_timer_started: bool,
    /// Epoch seconds of the last playback activity — the idle clock the auto
    /// refresh measures its 30-min no-playback window against. Seeded at startup
    /// and refreshed while a player is genuinely active.
    rec_last_active: i64,
    /// Number of titles currently in `dismissed_recommendations` (drives the
    /// "Restore dismissed (N)" link). Refreshed with every `load()`.
    dismissed_count: usize,
    /// Real unfinished `watch_history` rows, newest per path (Home).
    continue_rows: Result<Vec<HistoryEntry>, String>,
    /// Real `source_speed` rows for the Discover lane pane (empty when the
    /// table is absent -> honest "not connected" / "not measured yet").
    speeds: Result<Vec<SpeedRow>, String>,
    /// Discover (Movies) chip + sort state (U4).
    #[allow(dead_code)]
    discover_chip: DiscoverChip,
    #[allow(dead_code)]
    discover_sort: Sort,
    /// Discover card under the pointer (hover actions render only for it).
    discover_hover: Option<i64>,
    /// Honest note from the last action click: Discover bookmark / Library ★
    /// (gated `favourite_set`, U7c), Calendar Track (gated `watchlist_toggle`,
    /// U7c), or PLAY / download (still waiting for MP3 / MP4).
    discover_note: Option<String>,
    /// TV / Anime tab chip + sort state (U5).
    #[allow(dead_code)]
    tv_chip: TvChip,
    #[allow(dead_code)]
    tv_sort: Sort,
    #[allow(dead_code)]
    anime_chip: AnimeChip,
    /// Anime audio track filter (SUB / DUB) — NEPU's anime categories split
    /// series/movies by audio, so this is a server-side category reload.
    anime_audio: AnimeAudio,
    #[allow(dead_code)]
    anime_sort: Sort,
    /// TV / Anime tab view mode + the live NEPU catalog browse state. Each tab
    /// can either show its scoped local library rows (the previous behaviour)
    /// or browse the live NEPU catalog (`/shows`, `/anime`) through the same
    /// off-screen WebView2 resolver host the movies use.
    #[allow(dead_code)]
    tv_view: CatalogView,
    #[allow(dead_code)]
    anime_view: CatalogView,
    tv_catalog: CatalogState,
    anime_catalog: CatalogState,
    /// Discover (Movies) view mode + its live NEPU `/movies` catalog state.
    #[allow(dead_code)]
    discover_view: CatalogView,
    discover_catalog: CatalogState,
    /// Per-tab honest note for the last catalog action (e.g. a failed
    /// "Load more"). Discover's broader `discover_note` is separate.
    tv_catalog_note: Option<String>,
    anime_catalog_note: Option<String>,
    discover_catalog_note: Option<String>,
    /// Monotonic request id for catalog browses. Each browse/append captures the
    /// id it started with so a stale response cannot clobber a newer tab state.
    catalog_seq: u64,
    /// Whether a background catalog poster-fill task is running (guards a
    /// duplicate fill per tab while one is in flight).
    catalog_posters_running: bool,
    /// Calendar chip, `releases_watchlist` rows, and the month shown relative
    /// to the current UTC month (0 = this month).
    cal_chip: CalendarChip,
    watchlist: Result<Vec<WatchItem>, String>,
    cal_month_offset: i32,
    /// Live CPU/RAM snapshot from Win32 (`None` = API unavailable).
    sys: Option<SystemSnapshot>,
    /// The mpv child process + IPC client, once a PLAY has spawned one.
    player: Option<PlayerSession>,
    /// Latest poll of the session (time/duration/paused/volume). `None` until
    /// the first poll after a load.
    player_state: Option<PlayState>,
    /// Display title for the current load when it is a resolved stream (its URL
    /// is plumbing, so the path alone would read as "Video stream").
    player_label: Option<String>,
    /// Now-playing flag, kept true between polls so the pill and the mpv child
    /// window stay up; it only follows what mpv actually reports.
    player_playing: bool,
    /// Set when a loadfile is issued, cleared when playback ends / mpv is gone.
    /// It makes the embedded video child visible immediately instead of waiting
    /// for the poll to observe `active` (a slow HLS can take a minute to report
    /// the first frame, and a live stream may report no `duration` at all).
    video_active: bool,
    /// Whether the one-shot startup poster fill has been kicked off.
    posters_started: bool,
    /// Idle-hide state machine driving the pill (resets on pointer move over it).
    player_idle: player_bar::IdleHide,
    /// Honest note from the player: missing mpv, a save result, or a control error.
    player_note: Option<String>,
    /// Whether the 250 ms poll loop has been started (it is started once).
    player_tick_started: bool,
    /// Whether `history_upsert` has run for the current playback start.
    player_history_written: bool,
    /// Consecutive idle polls since the last frame; bounds the poll loop so a
    /// session that never starts cannot keep it alive (A1-12).
    player_idle_ticks: u32,
    /// Real `settings` table rows (U6 Settings page), or the read error.
    settings_map: Result<BTreeMap<String, String>, String>,
    /// Honest note from a read-only Settings control click (U7 note).
    settings_note: Option<String>,
    /// Auto-download (autodl): the real `auto_downloads` journal + `autodl_*`
    /// config read from hub.db (a separate journal from the manual Downloads
    /// queue — see docs/PARITY.md).
    autodl: autodl_ui::AutodlModel,
    /// Honest note from the last auto-download action (toggle/cap/cleanup/delete).
    autodl_note: Option<String>,
    /// U8b poster art: the data dir holding `posters/` (`posters/w342`,
    /// `posters/w780`), the hub.db `path -> TMDB key` maps from
    /// `poster_cache` / `backdrop_cache`, and the bounded decoded-texture LRU.
    art_root: std::path::PathBuf,
    art_keys: db::ArtKeys,
    art_cache: Entity<art::ArtCache>,
    /// U8c poster cache: real index numbers (None = no poster-cache.db yet),
    /// the running prefetch's (processed, total), and the last result note.
    art_stats: Option<poster_store::ArtStats>,
    prefetch: Option<(usize, usize)>,
    prefetch_note: Option<String>,
    /// U8d local cover art: the running extraction's (processed, total) and
    /// the last result note.
    local_art: Option<(usize, usize)>,
    local_art_note: Option<String>,
    /// MP2: the mpv video child window host + its last placed rect (physical
    /// px) so a resize only calls MoveWindow when the rect actually changed.
    video_host: VideoHost,
    video_placed: Option<(i32, i32, i32, i32)>,
    /// `--probe` seconds: show the child window and quit after N s (manual
    /// visual check of the embedding). `None` in normal runs.
    video_probe_secs: Option<u64>,
    /// A local file given on the command line (`galahub-gpui file.mkv`): played
    /// once the view has mounted (see [`startup_play_from_args`]).
    startup_play: Option<String>,
    video_probe_reported: bool,
    // ── W2 Sources: measured lane speeds + read-only hub.db source data ──
    /// Real `source_speed` rows flattened for the card speed lines (from
    /// `arbitration::load_all`, or `db::source_speeds` when that read is
    /// unavailable). Empty = nothing measured (honest "no measurement yet").
    speed_samples: Vec<SpeedSample>,
    /// Stremio configured addon URLs + enabled count (pure hub.db read; the
    /// manifest fetch behind `addons_get` is never run at render).
    stremio_configured: Vec<String>,
    stremio_enabled: usize,
    /// The configured addon base URLs the owner switched OFF (`stremio::disabled_urls`).
    stremio_disabled: Vec<String>,
    /// Read-only `iptv_sources` rows (`Err` = tables absent / hub.db unreadable).
    iptv_sources: Result<Vec<iptv::IptvSource>, String>,
    /// Read-only `twitch_favorites` rows.
    twitch_favs: Result<Vec<twitch::TwitchFavorite>, String>,
    /// Honest note from a source-page action (write gate, missing host, …).
    source_note: Option<String>,
    /// Stremio page: TMDB input + focus + click-only resolve result.
    stremio_tmdb: String,
    stremio_focus: FocusHandle,
    stremio_streams: Option<Result<Vec<stremio::StremioStream>, String>>,
    stremio_loading: bool,
    /// IPTV page: selected source id + its groups/channels (read on click).
    iptv_sel: Option<i64>,
    iptv_groups: Vec<iptv::IptvGroup>,
    iptv_channels: Vec<iptv::IptvChannel>,
    /// IPTV favourites across every source (read-only, from `load`).
    iptv_fav_groups: Vec<iptv::IptvFavGroup>,
    iptv_fav_channels: Vec<iptv::IptvChannel>,
    /// Twitch page: `twitch_top_streams` result (click-only).
    twitch_top: Option<twitch::TwitchTopStreams>,
    /// Twitch page: add-a-favourite input + focus.
    twitch_add: String,
    twitch_add_focus: FocusHandle,
    // ── Discover tab strip (NEPU · TWITCH · IPTV · HUB) ──
    /// The Discover page's selected tab. Defaults to NEPU (the catalog).
    discover_tab: DiscoverTab,
    /// A live top-streams directory fetch is in flight.
    twitch_top_loading: bool,
    /// Per-channel on-demand probe results (login -> resolve) for the TWITCH
    /// tab's favourite / top-stream rows.
    twitch_probe: HashMap<String, twitch::TwitchResolve>,
    /// Channels currently being probed / played (guards duplicate clicks).
    twitch_probe_pending: std::collections::HashSet<String>,
    /// The TWITCH tab's channel input buffer + focus (Play / Favourite).
    twitch_play_input: String,
    twitch_play_focus: FocusHandle,
    /// Honest note from a TWITCH-tab action (playing / not live / error).
    twitch_tab_note: Option<String>,
    /// Downloaded preview thumbnails for the directory, keyed by login
    /// (login -> local file path). gpui hasn't an HTTP client configured, so
    /// previews are fetched to disk, not loaded from the URL.
    twitch_thumbs: HashMap<String, String>,
    // ── TWITCH tab: commercial breaks + Shorts (parity with Twitch.tsx) ──
    /// Auto-check mpv's timelines while a Twitch channel is playing.
    twitch_ad_auto_check: bool,
    /// Switch to Shorts automatically after enough suspected-ad probes.
    twitch_ad_auto_switch: bool,
    /// The latest ad-detection probe (`None` = idle, never probed).
    twitch_ad_probe: Option<twitch::AdProbe>,
    /// A probe (two samples ~0.9 s apart) is in flight.
    twitch_ad_probe_pending: bool,
    /// Consecutive suspected-ad probes (the auto-switch streak).
    twitch_ad_streak: u32,
    /// The channel currently on the player (what a break returns to).
    twitch_current_channel: String,
    /// The ad-break run state.
    twitch_in_break: bool,
    twitch_break_channel: String,
    twitch_break_note: Option<String>,
    twitch_break_started: Option<Instant>,
    /// The Shorts queue resolved for a break / browse + the playing index.
    twitch_shorts: Vec<twitch::ShortsItem>,
    twitch_short_idx: usize,
    twitch_shorts_loading: bool,
    /// The Shorts source input buffer + focus (blank = built-in default).
    twitch_shorts_source: String,
    twitch_shorts_focus: FocusHandle,
    /// The ad/break scheduler loop generation (stops when the tab is left).
    twitch_ad_gen: u64,
    twitch_ad_timer_started: bool,
    /// Whether the Shorts resolve that populated `twitch_shorts` was for a break.
    twitch_shorts_for_break: bool,
    // ── TWITCH tab: live chat (anonymous IRC, read-only) ──
    /// The channel the chat worker is currently joined to (a login).
    tw_chat_channel: String,
    /// The change-channel input buffer + focus.
    tw_chat_channel_input: String,
    tw_chat_input_focus: FocusHandle,
    /// The current honest connection state.
    tw_chat_status: ChatStatus,
    /// The latest honest extra line (a NOTICE / a transient error), if any.
    tw_chat_note: Option<String>,
    /// The chat log (newest at the back), capped at `twitch_ui::CHAT_MAX_MESSAGES`.
    tw_chat_log: VecDeque<irc::ChatMessage>,
    /// The scroll handle for the message list (auto-scrolled to the newest).
    tw_chat_scroll: ScrollHandle,
    /// The channel's current chatter count (0 = the NAMES list has not arrived).
    tw_chat_chatters: usize,
    /// The live worker's event receiver (`None` = no worker).
    tw_chat_rx: Option<Receiver<ChatEvent>>,
    /// The live worker's stop flag.
    tw_chat_stop: Option<Arc<AtomicBool>>,
    /// Worker generation — a stale worker's events are ignored after a switch.
    tw_chat_gen: u64,
    /// Whether the chat drain timer loop is running.
    tw_chat_timer_started: bool,
    /// The generation the running drain loop belongs to (so a channel switch
    /// starts a fresh loop for the new generation).
    tw_chat_timer_gen: u64,
    iptv_add_url: String,
    iptv_add_url_focus: FocusHandle,
    iptv_add_file: String,
    iptv_add_file_focus: FocusHandle,
    // ── IPTV tab (parity with reference Iptv.tsx) ──
    /// IPTV tab: channel browser vs the pinned Favorites view.
    iptv_view: IptvView,
    /// IPTV tab: the active category (None = all categories).
    iptv_active_group: Option<String>,
    /// IPTV tab: category-sidebar filter text + its focus handle.
    iptv_group_search: String,
    iptv_group_search_focus: FocusHandle,
    /// IPTV tab: channel-search text + its focus handle.
    iptv_search: String,
    iptv_search_focus: FocusHandle,
    /// IPTV tab: whether the rare-category long tail is expanded.
    iptv_show_rare: bool,
    /// IPTV tab: total channels matching the current source/group/search.
    iptv_total: i64,
    /// IPTV tab: total starred channels (Favorites view paging).
    iptv_fav_channel_count: i64,
    /// IPTV tab: a "load more" append is in flight.
    iptv_loading_more: bool,
    /// IPTV tab: honest note (write gate, load result, play error, …).
    iptv_tab_note: Option<String>,
    /// IPTV tab: monotonic request id so a stale page read cannot clobber a
    /// newer filter state.
    iptv_tab_seq: u64,
    /// IPTV tab: channel-logo URLs whose download is in flight (dedupe).
    iptv_logos_inflight: HashSet<String>,
    /// Pluto page: click-only channel load.
    pluto_channels: Option<Result<Vec<plutotv::PlutoChannel>, String>>,
    pluto_loading: bool,
    /// Archive.org page: query input + focus + click-only results.
    archive_query: String,
    archive_focus: FocusHandle,
    archive_results: Option<Result<archiveorg::ArchiveSearchResult, String>>,
    archive_loading: bool,
    // ── W2-C Downloads tab: the real service + its live view-model ──
    /// The download facade, built lazily on first visit. `Idle` until then.
    downloads: DownloadsState,
    /// Last `snapshot()` for the tab (compared for change to avoid repaints).
    downloads_queue: QueueView,
    /// Whether the ~500 ms poll loop is running (started once per visit).
    downloads_tick_started: bool,
    /// Whether the yt-dlp argv disclosure is open (header button).
    downloads_args_open: bool,
    /// The Downloads tab's manual URL entry buffer, the chosen yt-dlp quality
    /// index (into `downloads_ui::QUALITY_OPTIONS`) and its focus handle. Start
    /// enqueues through the same `download_item` path the ⇩ buttons use.
    downloads_url: String,
    downloads_quality_idx: usize,
    downloads_url_focus: FocusHandle,
    // ── W2-D: the real source resolver (Cinejoy → Movy → NEPU) ──
    /// The lazily-built, hidden WebView2 resolver hosts + request pump (main
    /// thread only). Built on the first resolve from the GPUI window's HWND and
    /// reused after. Drained by a short timer while a resolve is in flight.
    resolver_pump: Option<ResolverPump>,
    /// One-resolve-at-a-time gate (guards against a duplicate resolve from a
    /// second click while one is still running).
    resolver_gate: ResolveGate,
    /// The gate guarding the dedicated Anime-catalog NEPU host
    /// ([`HostId::NepuAnime`]). Kept separate from [`Self::resolver_gate`] so the
    /// Anime catalog never waits for a Discover browse/resolve (a different page
    /// host) — a tab switch during a load starts immediately instead of being
    /// rejected.
    anime_catalog_gate: ResolveGate,
    /// Home feature hero: the top 10 NEPU popular movies (real browse), once
    /// fetched. `None` until started; `Err` carries the honest browse failure.
    home_popular: Option<Result<Vec<catalog::CatalogCard>, String>>,
    /// Request id of the live top-10 browse (stale-response guard).
    home_popular_req: u64,
    /// Which of the top-10 rows the Home hero currently features (seeded random,
    /// re-rolled by SHUFFLE).
    home_popular_pick: usize,
    /// True while the top-10 browse is in flight on a borrowed NEPU host/gate.
    home_popular_inflight: bool,
    /// Whether the resolver pump timer is running (started per resolve, stopped
    /// when the resolve finishes).
    resolver_pump_tick_started: bool,
    /// Whether the one-time startup pre-warm (build the resolver hosts so the
    /// shared Chromium spawns in the background) has been attempted.
    resolver_prewarm_attempted: bool,
    /// The shared resolve query buffer (NEPU/Movy/Cinejoy pages).
    resolver_query: String,
    resolver_focus: FocusHandle,
    // ── Home hero slideshow + paged rows (owner wave 1) ──
    /// Which featured pick the Home hero banner is showing (index into the
    /// real slideshow candidates; clamped at render).
    hero_slide: usize,
    /// Generation guard for the hero auto-advance timer: a manual prev/next (or
    /// leaving Home) bumps this so an in-flight tick from the old loop stops.
    hero_gen: u64,
    /// Whether the 6 s hero auto-advance loop is running (started once; the
    /// loop exits and clears this when the user leaves Home).
    hero_timer_started: bool,
    /// Page index (of 3 cards each) for the Home CONTINUE WATCHING row.
    continue_page: usize,
    /// Page index (of 3 cards each) for the Home WATCHLIST row.
    watchlist_page: usize,
    /// The Home poster tile currently under the pointer (its hover PLAY/⤓
    /// overlay renders only for it). Keyed by a per-tile string id.
    home_hover: Option<String>,
    /// Bumped on every rail-navigation to Home so the Home scroll container is
    /// rebuilt with a fresh element id → it always opens at offset 0 (a stale
    /// restored scroll offset no longer clips the hero).
    home_epoch: usize,
    /// What an in-flight resolve is for: play the winner, or enqueue it as a
    /// background download (the poster ⤓ overlay). One resolve at a time.
    resolve_mode: ResolveMode,
    // ── Wave 2a: player controls (feedback 7/8/9) ──
    /// Item 7 — collapses a duplicate same-target load (the double-click guard).
    player_gate: PlayerSessionGate,
    /// Item 8 — the player window mode + fullscreen flag driving the video rect.
    player_view: PlayerView,
    /// Item 8 — the live player preferences (volume/mute/speed/subtitles/tracks).
    player_prefs: PlayerPrefs,
    /// Item 9 — the route-change location machine (OnPage / MiniPill / Hidden).
    player_location: PlayerLocationState,
    /// Item 8 — whether the ⚙ settings panel is open.
    player_settings_open: bool,
    /// Item 8 — seconds since the last pointer move over the player view (auto-hide).
    player_mouse_idle: f32,
    /// The page to return to when the player view's ◀ Back is pressed.
    player_return_page: &'static str,
    /// The last mpv-reported video aspect (fit/fill rects); `None` until known.
    video_aspect: Option<f32>,
    /// A second mpv IPC client for the properties `PlayerSession` cannot set
    /// (speed/mute/sub-visibility/panscan/aspect). Rebuilt per session.
    player_ctl: Option<MpvCtl>,
    // ── Wave 2a: Library ──
    /// Resolved TMDB poster URLs per library path (no hub.db write) so a titled
    /// local row without a `poster_cache` row still shows real art.
    library_poster_urls: HashMap<String, String>,
    /// Whether the one-shot library poster fill has been started.
    library_posters_started: bool,
    /// Library showcase auto-rotate generation guard + started flag (8 s loop).
    showcase_gen: u64,
    showcase_timer_started: bool,
    // ── Wave 2a: Calendar all-releases ──
    /// TMDB upcoming-for-month cache, keyed by `(year, month)`.
    cal_upcoming: HashMap<(i32, u32), Result<Vec<UpcomingItem>, String>>,
    /// The month currently being fetched (guards a duplicate fetch).
    cal_upcoming_loading: Option<(i32, u32)>,
    /// Honest loading/error note for the all-releases fetch.
    cal_upcoming_note: Option<String>,
    /// The real `source = 'nepu-release'` recommendation rows (the HUB > RELEASES
    /// watcher's genuine NEPU new-release picks). Surfaced on the Calendar as an
    /// "On NEPU now" list when no TMDB key is configured — the honest stand-in for
    /// the all-releases calendar that needs a TMDB key.
    cal_nepu_releases: Vec<Recommendation>,
    /// Scroll handle for the release list (drives the month flip at the bounds).
    cal_scroll: ScrollHandle,
    // ── Wave 2b: Discover catalog filters + Settings prefs ──
    /// The GPUI-owned preference store (theme / source priority / per-source
    /// domain overrides). Loaded once at startup; the theme is applied then.
    prefs: Prefs,
    /// The Discover hub's NEPU catalog selection (tab id + one value per filter
    /// key) — the Series / Cartoons / 4K / 3D tabs and Sort / Quality / Genre.
    discover_sel: CatalogSelection,
    /// The Discover catalog browse state (a filtered listing, distinct from the
    /// Anime tab's `/anime` state).
    discover_filters_catalog: CatalogState,
    // ── Nepu.tsx parity: catalog search + title detail ──
    /// The Discover/Movies catalog search box buffer + its focus handle.
    catalog_query: String,
    catalog_query_focus: FocusHandle,
    /// The last catalog search's browse state + the submitted term (for the
    /// honest "0 results for …" label). A `non-Idle` state means the search
    /// results grid is shown instead of the tab catalog.
    catalog_search: CatalogState,
    catalog_search_term: String,
    /// The open NEPU title detail page (a poster click → detail), its honest
    /// note, and the selected season index for a series.
    catalog_detail: Option<nepu::NepuPage>,
    catalog_detail_note: Option<String>,
    catalog_detail_season: usize,
    // ── Wave 2b: Anime feature hero ──
    /// Which feature slide the Anime hero is showing (index into the loaded
    /// catalog's first few cards).
    anime_hero: usize,
    /// A monotonic tick driving the Anime hero rotation (so a wrap-around does
    /// not depend on the slide count).
    anime_hero_tick: u64,
    /// Whether the Anime hero auto-rotate loop is running.
    anime_hero_started: bool,
    // ── Wave 2b: Settings → Sources block ──
    /// Per-source domain override edit buffers, keyed by source id.
    domain_edit: HashMap<String, String>,
    /// Focus handles for the domain override inputs, keyed by source id.
    domain_focus: HashMap<String, FocusHandle>,
    /// Per-source "⟳ Autofetch domains" status (the last run's honest result).
    source_autofetch: HashMap<String, AutofetchState>,
    // ── Discover HUB tab (Stats + Releases) ──
    /// Which Discover tab strip entry is selected (NEPU · Twitch · IPTV · Hub).
    /// Which Hub sub-tab is selected (Stats · Releases).
    hub_tab: HubTab,
    /// Real watch-history stats (or its read error) for the Hub → STATS page.
    hub_stats: Result<watch_stats::WatchStats, String>,
    /// The Hub → RELEASES grid's TMDB feed (kind + region), loaded lazily.
    hub_release_kind: ReleaseKind,
    hub_release_region: String,
    /// `None` until the first fetch; then the real rows or the honest error.
    hub_media: Option<Result<Vec<UpcomingItem>, String>>,
    hub_media_loading: bool,
    /// Honest note from a Hub action (heart toggle, NEPU release check).
    hub_note: Option<String>,
    /// Whether the NEPU hearted-release check is running (guards a re-click).
    hub_check_running: bool,
    // ── Playlists tab (Library page, parity with reference Playlists.tsx) ──
    /// Library page sub-tab: the poster wall or the Playlists tab.
    lib_tab: LibraryTab,
    /// Read-only `playlists` rows (each with its item count) or the read error.
    playlists: Result<Vec<playlists::Playlist>, String>,
    /// Selected playlist id in the Playlists tab (None = none selected).
    playlist_sel: Option<i64>,
    /// The selected playlist's items (refreshed on select and after a write).
    playlist_items: Vec<playlists::PlaylistItem>,
    /// New-playlist name buffer + focus.
    playlist_new: String,
    playlist_new_focus: FocusHandle,
    /// Add-path/URL buffer + focus for the selected playlist.
    playlist_add: String,
    playlist_add_focus: FocusHandle,
    /// Import-file path buffer + focus.
    playlist_import: String,
    playlist_import_focus: FocusHandle,
    /// Export-path buffer + focus (blank = default location).
    playlist_export: String,
    playlist_export_focus: FocusHandle,
    /// Honest note from a Playlists-tab action (write gate, result, error).
    playlist_note: Option<String>,
    // ── RSS Watch (rss_watch) ──
    /// The read model: feeds + selected feed's items + counts, or the read
    /// error. `Err` while hub.db is unreadable.
    rss: Result<rss_watch::RssSnapshot, String>,
    /// The feed whose items are shown (`None` = all recorded items).
    rss_selected: Option<i64>,
    /// Add-feed form buffers + focus handles.
    rss_url: String,
    rss_url_focus: FocusHandle,
    rss_name: String,
    rss_name_focus: FocusHandle,
    /// The new feed's auto-download default (reference checkbox).
    rss_auto: bool,
    /// Honest note from the last RSS action (add / poll / remove / play error).
    rss_note: Option<String>,
    /// An add/poll round-trip is in flight (drives the loading labels).
    rss_busy: bool,
}


/// Why the shared resolver is running — decides what `resolve_finished` does
/// with a playable stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolveMode {
    /// Load the winner into the mpv player (the normal ▶ path).
    Play,
    /// Queue the winner as a background download (never start playback).
    Download,
}

/// Lazy lifecycle of the app-facing [`DownloadsService`].
enum DownloadsState {
    /// Not constructed yet — built on the first visit to the Downloads tab.
    Idle,
    /// A real service with the manager thread running.
    Ready(DownloadsService),
    /// The honest reason the service could not start (yt-dlp missing, or
    /// hub.db unreadable). The tab shows this instead of inventing jobs.
    Unavailable(String),
}

/// Per-source "⟳ Autofetch domains" status shown under a Settings source card.
enum AutofetchState {
    /// A background autofetch is in flight ("Checking domains…").
    Loading,
    /// The honest result: the working domains found, or the real error.
    Done(Result<Vec<String>, String>),
}

/// Which catalog-state vector a browse targets. The three fixed [`CatalogTab`]s
/// plus the Discover hub's own filtered slot. The `Tv` / `Movie` slots are
/// retained for the retired TV tab + the old Discover movie slot.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CatSlot {
    Tv,
    Anime,
    Movie,
    Discover,
    /// The Discover/Movies catalog search results (Nepu.tsx parity).
    Search,
}

impl From<CatalogTab> for CatSlot {
    fn from(t: CatalogTab) -> Self {
        match t {
            CatalogTab::Tv => CatSlot::Tv,
            CatalogTab::Anime => CatSlot::Anime,
            CatalogTab::Movie => CatSlot::Movie,
        }
    }
}

impl AppView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let search_focus = cx.focus_handle();
        let stremio_focus = cx.focus_handle();
        let archive_focus = cx.focus_handle();
        let twitch_add_focus = cx.focus_handle();
        let twitch_play_focus = cx.focus_handle();
        let twitch_shorts_focus = cx.focus_handle();
        let tw_chat_input_focus = cx.focus_handle();
        let iptv_add_url_focus = cx.focus_handle();
        let iptv_add_file_focus = cx.focus_handle();
        let iptv_group_search_focus = cx.focus_handle();
        let iptv_search_focus = cx.focus_handle();
        let resolver_focus = cx.focus_handle();
        let downloads_url_focus = cx.focus_handle();
        let catalog_query_focus = cx.focus_handle();
        let playlist_new_focus = cx.focus_handle();
        let playlist_add_focus = cx.focus_handle();
        let playlist_import_focus = cx.focus_handle();
        let playlist_export_focus = cx.focus_handle();
        let rss_url_focus = cx.focus_handle();
        let rss_name_focus = cx.focus_handle();
        // Wave 2b: load the GPUI prefs store and apply the persisted theme
        // process-wide before the first paint (the shell's `theme` mirrors it).
        let prefs = Prefs::load();
        theme::set_active(prefs.theme());
        let mut domain_focus: HashMap<String, FocusHandle> = HashMap::new();
        let mut domain_edit: HashMap<String, String> = HashMap::new();
        for name in ["nepu", "movy", "cinejoy"] {
            domain_focus.insert(name.to_string(), cx.focus_handle());
            domain_edit.insert(
                name.to_string(),
                prefs.source_domain(name).unwrap_or_default(),
            );
        }
        let mut view = Self {
            theme: theme::current(),
            page: "home",
            db_path: "(no path)".into(),
            library: Err("not loaded yet".into()),
            progress: HashMap::new(),
            chip: Chip::All,
            selected: None,
            search: String::new(),
            search_focus,
            showcase: Showcase::default(),
            rec: Ok(None),
            recs: Ok(Vec::new()),
            rec_status: None,
            rec_note: None,
            rec_refreshing: false,
            auto_refresh_timer_started: false,
            rec_last_active: writes::now_unix(),
            dismissed_count: 0,
            continue_rows: Ok(Vec::new()),
            speeds: Ok(Vec::new()),
            discover_chip: DiscoverChip::Movie,
            discover_sort: Sort::RecentlyAdded,
            discover_hover: None,
            discover_note: None,
            tv_chip: TvChip::Series,
            tv_sort: Sort::RecentlyAdded,
            anime_chip: AnimeChip::All,
            anime_audio: AnimeAudio::Sub,
            anime_sort: Sort::RecentlyAdded,
            tv_view: CatalogView::Library,
            anime_view: CatalogView::Library,
            tv_catalog: CatalogState::Idle,
            anime_catalog: CatalogState::Idle,
            discover_view: CatalogView::Library,
            discover_catalog: CatalogState::Idle,
            tv_catalog_note: None,
            anime_catalog_note: None,
            discover_catalog_note: None,
            catalog_seq: 0,
            catalog_posters_running: false,
            cal_chip: CalendarChip::All,
            watchlist: Ok(Vec::new()),
            cal_month_offset: 0,
            sys: None,
            player: None,
            player_state: None,
            player_label: None,
            player_playing: false,
            video_active: false,
            posters_started: false,
            player_idle: player_bar::IdleHide::new(),
            player_note: None,
            player_tick_started: false,
            player_history_written: false,
            player_idle_ticks: 0,
            settings_map: Ok(BTreeMap::new()),
            settings_note: None,
            autodl: autodl_ui::AutodlModel::default(),
            autodl_note: None,
            art_root: std::path::PathBuf::new(),
            art_keys: db::ArtKeys::default(),
            art_cache: art::ArtCache::new_entity(art::TEXTURE_BUDGET_BYTES, cx),
            art_stats: None,
            prefetch: None,
            prefetch_note: None,
            local_art: None,
            local_art_note: None,
            video_host: VideoHost::Pending,
            video_placed: None,
            video_probe_secs: None,
            startup_play: None,
            video_probe_reported: false,
            speed_samples: Vec::new(),
            stremio_configured: Vec::new(),
            stremio_enabled: 0,
            stremio_disabled: Vec::new(),
            iptv_sources: Ok(Vec::new()),
            twitch_favs: Ok(Vec::new()),
            source_note: None,
            stremio_tmdb: String::new(),
            stremio_focus,
            stremio_streams: None,
            stremio_loading: false,
            iptv_sel: None,
            iptv_groups: Vec::new(),
            iptv_channels: Vec::new(),
            iptv_fav_groups: Vec::new(),
            iptv_fav_channels: Vec::new(),
            twitch_top: None,
            twitch_add: String::new(),
            twitch_add_focus,
            discover_tab: DiscoverTab::Nepu,
            twitch_top_loading: false,
            twitch_probe: HashMap::new(),
            twitch_probe_pending: std::collections::HashSet::new(),
            twitch_play_input: String::new(),
            twitch_play_focus,
            twitch_tab_note: None,
            twitch_thumbs: HashMap::new(),
            twitch_ad_auto_check: false,
            twitch_ad_auto_switch: false,
            twitch_ad_probe: None,
            twitch_ad_probe_pending: false,
            twitch_ad_streak: 0,
            twitch_current_channel: String::new(),
            twitch_in_break: false,
            twitch_break_channel: String::new(),
            twitch_break_note: None,
            twitch_break_started: None,
            twitch_shorts: Vec::new(),
            twitch_short_idx: 0,
            twitch_shorts_loading: false,
            twitch_shorts_source: String::new(),
            twitch_shorts_focus,
            twitch_ad_gen: 0,
            twitch_ad_timer_started: false,
            twitch_shorts_for_break: false,
            tw_chat_channel: String::new(),
            tw_chat_channel_input: String::new(),
            tw_chat_input_focus,
            tw_chat_status: ChatStatus::Disconnected {
                reason: "No channel yet — open a channel above, or type one in the CHAT panel.".into(),
            },
            tw_chat_note: None,
            tw_chat_log: VecDeque::new(),
            tw_chat_scroll: ScrollHandle::new(),
            tw_chat_chatters: 0,
            tw_chat_rx: None,
            tw_chat_stop: None,
            tw_chat_gen: 0,
            tw_chat_timer_started: false,
            tw_chat_timer_gen: 0,
            iptv_add_url: iptv_ui::DEFAULT_PLAYLIST.to_string(),
            iptv_add_url_focus,
            iptv_add_file: String::new(),
            iptv_add_file_focus,
            iptv_view: IptvView::Channels,
            iptv_active_group: None,
            iptv_group_search: String::new(),
            iptv_group_search_focus,
            iptv_search: String::new(),
            iptv_search_focus,
            iptv_show_rare: false,
            iptv_total: 0,
            iptv_fav_channel_count: 0,
            iptv_loading_more: false,
            iptv_tab_note: None,
            iptv_tab_seq: 0,
            iptv_logos_inflight: HashSet::new(),
            pluto_channels: None,
            pluto_loading: false,
            archive_query: String::new(),
            archive_focus,
            archive_results: None,
            archive_loading: false,
            downloads: DownloadsState::Idle,
            downloads_queue: QueueView::default(),
            downloads_tick_started: false,
            downloads_args_open: false,
            downloads_url: String::new(),
            downloads_quality_idx: 0,
            downloads_url_focus,
            resolver_pump: None,
            resolver_gate: ResolveGate::new(),
            anime_catalog_gate: ResolveGate::new(),
            home_popular: None,
            home_popular_req: 0,
            home_popular_pick: 0,
            home_popular_inflight: false,
            resolver_pump_tick_started: false,
            resolver_prewarm_attempted: false,
            resolver_query: String::new(),
            resolver_focus,
            hero_slide: 0,
            hero_gen: 0,
            hero_timer_started: false,
            continue_page: 0,
            watchlist_page: 0,
            home_hover: None,
            home_epoch: 0,
            resolve_mode: ResolveMode::Play,
            player_gate: PlayerSessionGate::new(),
            player_view: PlayerView::windowed(),
            player_prefs: PlayerPrefs::default(),
            player_location: PlayerLocationState::new(),
            player_settings_open: false,
            player_mouse_idle: 0.0,
            player_return_page: "home",
            video_aspect: None,
            player_ctl: None,
            library_poster_urls: HashMap::new(),
            library_posters_started: false,
            showcase_gen: 0,
            showcase_timer_started: false,
            cal_upcoming: HashMap::new(),
            cal_upcoming_loading: None,
            cal_upcoming_note: None,
            cal_nepu_releases: Vec::new(),
            cal_scroll: ScrollHandle::new(),
            prefs,
            discover_sel: CatalogSelection::new(catalog_filters::DEFAULT_TAB),
            discover_filters_catalog: CatalogState::Idle,
            catalog_query: String::new(),
            catalog_query_focus,
            catalog_search: CatalogState::Idle,
            catalog_search_term: String::new(),
            catalog_detail: None,
            catalog_detail_note: None,
            catalog_detail_season: 0,
            anime_hero: 0,
            anime_hero_tick: 0,
            anime_hero_started: false,
            domain_edit,
            domain_focus,
            source_autofetch: HashMap::new(),
            hub_tab: HubTab::Stats,
            hub_stats: Ok(watch_stats::WatchStats::empty()),
            hub_release_kind: ReleaseKind::Movie,
            hub_release_region: "US".to_string(),
            hub_media: None,
            hub_media_loading: false,
            hub_note: None,
            hub_check_running: false,
            lib_tab: LibraryTab::Library,
            playlists: Ok(Vec::new()),
            playlist_sel: None,
            playlist_items: Vec::new(),
            playlist_new: String::new(),
            playlist_new_focus,
            playlist_add: String::new(),
            playlist_add_focus,
            playlist_import: String::new(),
            playlist_import_focus,
            playlist_export: String::new(),
            playlist_export_focus,
            playlist_note: None,
            rss: Ok(rss_watch::RssSnapshot {
                feeds: Vec::new(),
                items: Vec::new(),
                status: rss_watch::RssStatus { feeds: 0, enabled: 0, items: 0, last_check: None },
            }),
            rss_selected: None,
            rss_url: String::new(),
            rss_url_focus,
            rss_name: String::new(),
            rss_name_focus,
            rss_auto: true,
            rss_note: None,
            rss_busy: false,
        };
        view.load();
        view.ensure_posters(cx);
        view.ensure_release_posters(cx);
        view.ensure_library_posters(cx);
        view.ensure_rec_status(cx);
        view.ensure_auto_refresh_timer(cx);
        view
    }

    /// Record (and log once) why the mpv child window could not be hosted.
    fn set_video_failed(&mut self, why: impl Into<String>) {
        let why = why.into();
        eprintln!("[video-host] mpv child window unavailable: {why}");
        self.video_host = VideoHost::Failed(why);
    }

    /// `--probe N`: show the hidden mpv video child window and quit after N s.
    pub fn with_probe(mut self, secs: Option<u64>) -> Self {
        self.video_probe_secs = secs;
        self
    }

    /// `galahub-gpui <file>`: play a local file once the shell has mounted.
    pub fn with_startup_play(mut self, file: Option<String>) -> Self {
        self.startup_play = file;
        self
    }

    /// Kick off the startup file play after a short settle delay so the first
    /// frame (and the video host sync) has run before the player bar appears.
    pub fn spawn_startup_play(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.startup_play.take() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.page = "player";
                view.play_path(path, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// MP2: keep the native mpv child window attached to this GPUI window.
    /// Creates it once (hidden) from the window Win32 HWND, moves it to the
    /// video rect (`mpv_window::video_rect`) whenever the client size changes,
    /// and shows it only while playing — or during a `--probe` run. A failure
    /// is recorded honestly and never faked (nothing pretends to play).
    fn sync_video_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let VideoHost::Failed(why) = &self.video_host {
            if self.video_probe_secs.is_some() && !self.video_probe_reported {
                self.video_probe_reported = true;
                eprintln!("[video-probe] host failed: {why}");
            }
            return;
        }
        if let VideoHost::Pending = &self.video_host {
            let hwnd = match native_window_id(window) {
                Ok(id) => id,
                Err(e) => {
                    self.set_video_failed(e);
                    return;
                }
            };
            match MpvWindow::create(hwnd) {
                Ok(w) => self.video_host = VideoHost::Ready(w),
                Err(e) => {
                    self.set_video_failed(e);
                    return;
                }
            }
        }
        let VideoHost::Ready(host) = &self.video_host else {
            return;
        };
        let size = window.viewport_size();
        let scale = window.scale_factor();
        // Item 8: the child geometry comes from the pure `PlayerView::video_rect`
        // (Windowed/Fit/Fill/Pip/fullscreen) instead of the old fixed rect.
        // `viewport_size()` is LOGICAL px; `video_rect` lays out in PHYSICAL px
        // (it multiplies the rail/top/bar by `scale` internally).
        let layout = PlayerLayout::default();
        let vr = self.player_view.video_rect(
            size.width.as_f32(),
            size.height.as_f32(),
            scale,
            self.video_aspect,
            layout,
        );
        let mut rect = mpv_window::Rect { x: vr.x, y: vr.y, w: vr.w, h: vr.h };
        // In fullscreen the child covers the whole window, hiding the control
        // bar (native child draws above GPUI). Reserve the bar strip while the
        // controls are visible so they stay reachable.
        if self.player_view.fullscreen && self.player_controls_visible() {
            rect.h = (rect.h - layout.bar_h * scale).max(1.0);
        }
        // The ⚙ settings panel is GPUI painted just above the bar; shrink the
        // child by its height while it is open so the panel is not covered.
        if self.player_settings_open {
            rect.h = (rect.h - PLAYER_SETTINGS_RESERVE_H * scale).max(1.0);
        }
        let pixels = rect.to_pixels();
        if self.video_placed != Some(pixels) {
            if let Err(e) = host.set_rect(rect) {
                eprintln!("[video-host] mpv child window unavailable: {e}");
                self.video_host = VideoHost::Failed(e);
                return;
            }
            self.video_placed = Some(pixels);
        }
        // Visible only while a load is active AND the player route is showing
        // (on any other route the video collapses to the mini pill), or during
        // the probe.
        let on_player_route = self.page == "player";
        let want = ((self.video_active || self.player_playing) && on_player_route)
            || self.video_probe_secs.is_some();
        let visible = match &self.video_host {
            VideoHost::Ready(h) => h.is_visible(),
            _ => false,
        };
        if want != visible {
            if let VideoHost::Ready(h) = &self.video_host {
                if want {
                    h.show();
                } else {
                    h.hide();
                }
            }
        }
        if let Some(secs) = self.video_probe_secs {
            if !self.video_probe_reported {
                self.video_probe_reported = true;
                if let VideoHost::Ready(h) = &self.video_host {
                    eprintln!(
                        "[video-probe] child hwnd=0x{:x} parent=0x{:x} wid={} rect={:?} showing {}s",
                        h.hwnd(),
                        h.parent(),
                        h.wid_arg(),
                        pixels,
                        secs
                    );
                }
                cx.spawn(async move |_this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(secs))
                        .await;
                    eprintln!("[video-probe] done after {secs}s — quitting");
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
        }
    }

    /// (Re)read hub.db read-only: paged/search rows + per-path progress, the
    /// Home Spotlight pick and Continue Watching rows; plus a live CPU/RAM
    /// snapshot (cached ~2 s, real Win32 counters).
    fn load(&mut self) {
        let needle = self.search.trim().to_string();
        let opened = paths::default_db_path()
            .map(|p| {
                self.db_path = p.display().to_string();
                if let Some(dir) = p.parent() {
                    self.art_root = dir.to_path_buf();
                }
                p
            })
            .and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string()));
        match opened {
            Ok(conn) => {
                let search = if needle.is_empty() { None } else { Some(needle.as_str()) };
                let items = db::list_library_page(&conn, 500, 0, search).map_err(|e| e.to_string());
                let progress = db::watch_progress(&conn).map_err(|e| e.to_string());
                match (items, progress) {
                    (Ok(items), Ok(progress)) => {
                        self.library = Ok(items);
                        self.progress = progress;
                    }
                    (Err(e), _) => {
                        self.library = Err(e);
                        self.progress.clear();
                    }
                    (_, Err(e)) => {
                        self.library = Err(e);
                        self.progress.clear();
                    }
                }
                // Home picks: the SAME ranked/deduped/new-first/dismissal-filtered
                // list the reference renders (`recommender::rank_picks`), capped
                // at `MAX_PICKS`. A dismissed title is gone here and everywhere.
                match db::recommendations(&conn) {
                    Ok(raw) => {
                        let (watched, owned) = recommender::read_seen_sets(&conn);
                        let dismissed = recommender::read_dismissed_keys(&conn);
                        self.dismissed_count = dismissed.len();
                        // The real `nepu-release` rows (the HUB > RELEASES
                        // watcher's genuine picks) drive the Calendar's no-TMDB
                        // "On NEPU now" list.
                        self.cal_nepu_releases = raw
                            .iter()
                            .filter(|r| r.source == "nepu-release")
                            .cloned()
                            .collect();
                        self.recs = Ok(recommender::rank_picks(
                            raw,
                            &watched,
                            &owned,
                            &dismissed,
                            recommender::MAX_PICKS,
                        ));
                    }
                    Err(e) => {
                        self.recs = Err(e.to_string());
                        self.cal_nepu_releases.clear();
                        self.dismissed_count = 0;
                    }
                }
                // The Spotlight hero fallback is the first ranked pick (never a
                // dismissed one); the raw error is kept for the honest error card.
                self.rec = match &self.recs {
                    Ok(v) => Ok(v.first().cloned()),
                    Err(e) => Err(e.clone()),
                };
                self.continue_rows = db::continue_watching(&conn, 12).map_err(|e| e.to_string());
                self.speeds = db::source_speeds(&conn).map_err(|e| e.to_string());
                self.watchlist = db::watchlist_rows(&conn).map_err(|e| e.to_string());
                self.settings_map = db::settings_all(&conn).map_err(|e| e.to_string());
                // Auto-download journal + config (separate from the manual queue).
                // A missing `auto_downloads` table (an old hub.db) is an honest
                // empty state, never an error.
                self.autodl = match autodl::config(&conn) {
                    Ok(cfg) => match autodl::list_all(&conn, false) {
                        Ok(items) => autodl_ui::AutodlModel::loaded(cfg, items),
                        Err(e) if e.contains("no such table") => {
                            autodl_ui::AutodlModel::loaded(cfg, Vec::new())
                        }
                        Err(e) => autodl_ui::AutodlModel::unavailable(e),
                    },
                    Err(e) if e.contains("no such table") => {
                        autodl_ui::AutodlModel::loaded(autodl::default_config(), Vec::new())
                    }
                    Err(e) => autodl_ui::AutodlModel::unavailable(e),
                };
                // Hub → STATS: real watch-history aggregates from hub.db.
                self.hub_stats =
                    watch_stats::compute(&conn, writes::now_unix()).map_err(|e| e.to_string());
                // Missing cache tables = empty maps -> honest placeholder tiles.
                self.art_keys = db::art_keys_by_path(&conn).unwrap_or_default();
                // W2: source-derived read-only data for the Sources page.
                self.stremio_configured = stremio::configured_urls(&conn);
                self.stremio_enabled = stremio::enabled_urls(&conn).len();
                self.stremio_disabled = stremio::disabled_urls(&conn);
                self.iptv_sources = iptv::iptv_sources(&conn).map_err(|e| e.to_string());
                self.iptv_fav_groups = iptv::iptv_fav_groups(&conn).unwrap_or_default();
                self.iptv_fav_channels = iptv::iptv_fav_channels(&conn, None, None, Some(200), Some(0))
                    .map(|p| p.items)
                    .unwrap_or_default();
                self.twitch_favs = twitch::twitch_list_favorites(&conn).map_err(|e| e.to_string());
                // Playlists tab: real rows (each with its item count) + the
                // selected playlist's items (empty when none selected).
                self.playlists = playlists::list_playlists(&conn).map_err(|e| e.to_string());
                self.playlist_items = match self.playlist_sel {
                    Some(id) => playlists::list_playlist_items(&conn, id).unwrap_or_default(),
                    None => Vec::new(),
                };
                // Prefer the arbitration reader; fall back to the read-only-safe
                // `db::source_speeds` when the `source_speed` table is absent
                // (load_all's `ensure_schema` cannot create it on a read-only db).
                self.speed_samples = match arbitration::load_all(&conn) {
                    Ok(rows) => SpeedSample::from_rows(&rows),
                    Err(_) => db::source_speeds(&conn)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|r| SpeedSample {
                            source: r.source,
                            lane: r.lane,
                            ewma_mib_s: r.ewma_mib_s,
                            samples: r.samples,
                        })
                        .collect(),
                };
            }
            Err(e) => {
                self.art_keys = db::ArtKeys::default();
                self.speed_samples.clear();
                self.stremio_configured.clear();
                self.stremio_enabled = 0;
                self.stremio_disabled.clear();
                self.iptv_sources = Err(e.clone());
                self.iptv_fav_groups.clear();
                self.iptv_fav_channels.clear();
                self.twitch_favs = Err(e.clone());
                self.playlists = Err(e.clone());
                self.playlist_items.clear();
                self.library = Err(e.clone());
                self.progress.clear();
                self.rec = Err(e.clone());
                self.recs = Err(e.clone());
                self.dismissed_count = 0;
                self.continue_rows = Err(e.clone());
                self.speeds = Err(e.clone());
                self.watchlist = Err(e.clone());
                self.cal_nepu_releases.clear();
                self.settings_map = Err(e.clone());
                self.autodl = autodl_ui::AutodlModel::unavailable(e.clone());
                self.hub_stats = Err(e);
            }
        }
        self.art_stats = self.read_art_stats();
        self.sys = system::system_snapshot();
        let n = self.showcase_count();
        if n != self.showcase.len() {
            self.showcase.reshape(n, now_seed());
        }
    }

    // ── Recommender (Home picks): background refresh + status ────────────

    /// Fill the recommender status line once, off the UI thread (the status read
    /// probes the local llama-server ports, so it must not block the first frame).
    /// A failure leaves the line absent (honest — nothing invented).
    fn ensure_rec_status(&mut self, cx: &mut Context<Self>) {
        let Ok(dbp) = paths::default_db_path() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move { recommender::status(&dbp) });
            let res = work.await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(s) = res {
                    view.rec_status = Some(s);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask the model for fresh picks on a background thread, then reload the
    /// stored rows. Honest: a closed write gate, no reachable model, or empty
    /// watch history + library all surface the recommender's own error text and
    /// store nothing.
    ///
    /// The enrichment path depends on the configured TMDB key: with one, today's
    /// TMDB-validated poster gate runs ([`recommender::refresh`]); without one,
    /// the model's picks are resolved through the SAME off-screen NEPU host the
    /// catalog/RELEASES use ([`nepu_enrich_picks_core`]) so the row gets a real
    /// NEPU poster URL + playable page target, and owned library titles still
    /// stand. Picks in neither are dropped and the count reported honestly.
    fn refresh_recommendations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rec_refreshing {
            return;
        }
        let dbp = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.rec_note = Some(format!("Recommender: nothing ran — {e}"));
                cx.notify();
                return;
            }
        };
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            self.rec_note = Some(recommender::WRITES_DISABLED.to_string());
            cx.notify();
            return;
        }
        // Decide the enrichment path from the configured TMDB key (read-only).
        let tmdb = db::open_read_only(&dbp)
            .ok()
            .and_then(|c| recommender::tmdb_key(&c));
        match recommender::enrichment_for(tmdb.as_deref()) {
            recommender::Enrichment::Tmdb => self.refresh_tmdb(dbp, gate, cx),
            recommender::Enrichment::Nepu => self.refresh_nepu(window, dbp, gate, cx),
        }
    }

    /// The TMDB-validated refresh path (a `tmdb_api_key` is configured).
    fn refresh_tmdb(&mut self, dbp: std::path::PathBuf, gate: writes::WriteGate, cx: &mut Context<Self>) {
        self.rec_refreshing = true;
        self.rec_note = Some("Asking the model…".to_string());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let res = recommender::refresh(&dbp, gate);
                let status = recommender::status(&dbp).ok();
                (res, status)
            });
            let (res, status) = work.await;
            let _ = this.update(cx, |view, cx| view.rec_refresh_finished(res, status, cx));
        })
        .detach();
    }

    /// The no-TMDB refresh path: ask the model, resolve each pick through the
    /// off-screen NEPU host, then store the survivors through the write gate.
    fn refresh_nepu(
        &mut self,
        window: &mut Window,
        dbp: std::path::PathBuf,
        gate: writes::WriteGate,
        cx: &mut Context<Self>,
    ) {
        if !self.resolver_gate.begin() {
            self.rec_note = Some(
                "Recommender: a resolve/browse is already running — try again shortly.".into(),
            );
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.rec_note = Some(format!("Recommender: resolver host unavailable — {e}"));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.rec_note =
                    Some("Recommender: the webview host was not available — nothing ran.".into());
                cx.notify();
                return;
            }
        };
        let dir = dbp.parent().map(|d| d.to_path_buf());
        self.rec_refreshing = true;
        self.rec_note = Some("Asking the model, then resolving picks on NEPU…".to_string());
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                // Stage 1: the model, grounded on real watch history + library
                // (no TMDB key / no TMDB seed needed).
                let plan = recommender::refresh_plan(&dbp, gate)?;
                // Stage 2: NEPU enrichment over the same off-screen host.
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                let report = nepu_enrich_picks_core(&mut svc, &plan, dir.as_deref());
                // Stage 3: store the survivors (gated; keeps nepu-release rows)
                // and stamp last_run / model_used.
                let now = writes::now_unix();
                let stored =
                    recommender::save_enriched(&dbp, gate, &plan.model_used, &report.rows, now)?;
                let status = recommender::status(&dbp).ok();
                Ok::<_, String>(NepuRun { stored, report, status })
            });
            let out = work.await;
            let _ = this.update(cx, |view, cx| view.rec_nepu_finished(out, cx));
        })
        .detach();
    }

    /// Apply a finished recommender refresh: reload the stored picks (so the
    /// Spotlight + PICKED FOR YOU rows show the new run), refresh the status line,
    /// and set an honest note.
    fn rec_refresh_finished(
        &mut self,
        res: Result<Vec<Recommendation>, String>,
        status: Option<recommender::RecommendStatus>,
        cx: &mut Context<Self>,
    ) {
        self.rec_refreshing = false;
        if let Some(s) = status {
            self.rec_status = Some(s);
        }
        match res {
            Ok(_) => {
                let model = self
                    .rec_status
                    .as_ref()
                    .map(|s| s.model_used.clone())
                    .unwrap_or_default();
                self.rec_note = Some(if model.is_empty() {
                    "Recommender stored fresh picks.".to_string()
                } else {
                    format!("Recommender stored fresh picks using {model}.")
                });
                self.hero_slide = 0;
                self.load();
            }
            Err(e) => {
                self.rec_note = Some(format!("Recommender: nothing stored — {e}"));
            }
        }
        cx.notify();
    }

    /// Apply a finished no-TMDB NEPU refresh: clear the resolve gate, reload the
    /// stored picks, refresh the status line, and set an honest note that carries
    /// the real stored + dropped counts.
    fn rec_nepu_finished(&mut self, out: Result<NepuRun, String>, cx: &mut Context<Self>) {
        self.resolver_gate.finish();
        self.rec_refreshing = false;
        match out {
            Ok(run) => {
                if let Some(s) = run.status {
                    self.rec_status = Some(s);
                }
                if run.stored > 0 {
                    let mut note = format!(
                        "Recommender stored {} pick(s) via NEPU (no TMDB key).",
                        run.stored
                    );
                    if !run.report.dropped.is_empty() {
                        note += &format!(
                            " Dropped {} (not in your library and not on NEPU).",
                            run.report.dropped.len()
                        );
                    }
                    if let Some(e) = run.report.errors.first() {
                        note += &format!(" Note: {e}");
                    }
                    self.rec_note = Some(note);
                    self.hero_slide = 0;
                    self.load();
                } else {
                    let mut note = format!(
                        "Recommender: no picks stored — none of the {} model pick(s) are in your library or on NEPU.",
                        run.report.total
                    );
                    if let Some(e) = run.report.errors.first() {
                        note += &format!(" Note: {e}");
                    }
                    self.rec_note = Some(note);
                }
            }
            Err(e) => {
                self.rec_note = Some(format!("Recommender: nothing stored — {e}"));
            }
        }
        cx.notify();
    }

    /// Dismiss one Home pick ("× Not interested"): persist the dismissal through
    /// the write gate on a background thread (the same gate + pre-write backup
    /// path REFRESH uses), then reload so the pick disappears. A closed gate or an
    /// empty title surface an honest note; nothing is written.
    fn dismiss_pick(&mut self, title: String, cx: &mut Context<Self>) {
        let title = title.trim().to_string();
        if title.is_empty() {
            return;
        }
        let dbp = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.rec_note = Some(format!("Dismiss: nothing saved — {e}"));
                cx.notify();
                return;
            }
        };
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            self.rec_note = Some(recommender::WRITES_DISABLED.to_string());
            cx.notify();
            return;
        }
        self.rec_note = Some(format!("Dismissing “{title}”…"));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_spawn(async move {
                    let now = writes::now_unix();
                    let (conn, _backup) =
                        writes::open_write_session(&dbp, gate, now).map_err(|e| e.to_string())?;
                    recommender::dismiss_recommendation(&conn, &title, now)?;
                    Ok::<String, String>(title)
                })
                .await;
            let _ = this.update(cx, |view, cx| view.dismiss_finished(out, cx));
        })
        .detach();
    }

    /// Apply a finished dismissal: reload the ranked picks (the title is now
    /// filtered out everywhere) and set the honest note.
    fn dismiss_finished(&mut self, out: Result<String, String>, cx: &mut Context<Self>) {
        match out {
            Ok(title) => {
                self.rec_note = Some(home::dismiss_note(&title));
                self.hero_slide = 0;
                self.load();
            }
            Err(e) => {
                self.rec_note = Some(format!("Dismiss: nothing saved — {e}"));
            }
        }
        cx.notify();
    }

    /// Bring every dismissed pick back ("Restore dismissed (N)"): clear the
    /// `dismissed_recommendations` rows through the write gate on a background
    /// thread, then reload so the picks return.
    fn restore_dismissed(&mut self, cx: &mut Context<Self>) {
        let dbp = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.rec_note = Some(format!("Restore: nothing saved — {e}"));
                cx.notify();
                return;
            }
        };
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            self.rec_note = Some(recommender::WRITES_DISABLED.to_string());
            cx.notify();
            return;
        }
        self.rec_note = Some("Restoring dismissed picks…".to_string());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_spawn(async move {
                    let now = writes::now_unix();
                    let (conn, _backup) =
                        writes::open_write_session(&dbp, gate, now).map_err(|e| e.to_string())?;
                    recommender::clear_dismissals(&conn)?;
                    Ok::<(), String>(())
                })
                .await;
            let _ = this.update(cx, |view, cx| view.restore_finished(out, cx));
        })
        .detach();
    }

    /// Apply a finished restore: reload so the dismissed picks return.
    fn restore_finished(&mut self, out: Result<(), String>, cx: &mut Context<Self>) {
        match out {
            Ok(()) => {
                self.rec_note = Some(home::restore_note());
                self.hero_slide = 0;
                self.load();
            }
            Err(e) => {
                self.rec_note = Some(format!("Restore: nothing saved — {e}"));
            }
        }
        cx.notify();
    }

    /// Start the idle auto-refresh timer once (it lives for the whole app
    /// session): every [`recommender::AUTO_REFRESH_POLL_SECS`] it re-checks the
    /// idle condition and, when a LOCAL llama-server answers, runs
    /// [`recommender::refresh_local`] off the UI thread. It NEVER uses OpenRouter.
    fn ensure_auto_refresh_timer(&mut self, cx: &mut Context<Self>) {
        if self.auto_refresh_timer_started {
            return;
        }
        self.auto_refresh_timer_started = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(recommender::AUTO_REFRESH_POLL_SECS))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.auto_refresh_tick(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One idle auto-refresh poll on the main thread. Cheap local guards first,
    /// then the blocking llama-server probe + the run go OFF the UI thread.
    /// Always returns `true` (the timer lives for the whole session).
    fn auto_refresh_tick(&mut self, cx: &mut Context<Self>) -> bool {
        // Never overlap a manual refresh; the core `RUNNING` guard covers any
        // remaining race.
        if self.rec_refreshing {
            return true;
        }
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            return true; // a run could store nothing anyway
        }
        let now = writes::now_unix();
        let last_run = self.rec_status.as_ref().map(|s| s.last_run).unwrap_or(0);
        let last_active = self.rec_last_active;
        // Cheap local pre-check (no network): only probe the llama ports when the
        // idle + interval windows already pass with what we know. The real gate
        // re-runs with the actual probe result in the background.
        if !recommender::should_auto_refresh(now, last_run, last_active, true) {
            return true;
        }
        let Ok(dbp) = paths::default_db_path() else {
            return true;
        };
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let llama = recommender::probe_llama();
                let db_last_run = recommender::last_run_secs(&dbp).unwrap_or(last_run);
                if recommender::should_auto_refresh(now, db_last_run, last_active, llama.is_some()) {
                    let res = recommender::refresh_local(&dbp, gate);
                    let status = recommender::status(&dbp).ok();
                    Some((res, status))
                } else {
                    None
                }
            });
            let out = work.await;
            let _ = this.update(cx, |view, cx| view.auto_refresh_finished(out, cx));
        })
        .detach();
        true
    }

    /// Apply a finished idle auto-refresh. `None` means the window was not met or
    /// no llama-server answered — nothing happened, so no note. A run that raced
    /// a manual REFRESH leaves the manual note/status alone.
    fn auto_refresh_finished(
        &mut self,
        out: Option<(
            Result<Vec<Recommendation>, String>,
            Option<recommender::RecommendStatus>,
        )>,
        cx: &mut Context<Self>,
    ) {
        let Some((res, status)) = out else {
            return;
        };
        if self.rec_refreshing {
            return; // a manual run owns the note/status line right now
        }
        if let Some(s) = status {
            self.rec_status = Some(s);
        }
        match res {
            Ok(picks) => {
                self.rec_note = Some(home::auto_refresh_note(picks.len()));
                self.hero_slide = 0;
                self.load();
            }
            Err(e) if e.contains("already in progress") => {
                // A manual run won the race; leave its status alone.
            }
            Err(e) => {
                self.rec_note = Some(format!("Auto-refresh: nothing stored — {e}"));
            }
        }
        cx.notify();
    }

    /// The honest status line for the Home status area: last run, model used, and
    /// the live model availability (a real llama-server probe + the OpenRouter
    /// setting). Delegates the formatting to the pure [`home::rec_status_line`];
    /// `None` until the first background probe lands.
    fn rec_status_line(&self) -> Option<String> {
        home::rec_status_line(self.rec_status.as_ref())
    }

    /// The Home REFRESH button (near PICKED FOR YOU / in the Spotlight empty
    /// state). Greyed while a run is in flight; the click runs the recommender on
    /// a background thread.
    fn rec_refresh_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let label = if self.rec_refreshing {
            "Asking the model…"
        } else {
            "REFRESH"
        };
        div()
            .id("picked-refresh")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .px(px(10.))
            .py(px(3.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.accent_soft)
            .border_1()
            .border_color(t.accent)
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.accent)
            .cursor_pointer()
            .hover(|s| s.bg(t.bg3))
            .on_click(cx.listener(move |this, _, window, cx| this.refresh_recommendations(window, cx)))
            .child(label)
            .into_any_element()
    }

    /// PICKED FOR YOU section header: the title, the REFRESH button and the
    /// honest status/refresh note line above the pick row.
    fn picked_section(&self, body: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let line = self.rec_note.clone().or_else(|| self.rec_status_line());
        let mut head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_dim)
                    .child("PICKED FOR YOU"),
            )
            .child(self.rec_refresh_button(cx));
        // "Restore dismissed (N)" — shown only while real dismissals exist.
        if let Some(label) = home::dismissed_link_label(self.dismissed_count) {
            head = head.child(
                div()
                    .id("picked-restore")
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.restore_dismissed(cx)))
                    .child(label),
            );
        }
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(relative(1.))
            .child(head);
        if let Some(note) = line {
            col = col.child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child(note),
            );
        }
        col.child(body).into_any_element()
    }

    /// An honest empty card for the recommender rows (LIBRARY SPOTLIGHT hero):
    /// the message, the REFRESH button and the status line. Nothing is faked.
    #[allow(dead_code)] // retained: old LIBRARY SPOTLIGHT hero / retired pane, now unused
    fn home_rec_empty_card(
        &self,
        title: &'static str,
        msg: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let line = self.rec_note.clone().or_else(|| self.rec_status_line());
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(relative(1.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .when(!title.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child(title),
                )
            })
            .child(
                div()
                    .text_size(px(theme::TEXT_UI))
                    .text_color(t.text_dim)
                    .child(msg.to_string()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .child(self.rec_refresh_button(cx))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_faint)
                            .child(line.unwrap_or_default()),
                    ),
            )
            .into_any_element()
    }

    fn showcase_count(&self) -> usize {
        self.showcase_items().len()
    }

    /// Whether a library path already has real art on disk (poster/backdrop from
    /// the hub.db cache, local extracted art, or a resolved TMDB URL).
    fn item_has_art(&self, path: &str) -> bool {
        art::poster_for(&self.art_keys, &self.art_root, path).is_some()
            || art::backdrop_for(&self.art_keys, &self.art_root, path).is_some()
            || art::local_art_file(&self.art_root, path).is_some()
            || self
                .library_poster_urls
                .get(path)
                .and_then(|u| art::poster_for_url(&self.art_root, u))
                .is_some()
    }

    /// The Library showcase candidates: the library's movies that already have
    /// art (the owner: rotate through items that HAVE art); if none have art yet
    /// the full movie list is used so the banner still shows a real item.
    fn showcase_items(&self) -> Vec<LibraryItem> {
        let items = match &self.library {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let cands = library::showcase_candidates(items);
        let with_art: Vec<LibraryItem> = cands
            .iter()
            .filter(|i| self.item_has_art(&i.path))
            .map(|i| (**i).clone())
            .collect();
        // Prefer items with art; but if fewer than two have art the banner would
        // never rotate (the owner asked for a rotating showcase), so fall back to
        // the full real movie list.
        if with_art.len() >= 2 {
            with_art
        } else {
            cands.iter().map(|i| (**i).clone()).collect()
        }
    }

    /// One-shot startup poster fill for LIBRARY items: a titled local/stream row
    /// with no art is looked up on TMDB by title and its w342 poster downloaded
    /// into the on-disk store (no hub.db write). The resolved path -> URL map
    /// lets the Library tiles render it via `art::poster_for_url`. Junk names
    /// ("Untitled file" / "Video stream") keep the honest "no poster yet" tile.
    fn ensure_library_posters(&mut self, cx: &mut Context<Self>) {
        if self.library_posters_started {
            return;
        }
        self.library_posters_started = true;
        if !self.tmdb_key_set() {
            return;
        }
        let key = self
            .settings_map
            .as_ref()
            .ok()
            .and_then(|m| m.get("tmdb_api_key"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if key.is_empty() {
            return;
        }
        let dir = match paths::default_db_path().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            Some(d) => d,
            None => return,
        };
        let items: Vec<(String, String)> = match &self.library {
            Ok(v) => v
                .iter()
                .filter(|i| !self.item_has_art(&i.path) && library_poster_searchable(&i.title))
                .take(LIBRARY_POSTER_FILL_MAX)
                .map(|i| (i.path.clone(), i.title.clone()))
                .collect(),
            Err(_) => Vec::new(),
        };
        if items.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let fetched = cx.background_spawn(async move {
                let mut out: Vec<(String, String)> = Vec::new();
                let mut pf: Vec<poster_store::PrefetchItem> = Vec::new();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                for (path, title) in items {
                    let u = posters::tmdb_poster_url_for_title(&title, &key)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    if u.is_empty() {
                        continue;
                    }
                    if let Some(k) = poster_store::key_from_url(&u) {
                        if seen.insert(k.clone()) {
                            pf.push(poster_store::PrefetchItem {
                                key: k,
                                kind: poster_store::ArtKind::Poster,
                                url: u.clone(),
                            });
                        }
                    }
                    out.push((path, u));
                }
                if !pf.is_empty() {
                    if let Ok(idx) = poster_store::ArtIndex::open(
                        &poster_store::index_db_path(&dir),
                        &poster_store::posters_root(&dir),
                    ) {
                        let _ = poster_store::prefetch(
                            &idx,
                            &pf,
                            poster_store::DEFAULT_WORKERS,
                            poster_store::now(),
                        );
                    }
                }
                out
            });
            let pairs = fetched.await;
            let _ = this.update(cx, |view, cx| {
                for (p, u) in pairs {
                    if !u.is_empty() {
                        view.library_poster_urls.insert(p, u);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Item 3: start the 8 s Library showcase auto-rotate (generation-guarded so
    /// leaving Library stops the loop). Called on entering the Library route.
    fn ensure_showcase_timer(&mut self, cx: &mut Context<Self>) {
        if self.showcase_timer_started {
            return;
        }
        self.showcase_timer_started = true;
        self.showcase_gen = self.showcase_gen.wrapping_add(1);
        let gen_id = self.showcase_gen;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(SHOWCASE_INTERVAL_SECS))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.showcase_tick(gen_id, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One auto-rotate tick: advance the showcase, stop if the route changed.
    fn showcase_tick(&mut self, gen_id: u64, cx: &mut Context<Self>) -> bool {
        if gen_id != self.showcase_gen {
            return false;
        }
        if self.page != "library" {
            self.showcase_timer_started = false;
            return false;
        }
        self.showcase.next();
        cx.notify();
        true
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.load();
        cx.notify();
    }

    /// Typing in the top-strip search field: plain characters append,
    /// Backspace deletes, Escape clears. Each change re-queries
    /// `db::list_library_page` against the real hub.db.
    fn on_search_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let mut changed = false;
        match ks.key.as_str() {
            "backspace" => changed = self.search.pop().is_some(),
            "escape" => {
                if !self.search.is_empty() {
                    self.search.clear();
                    changed = true;
                }
            }
            "enter" | "tab" | "up" | "down" | "left" | "right" | "home" | "end" | "delete" => {}
            "space" => {
                if !ks.modifiers.control && !ks.modifiers.alt && self.search.chars().count() < 64 {
                    self.search.push(' ');
                    changed = true;
                }
            }
            _ => {
                if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                    let typed = ks.key_char.as_deref().or_else(|| {
                        if ks.key.chars().count() == 1 {
                            Some(ks.key.as_str())
                        } else {
                            None
                        }
                    });
                    if let Some(s) = typed {
                        if self.search.chars().count() < 64 && !s.chars().any(|c| c.is_control()) {
                            self.search.push_str(s);
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            self.reload(cx);
        }
    }

    /// Slim icon-only rail: active icon sits in a gold square.
    fn render_rail(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut rail = div()
            .flex()
            .flex_col()
            .items_center()
            .w(px(theme::RAIL_W))
            .h(relative(1.))
            .py(px(14.))
            .gap(px(6.))
            .bg(t.surface2)
            .border_r_1()
            .border_color(t.border)
            .child(
                div()
                    .w(px(36.))
                    .h(px(36.))
                    .mb(px(8.))
                    .rounded(px(12.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(t.accent_soft)
                    .text_color(t.accent)
                    .text_size(px(16.))
                    .font_weight(FontWeight::BOLD)
                    .child("G"),
            );
        for (i, item) in NAV.iter().enumerate() {
            let id = item.id;
            let active = self.page == id;
            rail = rail.child(
                div()
                    .id(("nav", i))
                    .w(px(40.))
                    .h(px(40.))
                    .rounded(px(12.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(18.))
                    .when(active, |d| {
                        d.bg(t.accent)
                            .text_color(t.on_accent)
                            .hover(|s| s.bg(t.accent_hover))
                    })
                    .when(!active, |d| {
                        d.text_color(t.text_dim).hover(|s| s.bg(t.hover_bg).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.goto_page(id, cx);
                        this.discover_hover = None;
                        this.discover_note = None;
                        this.settings_note = None;
                        this.home_hover = None;
                        // A1-03: a source-page note must not survive rail nav.
                        this.source_note = None;
                        this.player_idle.pointer_over_bar();
                        if id == "home" {
                            this.sys = system::system_snapshot();
                            // Rebuild the Home scroll element with a fresh id so
                            // it opens at offset 0 (a stale restored offset used
                            // to clip the hero); restart the hero slideshow.
                            this.home_epoch = this.home_epoch.wrapping_add(1);
                            this.continue_page = 0;
                            this.watchlist_page = 0;
                            this.ensure_hero_timer(cx);
                        } else {
                            // Leaving Home stops the 6 s slideshow loop.
                            this.hero_gen = this.hero_gen.wrapping_add(1);
                            this.hero_timer_started = false;
                        }
                        if id == "downloads" {
                            this.ensure_downloads(cx);
                        }
                        cx.notify();
                    }))
                    .child(item.icon),
            );
        }
        rail.into_any_element()
    }

    /// Page top strip: `GALA HUB / <TAB>` tag on the left, the working search
    /// field on the right (click to focus, type to filter via
    /// `db::list_library_page`, Esc clears).
    fn render_top_strip(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let active_label = if self.page == "player" {
            "Now Playing"
        } else {
            NAV
                .iter()
                .find(|n| n.id == self.page)
                .map(|n| n.label)
                .or_else(|| sources_ui::source_tag(self.page))
                .or_else(|| match self.page {
                    "rss" => Some("Watchlist RSS"),
                    "sources" => Some("Sources"),
                    _ => None,
                })
                .unwrap_or("")
        };
        let focused = self.search_focus.is_focused(window);
        let empty = self.search.is_empty();
        let shown = if empty { "Search your library…".to_string() } else { self.search.clone() };
        let text_color = if empty { t.text_faint } else { t.text };
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(54.))
            .px(px(22.))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(div().text_color(t.accent).child(TAG_ROOT))
                    .child(div().text_color(t.text_faint).child("/"))
                    .child(div().text_color(t.text_dim).child(active_label.to_uppercase())),
            )
            .child(
                div()
                    .id("search-field")
                    .track_focus(&self.search_focus)
                    .flex()
                    .flex_row()
                    .items_center()
                    .w(px(300.))
                    .h(px(32.))
                    .px(px(12.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.input_bg)
                    .border_1()
                    .border_color(if focused { t.accent } else { t.input_border })
                    .text_size(px(theme::TEXT_UI))
                    .text_color(text_color)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.focus(&this.search_focus, cx);
                        cx.notify();
                    }))
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        this.on_search_key(ev, cx);
                    }))
                    .child(shown)
                    .when(focused && !empty, |d| d.child(div().text_color(t.accent).child("▏"))),
            )
            .into_any_element()
    }

    /// The floating "Now playing" mini pill (items 8/9). On any route OTHER than
    /// the player view, an active playback collapses to this pill (the full
    /// video child is hidden). Clicking it returns to the player view. With no
    /// active playback, or while on the player route, it renders `None`.
    fn render_player_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = self.theme.clone();
        // Item 9: the full video (with its control bar) is the player route; the
        // pill only appears on every other route while something is playing.
        if self.player_location.location() != PlayerLocation::MiniPill {
            return None;
        }
        let st = self.player_state.clone();
        let title = match &st {
            Some(s) if !s.path.is_empty() => player_bar::media_title(&s.path),
            _ => "Playing".to_string(),
        };
        let pos = st.as_ref().map(|s| s.position).unwrap_or(f64::NAN);
        let dur = st.as_ref().map(|s| s.duration).unwrap_or(f64::NAN);
        let paused = st.as_ref().map(|s| s.paused).unwrap_or(false);

        let sk = player_bar::SKIP_SECS;

        // A round icon button in the pill (each has a real handler).
        let icon_btn = |id: (&'static str, usize), glyph: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(30.))
                .h(px(30.))
                .rounded(px(15.))
                .bg(t.bg3)
                .border_1()
                .border_color(t.border_strong)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(t.text)
                .cursor_pointer()
                .hover(|s| s.bg(t.bg4).text_color(t.accent))
                .child(glyph)
        };

        let pill = div()
            .id("player-pill")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .px(px(14.))
            .py(px(8.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border_strong)
            .text_size(px(theme::TEXT_UI))
            .text_color(t.text)
            .cursor_pointer()
            .hover(|s| s.border_color(t.accent))
            // Clicking the pill returns to the player view with the full video.
            .on_click(cx.listener(|this, _, _, cx| {
                this.goto_page("player", cx);
                this.player_mouse_idle = 0.0;
                cx.notify();
            }))
            .child(div().text_color(t.accent).child("▶"))
            .child(
                div()
                    .max_w(px(200.))
                    .overflow_hidden()
                    .text_color(t.text)
                    .child(title),
            )
            // Skip back 10 s
            .child(
                icon_btn(("pb-back", 0), "◀◀")
                    .on_click(cx.listener(move |this, _, _, cx| this.player_seek(-sk, cx))),
            )
            // Play/pause
            .child(
                icon_btn(("pb-toggle", 1), if paused { "▶" } else { "▮▮" })
                    .on_click(cx.listener(|this, _, _, cx| this.player_toggle_pause(cx))),
            )
            // Skip forward 10 s
            .child(
                icon_btn(("pb-fwd", 2), "▶▶")
                    .on_click(cx.listener(move |this, _, _, cx| this.player_seek(sk, cx))),
            )
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .child(format!(
                        "{} / {}",
                        player_bar::elapsed_label(pos),
                        player_bar::fmt_time(dur)
                    )),
            )
            // Fullscreen (wired to the real window) + return-to-player hint.
            .child(icon_btn(("pb-full", 5), "⛶").on_click(cx.listener(|this, _, window, cx| {
                this.player_view.toggle_fullscreen();
                this.goto_page("player", cx);
                window.toggle_fullscreen();
                cx.notify();
            })))
            .child(
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.accent)
                    .child("⤢ Player"),
            );

        Some(pill.into_any_element())
    }

    /// Spawn (or reuse) the mpv session for `path`, then load it. The pill and
    /// the child window only appear once mpv itself reports playback, and a
    /// missing `mpv.exe` sets an honest note and keeps the bar hidden — nothing
    /// is ever faked. `history_upsert` runs when playback actually starts (the
    /// first active poll), through the U7 write gate.
    fn play_path(&mut self, path: String, cx: &mut Context<Self>) {
        self.play_path_with_headers(path, None, None, cx);
    }

    /// [`Self::play_path`] with optional resolver `http-header-fields`
    /// (`Referer: …,User-Agent: …`) set on mpv before the load, and cleared
    /// when `headers` is `None` so a later local file never inherits them.
    fn play_path_with_headers(
        &mut self,
        path: String,
        headers: Option<String>,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // Item 7: collapse a duplicate load of the SAME target (a double-click
        // that would otherwise start a second playback on top of the first).
        if self.player_gate.request(&path) == Decision::IgnoreDuplicate {
            return;
        }
        self.player_label = label;
        // The recommender's idle clock: a playback request counts as activity.
        self.rec_last_active = writes::now_unix();
        let exe = player_bar::mpv_exe_path();
        if !exe.is_file() {
            if let Some(mut s) = self.player.take() {
                s.quit();
            }
            self.player_ctl = None;
            self.player_state = None;
            self.player_playing = false;
            self.video_active = false;
            self.player_gate.on_stopped();
            if let VideoHost::Ready(h) = &self.video_host {
                h.hide();
            }
            self.player_note = Some(player_bar::missing_mpv_note(&exe.display().to_string()));
            cx.notify();
            return;
        }
        // The MP2 child window's numeric HWND (player_args wraps it as --wid=<n>).
        let wid = match &self.video_host {
            VideoHost::Ready(h) => h.hwnd().to_string(),
            _ => String::new(),
        };
        let prefs = MediaPrefs::default();
        let mut session = match self.player.take() {
            Some(s) => {
                self.player_ctl = None;
                s
            }
            None => match PlayerSession::spawn(&exe, &wid, &prefs) {
                Ok(s) => s,
                Err(e) => {
                    self.player_ctl = None;
                    self.player_state = None;
                    self.player_playing = false;
                    self.video_active = false;
                    self.player_gate.on_stopped();
                    self.player_note = Some(format!("mpv: {e}"));
                    cx.notify();
                    return;
                }
            },
        };
        // A second IPC client drives the properties the session's own private
        // client cannot (speed/mute/sub-visibility/panscan/aspect). mpv's
        // Windows named pipe accepts multiple concurrent clients (verified).
        self.player_ctl = MpvCtl::connect(session.pipe()).ok();
        let hdr = headers.as_deref().filter(|h| !h.trim().is_empty());
        if let Some(l) = self.player_label.clone() {
            let _ = session.set_media_title(&l);
        }
        if let Err(e) = session.load_with_headers(&path, hdr) {
            self.player_note = Some(format!("load failed: {e}"));
            self.player = Some(session);
            self.player_gate.on_stopped();
            cx.notify();
            return;
        }
        self.player = Some(session);
        self.player_state = None;
        self.player_playing = false; // confirmed by the poll tick, never assumed
        // Show the embedded video child now: a slow resolver HLS can take well
        // over a minute to report its first frame, and a live stream may never
        // report `duration`; waiting on the poll left the picture hidden while
        // mpv already played audio (the audio-only bug).
        self.video_active = true;
        self.player_history_written = false;
        self.player_idle_ticks = 0;
        self.player_idle.pointer_over_bar();
        self.player_mouse_idle = 0.0;
        self.player_note = None;
        // Item 9: a playback opens the player view; remember where to return.
        if self.page != "player" {
            self.player_return_page = self.page;
        }
        self.page = "player";
        self.player_location.set_playing(true);
        self.player_location.on_route_change(true);
        // Apply the current prefs to the fresh session (mpv starts at defaults).
        self.player_apply_prefs();
        self.ensure_player_tick(cx);
        cx.notify();
    }

    /// One entry point for a card's ▶ click on Library/Home: play a direct
    /// target (a media URL or an existing local file) as-is; otherwise resolve
    /// the title through Cinejoy → Movy → NEPU. Previously those buttons called
    /// `play_path` with a pseudo-path like `nepu:1574163`, so mpv was handed an
    /// unplayable string, failed silently and the child window never showed.
    fn play_target(&mut self, window: &mut Window, path: &str, title: &str, cx: &mut Context<Self>) {
        if is_direct_target(path, std::path::Path::new(path).is_file()) {
            self.play_path(path.to_string(), cx);
            return;
        }
        let q = titles::search_query(title);
        if q.is_empty() || q == titles::UNTITLED_FILE || q == titles::VIDEO_STREAM {
            self.set_resolver_note(format!(
                "Play “{title}”: no usable title to resolve — nothing was played."
            ));
            cx.notify();
            return;
        }
        self.resolve_and_play(window, &q, None, None, &q, cx);
    }

    // ══════════════════════════════════════════════════════════════════════════
    // W2-D: the real source resolver (Cinejoy → Movy → NEPU) over the WebView2 host
    // ══════════════════════════════════════════════════════════════════════════

    /// The shared honest note target: a resolve note is shown on both the source
    /// pages (`source_note`) and the Discover wall (`discover_note`).
    fn set_resolver_note(&mut self, note: String) {
        self.discover_note = Some(note.clone());
        self.source_note = Some(note);
    }

    /// One-time startup pre-warm: build the shared resolver hosts on the first
    /// render so the shared Chromium process is spawned and its startup cost is
    /// paid in the background, instead of on the user's first NEPU catalog click.
    /// [`WebviewHost::build`] is non-blocking (it spawns a CDP worker that
    /// connects and spawns the browser off the UI thread), so this never stalls a
    /// frame. Idempotent; a failure is silent here — the first real use surfaces
    /// the honest error.
    fn prewarm_resolver(&mut self, window: &mut Window) {
        if self.resolver_prewarm_attempted {
            return;
        }
        self.resolver_prewarm_attempted = true;
        if let Err(e) = self.ensure_resolver_hosts(window) {
            eprintln!("[resolver] prewarm skipped: {e}");
        }
    }

    /// Build the hidden WebView2 resolver hosts once, on the GPUI main thread
    /// (their `!Send` `wry::WebView`s must be created here — same constraint as the
    /// mpv child window), and wrap them in a [`ResolverPump`] drained by
    /// [`Self::ensure_resolver_pump_tick`]. Reused (still hidden) on later resolves.
    fn ensure_resolver_hosts(&mut self, window: &mut Window) -> Result<(), String> {
        if self.resolver_pump.is_some() {
            return Ok(());
        }
        let hwnd = native_window_id(window)?;
        let size = window.viewport_size();
        let scale = window.scale_factor();
        // Same physical-px rule as the mpv video rect above: `content_rect`
        // expects the client size in PHYSICAL pixels.
        let rect = webview::content_rect(
            size.width.as_f32() * scale,
            size.height.as_f32() * scale,
            scale,
        );
        // Build each resolver host with its own inbox. The inbox only collects a
        // page's *own* `window.ipc` chatter; the eval reply path is the WebView2
        // `evaluate_script_with_callback` handler, not IPC. `about:blank` is only
        // the initial page — the resolvers navigate their host themselves.
        //
        // Two things the Tauri resolver did that a plain hidden child host lacks:
        //  * the source's **initialization script** (`nepu::INIT_JS` /
        //    `movy::INIT_JS`) defines `__nepuReady`/`__nepuBrowse`/`__movyReady`
        //    and the capture state machine, injected at document start in every
        //    frame so it survives the post-challenge navigation;
        //  * the host must be **visible** to a compositor: WebView2 suspends
        //    rendering for a hidden view and Cloudflare's managed challenge never
        //    clears. So the resolver hosts live in a visible popup window parked
        //    off-screen at (-32000,-32000) (see `WebviewHost::build_offscreen`).
        let _ = (hwnd, rect);
        let build = |name: &str, init: &str| -> Result<(Rc<WebviewHost>, IpcInbox), String> {
            let inbox = IpcInbox::new();
            let opts = WebviewOpts {
                user_agent: Some(RESOLVER_USER_AGENT.to_string()),
                init_script: Some(init.to_string()),
                ipc: Some(Box::new(inbox.handler())),
                ..Default::default()
            };
            let host = WebviewHost::build_offscreen("about:blank", opts)
                .map_err(|e| format!("{name} webview host: {e}"))?;
            Ok((Rc::new(host), inbox))
        };
        let (nepu, nepu_inbox) = build("nepu", galahub_core::nepu::INIT_JS)?;
        let (nepu_anime, nepu_anime_inbox) = build("nepu-anime", galahub_core::nepu::INIT_JS)?;
        let (movy_seed, movy_seed_inbox) = build("movy-seed", galahub_core::movy::INIT_JS)?;
        let (movy_lane, movy_lane_inbox) = build("movy-lane", galahub_core::movy::INIT_JS)?;
        self.resolver_pump = Some(ResolverPump::new(
            nepu,
            nepu_anime,
            movy_seed,
            movy_lane,
            nepu_inbox,
            nepu_anime_inbox,
            movy_seed_inbox,
            movy_lane_inbox,
        ));
        Ok(())
    }

    /// Start the resolver pump timer once: a ~30 ms loop that drains the pump's
    /// request queue on the main thread while a resolve is in flight, then stops
    /// itself when the resolve finishes (see [`Self::resolver_pump_tick`]).
    fn ensure_resolver_pump_tick(&mut self, cx: &mut Context<Self>) {
        if self.resolver_pump_tick_started {
            return;
        }
        self.resolver_pump_tick_started = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(30))
                    .await;
                let keep = this
                    .update(cx, |view, _cx| view.resolver_pump_tick())
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One pump drain on the main thread. Issues any queued eval/navigate
    /// requests (**never blocking**) and returns whether the loop should keep
    /// running: it does while a resolve is in flight, and clears
    /// `resolver_pump_tick_started` when it stops so the next resolve re-arms it.
    fn resolver_pump_tick(&mut self) -> bool {
        if let Some(pump) = &self.resolver_pump {
            pump.drain();
        }
        // Keep pumping while ANY resolver work is in flight: the primary NEPU
        // host is shared by resolves + the Discover catalog (resolver_gate), and
        // the Anime catalog has its own gate + host (anime_catalog_gate). Either
        // gate being live means a browse/resolve still needs its evals pumped.
        if self.resolver_gate.is_running()
            || self.anime_catalog_gate.is_running()
            || self.home_popular_gate_running()
        {
            true
        } else {
            self.resolver_pump_tick_started = false;
            false
        }
    }

    /// Resolve a non-direct item through Cinejoy → Movy → NEPU and play the
    /// winner, or set the honest failure note listing every source's real error.
    ///
    /// **Non-blocking (A2-01/A2-02):** the resolve runs on `cx.background_spawn`
    /// over [`crate::resolver_host::PageBridge`]s (which are `Send`); each page
    /// eval is queued to the main-thread [`ResolverPump`] and pumped by
    /// [`Self::ensure_resolver_pump_tick`], so the UI thread keeps repainting and
    /// answering input throughout. The "resolving…" note is shown at once, and a
    /// second click while a resolve is running is ignored. `id` is a TMDB/IMDb id
    /// when known (Movy needs a numeric TMDB id); `episode` switches to a series
    /// resolve.
    pub fn resolve_and_play(
        &mut self,
        window: &mut Window,
        query: &str,
        id: Option<&str>,
        episode: Option<(u32, u32)>,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        self.start_resolve(window, query, id, episode, title, ResolveMode::Play, cx);
    }

    /// Resolve a non-direct item through Cinejoy → Movy → NEPU and **queue the
    /// winner as a real background download** (never play it) — the poster ⤓
    /// overlay. The honest per-source failure list is shown if nothing resolves.
    pub fn resolve_and_download(
        &mut self,
        window: &mut Window,
        query: &str,
        id: Option<&str>,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        self.start_resolve(window, query, id, None, title, ResolveMode::Download, cx);
    }

    /// The shared resolve driver for both ▶ (play the winner) and ⤓ (queue the
    /// winner as a download). `mode` decides what [`Self::resolve_finished`] does.
    fn start_resolve(
        &mut self,
        window: &mut Window,
        query: &str,
        id: Option<&str>,
        episode: Option<(u32, u32)>,
        title: &str,
        mode: ResolveMode,
        cx: &mut Context<Self>,
    ) {
        self.resolve_mode = mode;
        let q = query.trim().to_string();
        if q.is_empty() {
            self.set_resolver_note(format!(
                "Resolve “{title}”: no title/query available — nothing was resolved."
            ));
            cx.notify();
            return;
        }
        if !self.resolver_gate.begin() {
            // A resolve is already in flight: a second click must not start a
            // duplicate resolve.
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.set_resolver_note(format!("Resolve unavailable — {e}"));
            cx.notify();
            return;
        }
        let (nepu, movy_seed, movy_lane) = match &self.resolver_pump {
            Some(pump) => (
                pump.bridge(HostId::Nepu),
                pump.bridge(HostId::MovySeed),
                pump.bridge(HostId::MovyLane),
            ),
            None => {
                self.resolver_gate.finish();
                self.set_resolver_note(
                    "Resolve: the webview hosts were not available — nothing was resolved.".to_string(),
                );
                cx.notify();
                return;
            }
        };
        self.set_resolver_note(match mode {
            ResolveMode::Play => format!("{} [{}]", resolving_note(&q), resolve_route(episode)),
            ResolveMode::Download => {
                format!("Resolving “{q}” to download via Cinejoy → Movy → NEPU…")
            }
        });
        cx.notify();

        // The bridges are `Send`; the `!Send` hosts stay on the main thread in the
        // pump. The service is built *inside* the background task so only the
        // bridges and plain data cross the thread boundary.
        let title = title.to_string();
        let id = id.map(|s| s.to_string());
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(nepu));
                svc.movy_seed_host = Some(Box::new(movy_seed));
                svc.movy_lane_host = Some(Box::new(movy_lane));
                svc.speeds = Some(Box::new(resolver_host::HubDbSpeeds::new()));
                // Movy is keyed by a numeric TMDB id. Library rows only carry
                // `nepu:<id>`, so look the title up on TMDB (the `tmdb_api_key`
                // already in hub.db settings) when the caller has no id.
                let tmdb = match &id {
                    Some(x) => Some(x.clone()),
                    None => tmdb_id_for(&q),
                };
                match episode {
                    Some((s, e)) => svc.resolve_episode_with_id(&q, s, e, tmdb.as_deref()),
                    None => svc.resolve_movie(&q, tmdb.as_deref()),
                }
            });
            let outcome = work.await;
            let _ = this.update(cx, |view, cx| view.resolve_finished(outcome, &title, cx));
        })
        .detach();
    }

    /// Completion of a background resolve (main thread): clears the resolve gate,
    /// then plays the winner or shows the honest failure note listing every
    /// source's real error.
    fn resolve_finished(&mut self, outcome: ResolveOutcome, title: &str, cx: &mut Context<Self>) {
        self.resolver_gate.finish();
        match self.resolve_mode {
            ResolveMode::Play => match outcome {
                ResolveOutcome::Playable { url, headers, source, quality, resolved_from } => {
                    let note = playable_note(title, &source, quality, &resolved_from, &headers);
                    // Operational log (stderr, same as [video-probe]): the resolve
                    // outcome is otherwise only visible as a transient note.
                    eprintln!("[resolve] PLAYABLE {title}: {note}");
                    self.set_resolver_note(note);
                    self.play_path_with_headers(url, Some(headers), Some(title.to_string()), cx);
                }
                ResolveOutcome::Failed { attempts } => {
                    let note = failed_note(title, &attempts);
                    eprintln!("[resolve] FAILED {title}: {note}");
                    self.set_resolver_note(note);
                }
            },
            ResolveMode::Download => match outcome {
                ResolveOutcome::Playable { url, source, quality, .. } => {
                    // Never play a download: enqueue the resolved stream through the
                    // real download queue (yt-dlp), exactly like a URL entry.
                    self.ensure_downloads(cx);
                    let note = match &self.downloads {
                        DownloadsState::Ready(svc) => {
                            let mut job = ResolvedJob::url(url.clone());
                            job.title = Some(title.to_string());
                            job.quality = Some(quality.as_str().to_string());
                            match svc.enqueue_resolved(job) {
                                Ok(_) => format!("Queued download for {title}."),
                                Err(e) => format!("“{title}”: {e}"),
                            }
                        }
                        DownloadsState::Unavailable(e) => format!("“{title}”: {e}"),
                        DownloadsState::Idle => {
                            format!("“{title}”: downloads are not available right now.")
                        }
                    };
                    eprintln!("[resolve] QUEUED download {title}: {url} via {source} ({quality})");
                    self.set_resolver_note(note);
                }
                ResolveOutcome::Failed { attempts } => {
                    let note = failed_note(title, &attempts);
                    eprintln!("[resolve] FAILED download {title}: {note}");
                    self.set_resolver_note(note);
                }
            },
        }
        cx.notify();
    }

    // ══════════════════════════════════════════════════════════════════════════
    // NEPU catalog browsing for the TV / Anime tabs + the Discover hub
    // ══════════════════════════════════════════════════════════════════════════

    /// The catalog state vectors are keyed by a slot. The three fixed
    /// [`CatalogTab`]s map onto `Tv` / `Anime` / `Movie`; the Discover hub's
    /// filtered browse uses its own `Discover` slot (its URL depends on the
    /// chosen tab + filters, not a fixed section).
    fn slot_state(&self, slot: CatSlot) -> &CatalogState {
        match slot {
            CatSlot::Tv => &self.tv_catalog,
            CatSlot::Anime => &self.anime_catalog,
            CatSlot::Movie => &self.discover_catalog,
            CatSlot::Discover => &self.discover_filters_catalog,
            CatSlot::Search => &self.catalog_search,
        }
    }

    fn set_slot_state(&mut self, slot: CatSlot, state: CatalogState) {
        match slot {
            CatSlot::Tv => self.tv_catalog = state,
            CatSlot::Anime => self.anime_catalog = state,
            CatSlot::Movie => self.discover_catalog = state,
            CatSlot::Discover => self.discover_filters_catalog = state,
            CatSlot::Search => self.catalog_search = state,
        }
    }

    /// The catalog browse state for a tab.
    fn catalog_state(&self, tab: CatalogTab) -> &CatalogState {
        self.slot_state(CatSlot::from(tab))
    }

    /// The resolver page host a catalog browse for `tab` uses. The Anime tab has
    /// its own dedicated NEPU page host ([`HostId::NepuAnime`]) so it loads in
    /// parallel with the Discover catalog (whose browsers/resolves share
    /// [`HostId::Nepu`]); every other tab shares the primary NEPU host.
    fn catalog_host(tab: CatalogTab) -> HostId {
        match tab {
            CatalogTab::Anime => HostId::NepuAnime,
            _ => HostId::Nepu,
        }
    }

    /// The gate guarding the host [`Self::catalog_host`] returns. The Anime tab's
    /// gate is independent, so the two catalog tabs never block each other;
    /// `Nepu`'s gate is shared with the resolve paths that use the same page.
    fn catalog_gate(&mut self, tab: CatalogTab) -> &mut ResolveGate {
        match tab {
            CatalogTab::Anime => &mut self.anime_catalog_gate,
            _ => &mut self.resolver_gate,
        }
    }

    /// The view mode (library rows vs NEPU catalog) for a tab.
    #[allow(dead_code)] // retained for the retired TV tab surface
    fn catalog_view(&self, tab: CatalogTab) -> CatalogView {
        match tab {
            CatalogTab::Tv => self.tv_view,
            CatalogTab::Anime => self.anime_view,
            CatalogTab::Movie => self.discover_view,
        }
    }

    fn set_catalog_state(&mut self, tab: CatalogTab, state: CatalogState) {
        match tab {
            CatalogTab::Tv => self.tv_catalog = state,
            CatalogTab::Anime => self.anime_catalog = state,
            CatalogTab::Movie => self.discover_catalog = state,
        }
    }

    fn set_catalog_view(&mut self, tab: CatalogTab, view: CatalogView) {
        match tab {
            CatalogTab::Tv => self.tv_view = view,
            CatalogTab::Anime => self.anime_view = view,
            CatalogTab::Movie => self.discover_view = view,
        }
    }

    /// The honest per-tab catalog note (a failed "Load more", …).
    fn catalog_note(&self, tab: CatalogTab) -> Option<String> {
        match tab {
            CatalogTab::Tv => self.tv_catalog_note.clone(),
            CatalogTab::Anime => self.anime_catalog_note.clone(),
            CatalogTab::Movie => self.discover_catalog_note.clone(),
        }
    }

    fn set_catalog_note(&mut self, tab: CatalogTab, note: Option<String>) {
        match tab {
            CatalogTab::Tv => self.tv_catalog_note = note,
            CatalogTab::Anime => self.anime_catalog_note = note,
            CatalogTab::Movie => self.discover_catalog_note = note,
        }
    }

    /// Allocate the next catalog request id (stale-response guard).
    fn next_catalog_req(&mut self) -> u64 {
        self.catalog_seq = self.catalog_seq.wrapping_add(1);
        self.catalog_seq
    }

    /// Load the live NEPU catalog for a TV/Anime tab through the off-screen
    /// WebView2 host. Non-blocking: the browse runs on `cx.background_spawn`
    /// over a [`resolver_host::PageBridge`], pumped by the same ~30 ms timer the
    /// movie resolver uses. The tab's own [`ResolveGate`] (see
    /// [`Self::catalog_gate`]) keeps the pump alive until the browse finishes
    /// (and stops a duplicate click); the Anime tab uses a dedicated host + gate
    /// so it never waits for a Discover browse/resolve.
    fn load_catalog(&mut self, tab: CatalogTab, window: &mut Window, cx: &mut Context<Self>) {
        if !self.catalog_gate(tab).begin() {
            self.set_resolver_note(
                "NEPU catalog: a resolve/browse is already running — wait for it to finish.".to_string(),
            );
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.catalog_gate(tab).finish();
            self.set_catalog_state(tab, CatalogState::Error(format!("resolver host unavailable — {e}")));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(Self::catalog_host(tab)),
            None => {
                self.catalog_gate(tab).finish();
                self.set_catalog_state(
                    tab,
                    CatalogState::Error("the webview hosts were not available".to_string()),
                );
                cx.notify();
                return;
            }
        };
        let url = if tab == CatalogTab::Anime {
            galahub_core::nepu::filter_url(
                tab.base_url(),
                self.anime_audio.category(self.anime_chip),
                "",
                "",
            )
            .unwrap_or_else(|_| tab.base_url().to_string())
        } else {
            tab.base_url().to_string()
        };
        let req = self.next_catalog_req();
        self.set_catalog_note(tab, None);
        self.set_catalog_state(tab, CatalogState::Loading { req });
        self.set_resolver_note(format!("Loading NEPU catalog ({})…", catalog::short_source(&url)));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_browse(&url)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_finished(tab, req, res, cx));
        })
        .detach();
    }

    /// Completion of a background catalog browse (main thread): store the real
    /// cards (+ the `next_page` link), then start the poster fill. A browse
    /// error is surfaced verbatim. A response whose `req` no longer matches the
    /// tab's live state is stale (a newer browse superseded it) and is dropped.
    fn catalog_finished(
        &mut self,
        tab: CatalogTab,
        req: u64,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.catalog_gate(tab).finish();
        if self.catalog_state(tab).req() != req {
            eprintln!("[catalog] {} stale response (req {req}) dropped", tab.label());
            cx.notify();
            return;
        }
        match res {
            Ok(page) => {
                let p = catalog::page_from(&page, req);
                let next = if p.next_page.is_empty() { "none".to_string() } else { p.next_page.clone() };
                eprintln!(
                    "[catalog] {} {} -> {} row(s) from {} (next: {})",
                    tab.label(),
                    tab.base_url(),
                    p.cards.len(),
                    page.url,
                    next
                );
                self.set_catalog_state(tab, CatalogState::Loaded(p.clone()));
                let status = catalog::status_line(self.catalog_state(tab), tab);
                self.set_resolver_note(status);
                self.spawn_catalog_posters(CatSlot::from(tab), req, p.cards, cx);
            }
            Err(e) => {
                eprintln!("[catalog] {} FAILED: {e}", tab.label());
                self.set_catalog_state(tab, CatalogState::Error(e.clone()));
                let status = catalog::status_line(&CatalogState::Error(e), tab);
                self.set_resolver_note(status);
            }
        }
        cx.notify();
    }

    /// Resolve + download poster art for a set of catalog cards off the UI
    /// thread. Each card uses its explicit TMDB poster URL when the site
    /// published one, else the title is looked up on TMDB (`tmdb_api_key` in
    /// hub.db, read-only). The images are then prefetched into the on-disk
    /// store. Nothing is fabricated: a card with no resolved URL keeps the
    /// honest gradient tile. Results come back as (href, poster_url) pairs so a
    /// reload/append between start and finish cannot mis-map them.
    fn spawn_catalog_posters(
        &mut self,
        slot: CatSlot,
        req: u64,
        cards: Vec<catalog::CatalogCard>,
        cx: &mut Context<Self>,
    ) {
        if self.catalog_posters_running || cards.is_empty() {
            return;
        }
        let dir = match paths::default_db_path().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            Some(d) => d,
            None => return,
        };
        let tmdb_key = db::open_read_only(&dir.join(paths::DB_FILE))
            .ok()
            .and_then(|c| db::settings_get(&c, "tmdb_api_key").ok().flatten())
            .unwrap_or_default();
        self.catalog_posters_running = true;
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut out: Vec<(String, String)> = Vec::new();
                let mut items: Vec<poster_store::PrefetchItem> = Vec::new();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                for c in &cards {
                    let mut u = c.poster_url.trim().to_string();
                    if u.is_empty() || poster_store::key_from_url(&u).is_none() {
                        u = posters::tmdb_poster_url_for_title(&c.title, &tmdb_key)
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                    }
                    if u.is_empty() {
                        continue;
                    }
                    if let Some(key) = poster_store::key_from_url(&u) {
                        if seen.insert(key.clone()) {
                            items.push(poster_store::PrefetchItem {
                                key,
                                kind: poster_store::ArtKind::Poster,
                                url: u.clone(),
                            });
                        }
                    }
                    out.push((c.href.clone(), u));
                }
                if !items.is_empty() {
                    if let Ok(idx) = poster_store::ArtIndex::open(
                        &poster_store::index_db_path(&dir),
                        &poster_store::posters_root(&dir),
                    ) {
                        let _ = poster_store::prefetch(
                            &idx,
                            &items,
                            poster_store::DEFAULT_WORKERS,
                            poster_store::now(),
                        );
                    }
                }
                out
            });
            let pairs = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_posters_filled(slot, req, pairs, cx));
        })
        .detach();
    }

    /// Main-thread completion of the catalog poster fill: fold the resolved
    /// (href -> url) pairs back into the stored cards and repaint. Dropped when
    /// the tab's browse request id has moved on (a reload/append superseded it).
    fn catalog_posters_filled(
        &mut self,
        slot: CatSlot,
        req: u64,
        pairs: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.catalog_posters_running = false;
        if self.slot_state(slot).req() != req {
            return;
        }
        if let CatalogState::Loaded(mut page) = self.slot_state(slot).clone() {
            for (href, u) in pairs {
                if u.is_empty() {
                    continue;
                }
                if let Some(c) = page.cards.iter_mut().find(|c| c.href == href) {
                    c.poster_url = u;
                }
            }
            self.set_slot_state(slot, CatalogState::Loaded(page));
            cx.notify();
        }
    }

    // ── Wave 2b: the Discover hub — filtered NEPU catalog (5 tabs + filters) ──

    /// The Discover catalog URL for `page` with the current tab + filters, with
    /// the NEPU prefs domain override applied when one is set.
    fn discover_url(&self, page: u32) -> Result<String, String> {
        let u = self.discover_sel.build_url(page)?;
        Ok(apply_nepu_domain(&u, self.nepu_domain_host().as_deref()))
    }

    /// Trigger the first Discover browse once the hub is shown (catalog is the
    /// main thing; it loads on open).
    fn ensure_discover_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.discover_filters_catalog, CatalogState::Idle) {
            self.discover_reload(window, cx);
        }
    }

    // ── Discover HUB tab: STATS + RELEASES (parity with Tauri DiscoverHost) ──

    /// Whether a tracked release (`releases_watchlist`, real hub.db rows) has
    /// `watched = 1` for this `(kind, id)`.
    fn is_release_tracked(&self, kind: &str, id: i64) -> bool {
        self.watchlist
            .as_ref()
            .map(|rows| rows.iter().any(|w| w.kind == kind && w.id == id && w.watched))
            .unwrap_or(false)
    }

    /// Lazily fetch the Hub → RELEASES TMDB feed for the current kind + region.
    /// No TMDB key -> an honest "add a key" note (never sample rows).
    fn ensure_hub_media(&mut self, cx: &mut Context<Self>) {
        if self.hub_media.is_some() || self.hub_media_loading {
            return;
        }
        let key = self
            .settings_map
            .as_ref()
            .ok()
            .and_then(|m| m.get("tmdb_api_key"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if key.is_empty() {
            self.hub_media = Some(Err(settings::TMDB_KEY_MISSING_NOTE.to_string()));
            return;
        }
        let kind = self.hub_release_kind.as_str().to_string();
        let region = self.hub_release_region.clone();
        self.hub_media_loading = true;
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                galahub_core::releases::fetch_tmdb_upcoming(&key, &kind, &region)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| {
                view.hub_media_loading = false;
                if let Ok(items) = &res {
                    view.spawn_hub_posters(items.clone(), cx);
                }
                view.hub_media = Some(res);
                cx.notify();
            });
        })
        .detach();
    }

    /// Switch the RELEASES grid between the Upcoming Movies and On TV feeds.
    fn hub_set_kind(&mut self, kind: ReleaseKind, cx: &mut Context<Self>) {
        if self.hub_release_kind == kind {
            return;
        }
        self.hub_release_kind = kind;
        self.hub_media = None;
        self.hub_note = None;
        self.ensure_hub_media(cx);
        cx.notify();
    }

    /// Prefetch the TMDB posters for the loaded RELEASES rows into the on-disk
    /// art store (no hub.db write), then repaint so real art replaces the
    /// gradient tiles. A row with no poster keeps the honest placeholder.
    fn spawn_hub_posters(&mut self, items: Vec<UpcomingItem>, cx: &mut Context<Self>) {
        let dir = match paths::default_db_path().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            Some(d) => d,
            None => return,
        };
        let mut prefetch = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for it in &items {
            let Some(url) = releases::upcoming_poster_url(it.poster_path.as_deref()) else {
                continue;
            };
            if let Some(key) = poster_store::key_from_url(&url) {
                if seen.insert(key.clone()) {
                    prefetch.push(poster_store::PrefetchItem {
                        key,
                        kind: poster_store::ArtKind::Poster,
                        url,
                    });
                }
            }
        }
        if prefetch.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                if let Ok(idx) = poster_store::ArtIndex::open(
                    &poster_store::index_db_path(&dir),
                    &poster_store::posters_root(&dir),
                ) {
                    let _ = poster_store::prefetch(
                        &idx,
                        &prefetch,
                        poster_store::DEFAULT_WORKERS,
                        poster_store::now(),
                    );
                }
            });
            work.await;
            let _ = this.update(cx, |_view, cx| cx.notify());
        })
        .detach();
    }

    /// Heart / un-heart a RELEASES row through the gated `writes::watchlist_toggle`
    /// (reused from the Calendar path), then reload the real rows from hub.db.
    fn toggle_release_heart(&mut self, item: &UpcomingItem, cx: &mut Context<Self>) {
        let watch_item = db::WatchItem {
            kind: item.kind.clone(),
            id: item.tmdb_id,
            title: item.title.clone(),
            poster_path: item.poster_path.clone(),
            release_date: item.release_date.clone(),
            watched: self.is_release_tracked(&item.kind, item.tmdb_id),
            added_at: 0,
            notify: false,
            notified: false,
        };
        self.toggle_watch(&watch_item, cx);
        self.hub_note = self.discover_note.clone();
        cx.notify();
    }

    /// Run the hearted-release → NEPU check now (the Hub RELEASES "Run now"
    /// button). Reads the real hearted titles + already-surfaced NEPU titles from
    /// hub.db (read-only), runs the searches off the UI thread over the same
    /// off-screen NEPU host the catalog uses, then stores genuine matches through
    /// the gated `release_watch::insert_nepu_releases`.
    fn run_release_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hub_check_running {
            self.hub_note = Some("A NEPU release check is already running — wait for it.".into());
            cx.notify();
            return;
        }
        // Read the real inputs from hub.db (read-only).
        let (hearted, existing) = match paths::default_db_path().and_then(|p| {
            db::open_read_only(&p).map_err(|e| e.to_string())
        }) {
            Ok(conn) => {
                let hearted = galahub_core::release_watch::hearted_titles(&conn)
                    .map(|rows| rows.into_iter().map(|h| (h.title, h.poster_path)).collect::<Vec<_>>())
                    .unwrap_or_default();
                let existing = galahub_core::release_watch::nepu_release_titles(&conn)
                    .unwrap_or_default();
                (hearted, existing)
            }
            Err(e) => {
                self.hub_note = Some(format!("Release check: hub.db unavailable — {e}"));
                cx.notify();
                return;
            }
        };
        if hearted.is_empty() {
            self.hub_note = Some("No hearted releases to check — heart a title above first.".into());
            cx.notify();
            return;
        }
        // Skip titles already surfaced as a nepu-release pick.
        let titles: Vec<String> = hearted.iter().map(|(t, _)| t.clone()).collect();
        let keep = {
            let mut seen: std::collections::HashSet<String> =
                existing.iter().map(|t| galahub_core::release_watch::norm_title(t)).collect();
            titles
                .iter()
                .zip(hearted.iter())
                .filter(|(t, _)| seen.insert(galahub_core::release_watch::norm_title(t)))
                .map(|(_, h)| h.clone())
                .collect::<Vec<_>>()
        };
        if keep.is_empty() {
            self.hub_note = Some(format!(
                "All {} hearted release(s) are already in Picked-for-you — nothing new to check.",
                hearted.len()
            ));
            cx.notify();
            return;
        }
        if !self.resolver_gate.begin() {
            self.hub_note = Some("Release check: a resolve/browse is already running — try again shortly.".into());
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.hub_note = Some(format!("Release check: resolver host unavailable — {e}"));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.hub_note = Some("Release check: the webview host was not available.".into());
                cx.notify();
                return;
            }
        };
        self.hub_check_running = true;
        self.hub_note = Some(format!("Checking NEPU for {} hearted release(s)…", keep.len()));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                check_hearted_core(&mut svc, &keep)
            });
            let report = work.await;
            let _ = this.update(cx, |view, cx| view.release_check_finished(report, cx));
        })
        .detach();
    }

    /// Main-thread completion of the NEPU release check: store genuine matches
    /// (gated), reload the real picks, and show an honest per-outcome summary.
    fn release_check_finished(&mut self, report: ReleaseCheckReport, cx: &mut Context<Self>) {
        self.resolver_gate.finish();
        self.hub_check_running = false;
        let mut parts: Vec<String> = Vec::new();
        if !report.found.is_empty() {
            let gate = writes::WriteGate::from_env();
            let stored = paths::default_db_path().ok().map(|dbp| {
                galahub_core::release_watch::insert_nepu_releases(&dbp, gate, &report.found, writes::now_unix())
            });
            match stored {
                Some(Ok(r)) => {
                    parts.push(format!(
                        "{} newly on NEPU — added to Picked-for-you ({} stored, {} already there)",
                        report.found.len(),
                        r.inserted,
                        r.skipped
                    ));
                    if r.inserted > 0 {
                        self.load();
                    }
                }
                Some(Err(e)) => parts.push(format!("{} found but nothing stored — {e}", report.found.len())),
                None => parts.push(format!("{} found but hub.db path unavailable", report.found.len())),
            }
        }
        if !report.not_found.is_empty() {
            parts.push(format!("{} not on NEPU yet", report.not_found.len()));
        }
        if !report.errors.is_empty() {
            parts.push(format!("error: {}", report.errors[0]));
        }
        self.hub_note = Some(if parts.is_empty() {
            "Release check finished — nothing found.".to_string()
        } else {
            parts.join(" · ")
        });
        cx.notify();
    }

    /// A tab or filter changed (or the first load): (re)load Discover page 1.
    fn discover_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = match self.discover_url(1) {
            Ok(u) => u,
            Err(e) => {
                self.set_slot_state(CatSlot::Discover, CatalogState::Error(e.clone()));
                self.discover_catalog_note = Some(format!("Catalog: {e}"));
                cx.notify();
                return;
            }
        };
        if !self.resolver_gate.begin() {
            self.set_resolver_note(
                "NEPU catalog: a resolve/browse is already running — wait for it to finish.".to_string(),
            );
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.set_slot_state(
                CatSlot::Discover,
                CatalogState::Error(format!("resolver host unavailable — {e}")),
            );
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.set_slot_state(
                    CatSlot::Discover,
                    CatalogState::Error("the webview hosts were not available".to_string()),
                );
                cx.notify();
                return;
            }
        };
        let req = self.next_catalog_req();
        self.discover_catalog_note = None;
        self.set_slot_state(CatSlot::Discover, CatalogState::Loading { req });
        self.set_resolver_note(format!("Loading NEPU catalog ({})…", catalog::short_source(&url)));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_browse(&url)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.discover_finished(req, res, cx));
        })
        .detach();
    }

    /// Completion of a Discover browse (page 1): store the real cards + next-page
    /// link, then start the poster fill. A stale response is dropped.
    fn discover_finished(
        &mut self,
        req: u64,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.resolver_gate.finish();
        if self.slot_state(CatSlot::Discover).req() != req {
            eprintln!("[catalog] Discover stale response (req {req}) dropped");
            cx.notify();
            return;
        }
        match res {
            Ok(page) => {
                let p = catalog::page_from(&page, req);
                let next = if p.next_page.is_empty() { "none".to_string() } else { p.next_page.clone() };
                eprintln!(
                    "[catalog] Discover tab={} -> {} row(s) from {} (next: {})",
                    self.discover_sel.tab_id,
                    p.cards.len(),
                    page.url,
                    next
                );
                self.set_slot_state(CatSlot::Discover, CatalogState::Loaded(p.clone()));
                self.set_resolver_note(self.discover_status());
                self.spawn_catalog_posters(CatSlot::Discover, req, p.cards, cx);
            }
            Err(e) => {
                eprintln!("[catalog] Discover FAILED: {e}");
                self.set_slot_state(CatSlot::Discover, CatalogState::Error(e.clone()));
                self.set_resolver_note(format!("NEPU catalog failed — {e}"));
            }
        }
        cx.notify();
    }

    /// The honest Discover catalog status line (tab-agnostic).
    fn discover_status(&self) -> String {
        let (label, base) = match self.discover_sel.tab() {
            Some(t) => (
                t.label.clone(),
                self.discover_url(1).unwrap_or_else(|_| t.base_url.clone()),
            ),
            None => (self.discover_sel.tab_id.clone(), String::new()),
        };
        catalog::status_line_for(self.slot_state(CatSlot::Discover), &label, &base, "Load catalog")
    }

    /// Fetch the next Discover catalog page ("Load more"), keeping the current
    /// cards visible and carrying the request id.
    fn discover_load_more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = match self.slot_state(CatSlot::Discover).clone() {
            CatalogState::Loaded(p) if catalog::has_more(&p) && !p.appending => p,
            _ => return,
        };
        if !self.resolver_gate.begin() {
            self.discover_catalog_note =
                Some("Load more: a resolve/browse is already running — wait for it to finish.".into());
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.discover_catalog_note = Some(format!("Load more: resolver host unavailable — {e}"));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.discover_catalog_note =
                    Some("Load more: the webview hosts were not available.".into());
                cx.notify();
                return;
            }
        };
        let url = page.next_page.clone();
        let req = page.req;
        self.discover_catalog_note = None;
        self.set_slot_state(CatSlot::Discover, CatalogState::Loaded(catalog::begin_append(&page)));
        self.set_resolver_note(format!("Loading more NEPU catalog rows from {url}…"));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_browse(&url)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.discover_append_finished(req, res, cx));
        })
        .detach();
    }

    /// Completion of a Discover "Load more": append (deduped) and advance the
    /// next-page link. A failure keeps the cards + an honest note.
    fn discover_append_finished(
        &mut self,
        req: u64,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.resolver_gate.finish();
        let existing = match self.slot_state(CatSlot::Discover).clone() {
            CatalogState::Loaded(p) if p.req == req => p,
            _ => {
                cx.notify();
                return;
            }
        };
        match res {
            Ok(page) => {
                let (merged, added) = catalog::append_page(&existing, &page);
                eprintln!(
                    "[catalog] Discover load-more {} -> +{} row(s) ({} total)",
                    page.url,
                    added,
                    merged.cards.len()
                );
                let new_cards: Vec<catalog::CatalogCard> =
                    merged.cards[merged.cards.len() - added..].to_vec();
                self.set_slot_state(CatSlot::Discover, CatalogState::Loaded(merged));
                self.set_resolver_note(self.discover_status());
                if added == 0 {
                    self.discover_catalog_note = Some(format!(
                        "Load more: NEPU's next page returned no new rows ({} duplicates skipped).",
                        page.items.len()
                    ));
                }
                self.spawn_catalog_posters(CatSlot::Discover, req, new_cards, cx);
            }
            Err(e) => {
                eprintln!("[catalog] Discover load-more FAILED: {e}");
                self.set_slot_state(
                    CatSlot::Discover,
                    CatalogState::Loaded(catalog::append_failed(&existing)),
                );
                self.discover_catalog_note = Some(format!("Load more failed — {e}"));
                self.set_resolver_note(format!("Load more failed — {e}"));
            }
        }
        cx.notify();
    }

    // ── Wave 2b: the Anime tab loads its NEPU /anime catalog on open ──

    /// Load the Anime catalog the first time the tab is shown (catalog is the
    /// main thing; no library filter is required).
    fn ensure_anime_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.anime_catalog, CatalogState::Idle) {
            self.load_catalog(CatalogTab::Anime, window, cx);
        }
    }

    /// Re-fetch the Anime catalog after a SUB/DUB or Series/Movies switch (the
    /// category is part of the NEPU URL). Honest note when the resolver is busy.
    fn reload_anime(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_catalog_state(CatalogTab::Anime, CatalogState::Idle);
        self.load_catalog(CatalogTab::Anime, window, cx);
    }

    /// Start the Anime feature-hero auto-rotate loop once (6 s per slide).
    fn ensure_anime_hero_timer(&mut self, cx: &mut Context<Self>) {
        if self.anime_hero_started {
            return;
        }
        self.anime_hero_started = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(HERO_INTERVAL_SECS))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.anime_hero_tick(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One Anime hero tick: advance the slide when the catalog has 2+ features.
    /// Returns whether the loop should keep running (it stops off the Anime tab).
    fn anime_hero_tick(&mut self, cx: &mut Context<Self>) -> bool {
        if self.page != "anime" {
            self.anime_hero_started = false;
            return false;
        }
        let n = self.anime_feature_slides().len();
        if n < 2 {
            self.anime_hero_started = false;
            return false;
        }
        self.anime_hero_tick = self.anime_hero_tick.wrapping_add(1);
        self.anime_hero = catalog::feature_slide(n, self.anime_hero_tick);
        cx.notify();
        true
    }

    /// The Anime feature-hero candidates: the first few real `/anime` cards,
    /// once the catalog has loaded (empty until then — the hero shows a
    /// loading placeholder, never a fake title).
    fn anime_feature_slides(&self) -> Vec<catalog::CatalogCard> {
        match &self.anime_catalog {
            CatalogState::Loaded(p) => catalog::feature_slides(&p.cards, HERO_MAX_SLIDES),
            _ => Vec::new(),
        }
    }

    // ── Wave 2b: Settings → source domain overrides + autofetch ──

    /// The effective NEPU host override from prefs (trimmed), or `None`.
    fn nepu_domain_host(&self) -> Option<String> {
        self.prefs
            .source_domain("nepu")
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
    }

    /// Start an off-thread `⟳ Autofetch domains` for a source. Reads the
    /// OpenRouter key from hub.db read-only, runs the real
    /// [`domain_probe::autofetch_domains`], and stores the working domains (or
    /// the honest error). Never runs automatically; one cheap flash call.
    fn autofetch_domains(&mut self, source_id: &str, source_name: &str, default_domain: &str, cx: &mut Context<Self>) {
        if matches!(self.source_autofetch.get(source_id), Some(AutofetchState::Loading)) {
            return;
        }
        let key = self.openrouter_key();
        if key.is_empty() {
            self.source_autofetch.insert(
                source_id.to_string(),
                AutofetchState::Done(Err(
                    "no OpenRouter API key in hub.db settings ('openrouter_api_key')".into(),
                )),
            );
            cx.notify();
            return;
        }
        let current = self
            .prefs
            .source_domain(source_id)
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| default_domain.to_string());
        let source_id = source_id.to_string();
        let source_name = source_name.to_string();
        self.source_autofetch.insert(source_id.clone(), AutofetchState::Loading);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                domain_probe::autofetch_domains(
                    &key,
                    domain_probe::DEFAULT_MODEL,
                    &source_name,
                    &current,
                )
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.autofetch_finished(&source_id, res, cx));
        })
        .detach();
    }

    /// Completion of a domain autofetch: pick the first working domain into the
    /// override field + prefs (with a timestamp), record the honest result.
    fn autofetch_finished(
        &mut self,
        source_id: &str,
        res: Result<Vec<String>, String>,
        cx: &mut Context<Self>,
    ) {
        if let Ok(domains) = &res {
            if let Some(best) = domains.first() {
                self.domain_edit.insert(source_id.to_string(), best.clone());
                let _ = self.prefs.set_source_domain(source_id, best);
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs().to_string())
                    .unwrap_or_default();
                let _ = self.prefs.set_source_domain_checked_at(source_id, &ts);
            }
        }
        self.source_autofetch.insert(source_id.to_string(), AutofetchState::Done(res));
        cx.notify();
    }

    /// The OpenRouter API key from hub.db (read-only). Never logged or printed.
    fn openrouter_key(&self) -> String {
        paths::default_db_path()
            .ok()
            .and_then(|p| db::open_read_only(&p).ok())
            .and_then(|c| db::settings_get(&c, "openrouter_api_key").ok().flatten())
            .map(|k| k.trim().to_string())
            .unwrap_or_default()
    }

    /// Persist a source domain override (from its Settings input) to prefs.
    fn save_domain_override(&mut self, source_id: &str, cx: &mut Context<Self>) {
        let value = self.domain_edit.get(source_id).cloned().unwrap_or_default();
        let value = value.trim().to_string();
        let note = match if value.is_empty() {
            self.prefs.delete(&crate::prefs::source_domain_key(source_id))
        } else {
            self.prefs.set_source_domain(source_id, &value)
        } {
            Ok(()) => settings::pref_saved_note(
                &crate::prefs::source_domain_key(source_id),
                if value.is_empty() { "(cleared)" } else { value.as_str() },
                self.prefs.path(),
            ),
            Err(e) => format!("Domain override not saved — {e}"),
        };
        self.settings_note = Some(note);
        cx.notify();
    }

    /// Apply a theme pick: persist it, set it active, mirror the palette and
    /// repaint (every `self.theme` read now uses the new palette).
    fn apply_theme(&mut self, id: theme::ThemeId, cx: &mut Context<Self>) {
        let note = match settings::save_theme(&mut self.prefs, id) {
            Ok(()) => settings::pref_saved_note("ui_theme", id.id(), self.prefs.path()),
            Err(e) => format!("Theme not saved — {e}"),
        };
        theme::set_active(id);
        self.theme = theme::current();
        self.settings_note = Some(note);
        cx.notify();
    }

    /// Apply a download source-priority pick through the GPUI prefs store (the
    /// ungated path — hub.db is never touched).
    fn apply_source_priority(&mut self, p: settings::SourcePriority, cx: &mut Context<Self>) {
        let note = match settings::save_source_priority(&mut self.prefs, p) {
            Ok(()) => settings::pref_saved_note(settings::KEY_SOURCE_PRIORITY, p.key(), self.prefs.path()),
            Err(e) => format!("Source priority not saved — {e}"),
        };
        self.settings_note = Some(note);
        cx.notify();
    }

    /// Fetch the next NEPU catalog page for a tab's "Load more" affordance:
    /// browse the stored `next_page` URL, then append its rows (deduped by
    /// href). Keeps the existing cards visible (the state carries `appending`),
    /// disables the button while in flight, and carries the request id so a
    /// stale response cannot clobber a newer tab state.
    fn load_more(&mut self, tab: CatalogTab, window: &mut Window, cx: &mut Context<Self>) {
        let page = match self.catalog_state(tab).clone() {
            CatalogState::Loaded(p) if catalog::has_more(&p) && !p.appending => p,
            _ => return,
        };
        if !self.catalog_gate(tab).begin() {
            self.set_catalog_note(
                tab,
                Some("Load more: a resolve/browse is already running — wait for it to finish.".to_string()),
            );
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.catalog_gate(tab).finish();
            self.set_catalog_note(tab, Some(format!("Load more: resolver host unavailable — {e}")));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(Self::catalog_host(tab)),
            None => {
                self.catalog_gate(tab).finish();
                self.set_catalog_note(tab, Some("Load more: the webview hosts were not available.".to_string()));
                cx.notify();
                return;
            }
        };
        let url = page.next_page.clone();
        let req = page.req;
        self.set_catalog_note(tab, None);
        self.set_catalog_state(tab, CatalogState::Loaded(catalog::begin_append(&page)));
        self.set_resolver_note(format!("Loading more NEPU catalog rows from {url}…"));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_browse(&url)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_append_finished(tab, req, res, cx));
        })
        .detach();
    }

    /// Completion of a "Load more" browse (main thread): append the new rows
    /// (deduped), advance the next-page link, and start the poster fill for the
    /// rows that were actually added. A failure keeps the existing cards and
    /// records an honest note; a stale response is dropped.
    fn catalog_append_finished(
        &mut self,
        tab: CatalogTab,
        req: u64,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.catalog_gate(tab).finish();
        let existing = match self.catalog_state(tab).clone() {
            CatalogState::Loaded(p) if p.req == req => p,
            _ => {
                eprintln!("[catalog] {} stale append (req {req}) dropped", tab.label());
                cx.notify();
                return;
            }
        };
        match res {
            Ok(page) => {
                let (merged, added) = catalog::append_page(&existing, &page);
                let next = if merged.next_page.is_empty() { "none".to_string() } else { merged.next_page.clone() };
                eprintln!(
                    "[catalog] {} load-more {} -> +{} row(s) ({} total) (next: {})",
                    tab.label(),
                    page.url,
                    added,
                    merged.cards.len(),
                    next
                );
                let new_cards: Vec<catalog::CatalogCard> =
                    merged.cards[merged.cards.len() - added..].to_vec();
                self.set_catalog_state(tab, CatalogState::Loaded(merged));
                let status = catalog::status_line(self.catalog_state(tab), tab);
                self.set_resolver_note(status);
                if added == 0 {
                    self.set_catalog_note(
                        tab,
                        Some(format!(
                            "Load more: NEPU's next page returned no new rows ({} duplicates skipped).",
                            page.items.len()
                        )),
                    );
                }
                self.spawn_catalog_posters(CatSlot::from(tab), req, new_cards, cx);
            }
            Err(e) => {
                eprintln!("[catalog] {} load-more FAILED: {e}", tab.label());
                self.set_catalog_state(tab, CatalogState::Loaded(catalog::append_failed(&existing)));
                self.set_catalog_note(tab, Some(format!("Load more failed — {e}")));
                self.set_resolver_note(format!("Load more failed — {e}"));
            }
        }
        cx.notify();
    }

    /// Play a catalog card: resolve its NEPU page (the first stream, or the
    /// first episode's page for a series) through the off-screen host, then load
    /// the fresh manifest in mpv with the source headers. Non-blocking; shares
    /// the resolve gate/pump with the movie resolver.
    fn catalog_play(&mut self, card: catalog::CatalogCard, window: &mut Window, cx: &mut Context<Self>) {
        if !self.resolver_gate.begin() {
            self.set_resolver_note(format!(
                "Play “{}”: a resolve/browse is already running.",
                card.title
            ));
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.set_resolver_note(format!("Play “{}”: resolver host unavailable — {e}", card.title));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.set_resolver_note(format!(
                    "Play “{}”: the webview hosts were not available.",
                    card.title
                ));
                cx.notify();
                return;
            }
        };
        let href = card.href.clone();
        let title = card.title.clone();
        self.set_resolver_note(format!("Resolving “{title}” from the NEPU catalog ({href})…"));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_play_from_page(&href)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_play_finished(title, res, cx));
        })
        .detach();
    }

    /// Completion of a catalog-card play (main thread).
    fn catalog_play_finished(
        &mut self,
        title: String,
        res: Result<resolver_host::NepuPlayable, String>,
        cx: &mut Context<Self>,
    ) {
        self.resolver_gate.finish();
        match res {
            Ok(p) => {
                let label = if p.page_title.trim().is_empty() {
                    title.clone()
                } else {
                    p.page_title.clone()
                };
                eprintln!("[catalog] PLAYABLE {title}: {} ({})", p.url, p.label);
                self.set_resolver_note(format!(
                    "Resolved “{title}” from the NEPU catalog ({} · page: {}) — source headers forwarded to mpv.",
                    p.label, p.page_title
                ));
                self.play_path_with_headers(p.url, Some(p.headers), Some(label), cx);
            }
            Err(e) => {
                eprintln!("[catalog] FAILED {title}: {e}");
                self.set_resolver_note(format!("Resolve “{title}” from the NEPU catalog failed — {e}"));
            }
        }
        cx.notify();
    }

    // ── Nepu.tsx parity: the catalog SEARCH box + title detail view ──

    /// Start a NEPU catalog search for `self.catalog_query` through the same
    /// off-screen host the catalog browse uses. Non-blocking.
    fn run_catalog_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let q = self.catalog_query.trim().to_string();
        if q.is_empty() {
            self.discover_catalog_note = Some("Enter a search term first.".to_string());
            cx.notify();
            return;
        }
        if !self.resolver_gate.begin() {
            self.discover_catalog_note = Some(
                "NEPU search: a resolve/browse is already running — wait for it to finish."
                    .to_string(),
            );
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.catalog_search_term = q.clone();
            self.catalog_search = CatalogState::Error(format!("resolver host unavailable — {e}"));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.catalog_search_term = q.clone();
                self.catalog_search =
                    CatalogState::Error("the webview hosts were not available".to_string());
                cx.notify();
                return;
            }
        };
        let req = self.next_catalog_req();
        self.catalog_detail = None;
        self.catalog_detail_note = None;
        self.discover_catalog_note = None;
        self.catalog_search_term = q.clone();
        self.catalog_search = CatalogState::Loading { req };
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        let base = nepu::DEFAULT_DOMAIN.to_string();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_search(&q, &base)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_search_finished(req, res, cx));
        })
        .detach();
    }

    /// Completion of a catalog search (main thread): store the real result cards
    /// and start the poster fill. A stale response is dropped.
    fn catalog_search_finished(
        &mut self,
        req: u64,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.resolver_gate.finish();
        if self.catalog_search.req() != req {
            eprintln!("[search] stale response (req {req}) dropped");
            cx.notify();
            return;
        }
        match res {
            Ok(page) => {
                let p = catalog::page_from(&page, req);
                eprintln!(
                    "[search] “{}” -> {} row(s) from {} (next: {})",
                    self.catalog_search_term,
                    p.cards.len(),
                    page.url,
                    if p.next_page.is_empty() { "none" } else { &p.next_page }
                );
                self.catalog_search = CatalogState::Loaded(p.clone());
                self.spawn_catalog_posters(CatSlot::Search, req, p.cards, cx);
            }
            Err(e) => {
                eprintln!("[search] FAILED: {e}");
                self.catalog_search = CatalogState::Error(e);
            }
        }
        cx.notify();
    }

    /// Open a NEPU title's detail page (a poster-card click) by browsing its href
    /// through the shared off-screen host. Non-blocking.
    fn catalog_open_detail(&mut self, href: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.resolver_gate.begin() {
            self.discover_catalog_note =
                Some("NEPU detail: a resolve/browse is already running.".to_string());
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.discover_catalog_note = Some(format!("Detail unavailable — {e}"));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.discover_catalog_note =
                    Some("Detail unavailable — the webview hosts were not available.".to_string());
                cx.notify();
                return;
            }
        };
        self.discover_catalog_note = None;
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        let browse_href = href.clone();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_browse(&browse_href)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_detail_finished(href, res, cx));
        })
        .detach();
    }

    /// Completion of a detail browse (main thread): a real title page (streams or
    /// seasons) opens the detail view; anything else is an honest note.
    fn catalog_detail_finished(
        &mut self,
        href: String,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.resolver_gate.finish();
        match res {
            Ok(page) => {
                eprintln!(
                    "[detail] {} kind={} title={:?} streams={} seasons={}",
                    href,
                    page.kind,
                    page.title,
                    page.streams.len(),
                    page.seasons.len()
                );
                let is_title = page.kind == "detail"
                    || page.kind == "series"
                    || !page.streams.is_empty()
                    || !page.seasons.is_empty();
                if is_title {
                    self.catalog_detail_season = 0;
                    self.catalog_detail_note = None;
                    self.catalog_detail = Some(page);
                } else {
                    self.catalog_detail = None;
                    let what = if page.title.trim().is_empty() { href } else { page.title };
                    self.discover_catalog_note = Some(format!(
                        "“{what}” is not a NEPU title page (kind: {}).",
                        page.kind
                    ));
                }
            }
            Err(e) => {
                self.catalog_detail = None;
                self.discover_catalog_note = Some(format!("Detail failed — {e}"));
            }
        }
        cx.notify();
    }

    /// Play a specific NEPU stream id (a detail page's "Streams" entry) through
    /// the shared resolver path. Non-blocking.
    fn catalog_play_stream(
        &mut self,
        stream_id: String,
        page_url: String,
        title: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.resolver_gate.begin() {
            self.set_resolver_note(format!("Play “{title}”: a resolve/browse is already running."));
            cx.notify();
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.resolver_gate.finish();
            self.set_resolver_note(format!("Play “{title}”: resolver host unavailable — {e}"));
            cx.notify();
            return;
        }
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(HostId::Nepu),
            None => {
                self.resolver_gate.finish();
                self.set_resolver_note(format!(
                    "Play “{title}”: the webview hosts were not available."
                ));
                cx.notify();
                return;
            }
        };
        self.set_resolver_note(format!("Resolving “{title}” ({label})…"));
        cx.notify();
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_play_stream(&stream_id, &page_url, &label)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.catalog_play_finished(title, res, cx));
        })
        .detach();
    }

    /// Play a known NEPU page URL (a series episode's own page) through the same
    /// catalog-play path the poster cards use.
    fn catalog_play_href(
        &mut self,
        href: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let card = catalog::CatalogCard { href, title, ..Default::default() };
        self.catalog_play(card, window, cx);
    }

    /// The Library / NEPU-catalog segmented toggle for a TV/Anime tab.
    #[allow(dead_code)] // TV/Anime library-vs-catalog toggle retired in wave 2b
    fn render_catalog_toggle(&self, tab: CatalogTab, view: CatalogView, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut row = div().flex().flex_row().items_center().gap(px(6.));
        for (i, v) in [CatalogView::Library, CatalogView::Catalog].into_iter().enumerate() {
            let active = view == v;
            let label = match v {
                CatalogView::Library => "Library",
                CatalogView::Catalog => "NEPU catalog",
            };
            row = row.child(
                div()
                    .id(("tabview", i))
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD))
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_catalog_view(tab, v);
                        if v == CatalogView::Catalog && matches!(this.catalog_state(tab), CatalogState::Idle) {
                            this.load_catalog(tab, window, cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(label),
            );
        }
        let note = catalog::view_note(view, tab);
        let reload = div()
            .id("cat-reload")
            .px(px(12.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .text_size(px(theme::TEXT_TAG))
            .text_color(t.text_dim)
            .cursor_pointer()
            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
            .on_click(cx.listener(move |this, _, window, cx| this.load_catalog(tab, window, cx)))
            .child("↻ Reload catalog");
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(note))
                    .when(view == CatalogView::Catalog, |d| d.child(reload)),
            )
            .into_any_element()
    }

    /// A simple honest panel for a catalog empty/loading/error state.
    fn catalog_panel(&self, msg: &str) -> AnyElement {
        let t = self.theme.clone();
        div()
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .text_size(px(12.))
            .text_color(t.text_dim)
            .child(msg.to_string())
            .into_any_element()
    }

    /// The NEPU catalog wall (or an honest empty/loading/error panel).
    fn render_catalog_body(&mut self, tab: CatalogTab, state: &CatalogState, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut wall = div()
            .id("catalog-scroll")
            .flex()
            .flex_col()
            .gap(px(10.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        match state {
            CatalogState::Idle | CatalogState::Loading { .. } => {
                let msg = format!("Loading NEPU catalog ({})…", catalog::short_source(tab.base_url()));
                wall = wall.child(self.catalog_panel(&msg));
            }
            CatalogState::Error(e) => {
                let msg = format!(
                    "NEPU catalog failed — {e}. Check the NEPU source page (Cloudflare challenge / timeout), then press ↻ Reload catalog."
                );
                wall = wall.child(self.catalog_panel(&msg));
            }
            CatalogState::Loaded(page) if page.cards.is_empty() => {
                let msg = format!(
                    "NEPU returned no {} rows for {} — nothing to show (an honest empty result, not an error).",
                    tab.label().to_lowercase(),
                    tab.base_url()
                );
                wall = wall.child(self.catalog_panel(&msg));
            }
            CatalogState::Loaded(page) => {
                let cols = tab.cols();
                for (ri, chunk) in page.cards.chunks(cols).enumerate() {
                    let mut r = div().flex().flex_row().items_start().gap(px(10.)).w(relative(1.));
                    for (ci, c) in chunk.iter().enumerate() {
                        r = r.child(self.render_catalog_card(c, ri * cols + ci, cx));
                    }
                    wall = wall.child(r);
                }
                // Honest note for the last Load-more (failure / empty page).
                if let Some(note) = self.catalog_note(tab) {
                    wall = wall.child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_size(px(11.5))
                            .text_color(t.text_dim)
                            .child(note),
                    );
                }
                // Real paging: NEPU's own next-page link drives "Load more".
                if catalog::has_more(page) {
                    let appending = page.appending;
                    let label = if appending {
                        "Loading more…".to_string()
                    } else {
                        "Load more ▾".to_string()
                    };
                    let mut btn = div()
                        .id("catalog-load-more")
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(relative(1.))
                        .py(px(10.))
                        .rounded(px(theme::RADIUS_PILL))
                        .text_size(px(theme::TEXT_UI))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label);
                    if appending {
                        btn = btn.bg(t.bg2).border_1().border_color(t.border).text_color(t.text_faint);
                    } else {
                        btn = btn
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border_strong)
                            .text_color(t.text)
                            .cursor_pointer()
                            .hover(|s| s.bg(t.accent_soft).text_color(t.text))
                            .on_click(cx.listener(move |this, _, window, cx| this.load_more(tab, window, cx)));
                    }
                    wall = wall.child(btn);
                } else if !page.cards.is_empty() {
                    wall = wall.child(
                        div()
                            .py(px(6.))
                            .text_size(px(11.))
                            .text_color(t.text_faint)
                            .child("End of NEPU listing — no further pages."),
                    );
                }
            }
        }
        wall.into_any_element()
    }

    /// One NEPU catalog poster tile: real poster art when the on-disk store
    /// holds it, the card's quality/rating pill, title + year, and a persistent
    /// gold ▶ PLAY bar that resolves + plays the card through the off-screen host.
    fn render_catalog_card(&self, card: &catalog::CatalogCard, idx: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let title = card.title.clone();
        let year = card.year.clone();
        let pill = catalog::card_pill(card);
        let poster = card.poster_url.trim().to_string();
        let detail_href = card.href.clone();
        let mut tile = div()
            .id(("cat-tile", idx))
            .relative()
            .w(relative(1.))
            .aspect_ratio(2. / 3.)
            .cursor_pointer()
            .bg(linear_gradient(
                160.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.bg2, 1.),
            ))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.catalog_open_detail(detail_href.clone(), window, cx);
            }));
        if let Some(file) = art::poster_for_url(&self.art_root, &poster) {
            tile = tile.child(
                img(file)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            );
        }
        if !pill.is_empty() {
            tile = tile.child(
                div()
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg)
                    .border_1()
                    .border_color(t.border_strong)
                    .text_size(px(9.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_dim)
                    .child(pill),
            );
        }
        let card_for_click = card.clone();
        tile = tile.child(
            div()
                .id(("cat-play", idx))
                .absolute()
                .left(px(8.))
                .right(px(8.))
                .bottom(px(8.))
                .h(px(32.))
                .rounded(px(10.))
                .bg(t.accent)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(t.on_accent)
                .cursor_pointer()
                .hover(|s| s.bg(t.accent_hover))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.catalog_play(card_for_click.clone(), window, cx);
                }))
                .child("▶ PLAY"),
        );
        let sub = if year.is_empty() {
            "NEPU".to_string()
        } else {
            format!("{year} · NEPU")
        };
        div()
            .id(("cat-card", idx))
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .overflow_hidden()
            .child(tile)
            .child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(t.text)
                            .line_clamp(2)
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(div().text_size(px(10.5)).text_color(t.text_faint).child(sub)),
            )
            .into_any_element()
    }

    /// The single-line resolver query input (`Enter` resolves).
    fn resolver_input(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let focused = self.resolver_focus.is_focused(window);
        let empty = self.resolver_query.is_empty();
        let shown = if empty {
            "Title to resolve".to_string()
        } else {
            self.resolver_query.clone()
        };
        let text_color = if empty { t.text_faint } else { t.text };
        div()
            .id("resolver-input")
            .track_focus(&self.resolver_focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(280.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(text_color)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.resolver_focus, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "enter" {
                    let q = this.resolver_query.trim().to_string();
                    let title = if q.is_empty() { "this title".to_string() } else { q.clone() };
                    this.resolve_and_play(window, &q, None, None, &title, cx);
                    return;
                }
                if edit_line(&mut this.resolver_query, ev) {
                    cx.notify();
                }
            }))
            .child(shown)
            .into_any_element()
    }

    /// The gold "Resolve & play" button bound to the shared query buffer. Captures
    /// the window so it can build the WebView2 hosts on the main thread.
    fn resolve_button(&self, id: (&'static str, usize), cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        div()
            .id(id)
            .px(px(12.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.accent)
            .text_color(t.on_accent)
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|s| s.bg(t.accent_hover))
            .on_click(cx.listener(|this, _, window, cx| {
                let q = this.resolver_query.trim().to_string();
                let title = if q.is_empty() { "this title".to_string() } else { q.clone() };
                this.resolve_and_play(window, &q, None, None, &title, cx);
            }))
            .child("▶ Resolve & play (Cinejoy → Movy → NEPU)")
            .into_any_element()
    }

    /// The shared resolver control block shown on the NEPU / Movy / Cinejoy pages.
    fn resolver_block(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(relative(1.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(self.resolver_input(window, cx))
                    .child(self.resolve_button(("resolver-run", 0), cx)),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(t.text_faint)
                    .child(RESOLVER_LIVE_NOTE),
            )
            .into_any_element()
    }

    /// Start the ~250 ms poll loop once. Each tick reads the session and decides
    /// whether to keep running, so the loop is never immortal (A1-12): it stops
    /// when there is no player, when playback ends, or when a loaded session
    /// never starts within the grace window. [`Self::player_tick`] clears
    /// `player_tick_started` on exit, so the next PLAY re-arms the loop.
    fn ensure_player_tick(&mut self, cx: &mut Context<Self>) {
        if self.player_tick_started {
            return;
        }
        self.player_tick_started = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.player_tick(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One poll of the live session (main thread). Updates the playing flag and
    /// the last state, writes the watch_history row on the start transition and
    /// again with the real mpv position on stop, and hides the child window when
    /// playback ends. Returns whether the 250 ms loop should keep running
    /// (A1-12). Nothing is fabricated: the position/duration are mpv's own IPC
    /// property values.
    fn player_tick(&mut self, cx: &mut Context<Self>) -> bool {
        self.player_idle.tick(0.25);
        // Item 8: advance the control auto-hide clock (reset by a pointer move
        // over the player view).
        self.player_mouse_idle += 0.25;
        if self.player.is_none() {
            self.player_tick_started = false;
            return false;
        }
        // Capture the last active state before the poll overwrites it: mpv zeroes
        // path/position/duration the instant it reports idle (A1-05).
        let prev = self.player_state.clone();
        let polled = self.player.as_mut().map(|s| s.poll());
        match polled {
            Some(Ok(st)) => {
                let was = self.player_playing;
                let now = st.active;
                self.player_state = Some(st.clone());
                self.player_playing = now;
                if now {
                    self.player_idle_ticks = 0;
                    // Playing = active: keep the recommender's idle clock fresh so
                    // an auto-refresh never fires mid-playback.
                    self.rec_last_active = writes::now_unix();
                } else {
                    self.player_idle_ticks = self.player_idle_ticks.saturating_add(1);
                }
                // Item 7: playback actually began — release the duplicate guard.
                if now && !was {
                    self.player_gate.on_loaded();
                    // Keep the prefs in sync with what mpv really reports.
                    if st.volume.is_finite() {
                        self.player_prefs.volume = st.volume as f32;
                    }
                }
                // Item 8: read the source aspect for the fit/fill rects.
                if now {
                    if let Some(ctl) = self.player_ctl.as_mut() {
                        if let Some(a) = ctl.get_aspect() {
                            self.video_aspect = Some(a);
                        }
                    }
                }
                if now && !self.player_history_written {
                    self.player_history_written = true;
                    let note = self.save_history_note(&st.path, st.position, st.duration, false);
                    self.player_note = Some(note);
                }
                // End only after TWO consecutive idle polls: a single transient
                // idle read must not tear down a stream that is still starting or
                // briefly rebuffering (mpv reports `idle-active` while an HLS
                // manifest is still connecting).
                if was && !now && self.player_idle_ticks >= 2 {
                    // Playback ended: persist the last active position (this idle
                    // poll has already zeroed path/position/duration).
                    let mut ended =
                        "Playback ended (mpv is idle) — the session is still open.".to_string();
                    if let Some(p) = &prev {
                        if !p.path.is_empty() && p.duration > 0.0 {
                            let done = p.position / p.duration >= 0.95;
                            ended = format!(
                                "{} · playback ended",
                                self.save_history_note(&p.path, p.position, p.duration, done)
                            );
                        }
                    }
                    self.video_active = false;
                    if let VideoHost::Ready(h) = &self.video_host {
                        h.hide();
                    }
                    self.player_idle.hide_now(); // hide the pill at once
                    self.player_gate.on_stopped();
                    self.player_ctl = None;
                    self.player_note = Some(ended);
                    cx.notify();
                    self.player_tick_started = false;
                    return false;
                }
                if now || was {
                    cx.notify();
                }
                // Keep polling while playing; while waiting for the first frame,
                // poll through the bounded startup grace, then give up honestly.
                let keep = now || self.player_idle_ticks <= PLAYER_LOOP_IDLE_GRACE_TICKS;
                if !keep && self.video_active {
                    // mpv never reported a loaded file within the window (a dead
                    // manifest, a 403, an offline CDN): stop pretending and put
                    // the child away rather than leave a black surface up.
                    self.video_active = false;
                    if let VideoHost::Ready(h) = &self.video_host {
                        h.hide();
                    }
                    self.player_gate.on_stopped();
                    self.player_ctl = None;
                    self.player_note =
                        Some("Playback did not start (mpv stayed idle) — the source may be offline.".into());
                    cx.notify();
                    self.player_tick_started = false;
                    return false;
                }
                keep
            }
            Some(Err(e)) => {
                self.player_note = Some(format!("player: {e}"));
                cx.notify();
                self.player_idle_ticks = self.player_idle_ticks.saturating_add(1);
                self.player_idle_ticks <= PLAYER_LOOP_IDLE_GRACE_TICKS
            }
            None => false,
        }
    }

    /// `history_upsert` for a playback transition, through the U7 write gate.
    /// `position_sec`/`duration_sec` are the real mpv IPC values (A1-05), never
    /// fabricated; a duration of 0 (mpv has not reported one yet) is recorded as
    /// 0 rather than a guess, and Continue Watching then honestly shows 0%.
    /// Returns the honest note (a save receipt when allowed, the gate-off text
    /// when not) — never a fake "saved".
    fn save_history_note(
        &self,
        path: &str,
        position_sec: f64,
        duration_sec: f64,
        completed: bool,
    ) -> String {
        let title = match &self.player_label {
            Some(l) if !l.trim().is_empty() => l.clone(),
            _ => titles::display_title(&player_bar::media_title(path)),
        };
        if !writes::WriteGate::from_env().is_allowed() {
            return format!("Playing “{title}”: {}", player_bar::HISTORY_GATE_OFF_NOTE);
        }
        let dbp = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => return format!("Playing “{title}”: progress not saved — {e}"),
        };
        let write = writes::HistoryWrite {
            path,
            title: &title,
            position_sec,
            duration_sec,
            completed,
        };
        match writes::history_upsert(&dbp, writes::WriteGate::Allowed, &write, writes::now_unix()) {
            Ok(r) => {
                let backup = r
                    .backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                format!(
                    "Playing “{title}” · watch_history row #{}, {:.0}s/{:.0}s, pre-write backup {backup}",
                    r.id, position_sec, duration_sec
                )
            }
            Err(e) => format!("Playing “{title}” · progress not saved — {e}"),
        }
    }

    fn player_seek(&mut self, delta: f64, cx: &mut Context<Self>) {
        if let Some(s) = self.player.as_mut() {
            match s.seek_by(delta) {
                Ok(pos) => {
                    if let Some(st) = self.player_state.as_mut() {
                        st.position = pos;
                    }
                }
                Err(e) => self.player_note = Some(format!("seek: {e}")),
            }
        }
        cx.notify();
    }

    fn player_toggle_pause(&mut self, cx: &mut Context<Self>) {
        // A1-05: on pause, persist the current real position so Continue
        // Watching reflects where the user stopped, not 0%.
        let mut persist: Option<(String, f64, f64)> = None;
        if let Some(s) = self.player.as_mut() {
            match s.toggle_pause() {
                Ok(paused) => {
                    if let Some(st) = self.player_state.as_mut() {
                        st.paused = paused;
                    }
                    if paused {
                        if let Some(st) = self.player_state.clone() {
                            if !st.path.is_empty() && st.duration > 0.0 {
                                persist = Some((st.path.clone(), st.position, st.duration));
                            }
                        }
                    }
                }
                Err(e) => self.player_note = Some(format!("pause: {e}")),
            }
        }
        if let Some((path, pos, dur)) = persist {
            let note = self.save_history_note(&path, pos, dur, false);
            self.player_note = Some(note);
        }
        cx.notify();
    }

    fn player_volume(&mut self, delta: f64, cx: &mut Context<Self>) {
        // A volume-up also unmutes (matches the settings "Vol +").
        if delta > 0.0 && self.player_prefs.muted {
            self.player_prefs.muted = false;
            if let Some(ctl) = self.player_ctl.as_mut() {
                let _ = ctl.set_mute(false);
            }
        }
        if let Some(s) = self.player.as_mut() {
            match s.nudge_volume(delta) {
                Ok(v) => {
                    if let Some(st) = self.player_state.as_mut() {
                        st.volume = player_bar::clamp_volume(v);
                    }
                    if v.is_finite() {
                        self.player_prefs.volume = v as f32;
                    }
                }
                Err(e) => self.player_note = Some(format!("volume: {e}")),
            }
        }
        cx.notify();
    }

    // ══════════════════════════════════════════════════════════════════════════
    // Wave 2a: the player view (feedback 7/8/9)
    // ══════════════════════════════════════════════════════════════════════════

    /// Push the current [`PlayerPrefs`]/mode onto the live mpv session: speed,
    /// mute, sub-visibility and panscan go through the second IPC client
    /// ([`MpvCtl`]); volume/mute fall back to the session's own client when the
    /// control client could not connect. Every call is best-effort (a dead pipe
    /// never panics) — the state is honest regardless.
    fn player_apply_prefs(&mut self) {
        let vol = self.player_prefs.volume as f64;
        let muted = self.player_prefs.muted;
        let speed = self.player_prefs.speed as f64;
        let subs = self.player_prefs.subtitles;
        let fill = matches!(self.player_view.mode, WindowMode::Fill);
        if let Some(ctl) = self.player_ctl.as_mut() {
            let _ = ctl.set_volume(vol);
            let _ = ctl.set_mute(muted);
            let _ = ctl.set_speed(speed);
            let _ = ctl.set_sub_visibility(subs);
            let _ = ctl.set_panscan(fill);
        } else if let Some(s) = self.player.as_mut() {
            let _ = s.set_volume(if muted { 0.0 } else { vol });
        }
    }

    /// Push a volume/mute change (prefs already updated) onto mpv and the cached
    /// state.
    fn player_apply_volume(&mut self, cx: &mut Context<Self>) {
        let vol = self.player_prefs.volume as f64;
        let muted = self.player_prefs.muted;
        if let Some(ctl) = self.player_ctl.as_mut() {
            let _ = ctl.set_volume(vol);
            let _ = ctl.set_mute(muted);
        } else if let Some(s) = self.player.as_mut() {
            let _ = s.set_volume(if muted { 0.0 } else { vol });
        }
        if let Some(st) = self.player_state.as_mut() {
            st.volume = if muted { 0.0 } else { vol };
        }
        cx.notify();
    }

    /// Push the current window mode's panscan (Fill = cover) onto mpv.
    fn player_apply_panscan(&mut self) {
        let fill = matches!(self.player_view.mode, WindowMode::Fill);
        if let Some(ctl) = self.player_ctl.as_mut() {
            let _ = ctl.set_panscan(fill);
        }
    }

    /// Item 8: whether the control bar should be visible right now — the pure
    /// [`player_ctrl::controls_visible`] rule (auto-hide after
    /// `CONTROLS_HIDE_AFTER` of pointer idle while playing; always up while
    /// paused or while the settings panel is open).
    fn player_controls_visible(&self) -> bool {
        if self.player_settings_open {
            return true;
        }
        let paused = self.player_state.as_ref().map(|s| s.paused).unwrap_or(false);
        let active = self.player_playing || self.player.is_some();
        if !active {
            return false;
        }
        if paused {
            return true;
        }
        // Auto-hide once the pointer has been idle over the player: the shared
        // theme rule (`IdleHide`) AND the pure player_ctrl rule (same threshold,
        // driven by the same clock) must both say "show".
        self.player_idle.visible(true)
            && player_ctrl::controls_visible(active, paused, Duration::from_secs_f32(self.player_mouse_idle))
    }

    /// Fully stop playback: quit the mpv session, drop the control client, clear
    /// every playback flag and release the duplicate gate. Safe to call with no
    /// session.
    fn stop_playback(&mut self, cx: &mut Context<Self>) {
        if let Some(mut s) = self.player.take() {
            s.quit();
        }
        self.player_ctl = None;
        self.player_state = None;
        self.player_playing = false;
        self.video_active = false;
        self.player_history_written = false;
        self.player_tick_started = false;
        self.player_gate.on_stopped();
        self.player_location.set_playing(false);
        if let VideoHost::Ready(h) = &self.video_host {
            h.hide();
        }
        self.player_idle.hide_now();
        cx.notify();
    }

    /// Item 8: the control bar's ◀ Back — stop playback, leave the player view
    /// and return to the page playback started from.
    fn player_back(&mut self, cx: &mut Context<Self>) {
        let target = self.player_return_page;
        self.stop_playback(cx);
        self.player_settings_open = false;
        self.page = target;
        self.player_location.on_route_change(false);
        cx.notify();
    }

    /// Item 8: dispatch one control-strip button.
    fn player_control(&mut self, action: ControlAction, window: &mut Window, cx: &mut Context<Self>) {
        // Any explicit control interaction keeps the bar awake.
        self.player_mouse_idle = 0.0;
        match action {
            ControlAction::Back => self.player_back(cx),
            ControlAction::TogglePlay => self.player_toggle_pause(cx),
            ControlAction::SkipBack => self.player_seek(-player_bar::SKIP_SECS, cx),
            ControlAction::SkipForward => self.player_seek(player_bar::SKIP_SECS, cx),
            ControlAction::VolumeDown => self.player_volume(-player_bar::VOLUME_STEP, cx),
            ControlAction::VolumeUp => self.player_volume(player_bar::VOLUME_STEP, cx),
            ControlAction::OpenSettings => {
                self.player_settings_open = !self.player_settings_open;
                cx.notify();
            }
            ControlAction::ToggleFitFill => {
                self.player_view.toggle_fit_fill();
                self.player_apply_panscan();
                cx.notify();
            }
            ControlAction::ToggleFullscreen => {
                self.player_view.toggle_fullscreen();
                window.toggle_fullscreen();
                cx.notify();
            }
            ControlAction::TogglePip => {
                if self.player_view.mode == WindowMode::Pip {
                    self.player_view.set_mode(WindowMode::Windowed);
                } else {
                    self.player_view.set_mode(WindowMode::Pip);
                }
                cx.notify();
            }
        }
    }

    /// Item 9: change the page and tell the location machine. Leaving the player
    /// route while playing collapses the video to the mini pill; returning shows
    /// the full video again. Also manages the Library showcase timer.
    fn goto_page(&mut self, page: &'static str, cx: &mut Context<Self>) {
        self.page = page;
        let loc = self.player_location.on_route_change(page == "player");
        if loc == PlayerLocation::MiniPill {
            if let VideoHost::Ready(h) = &self.video_host {
                h.hide();
            }
        }
        if page == "library" {
            self.ensure_showcase_timer(cx);
        } else {
            self.showcase_gen = self.showcase_gen.wrapping_add(1);
            self.showcase_timer_started = false;
        }
        if page == "rss" {
            // Build the read model on arrival (feeds + selected feed's items).
            self.rss_reload(cx);
        }
        cx.notify();
    }

    /// The player view (item 8): an (empty) video area the native mpv child
    /// covers, plus the control bar / settings panel / note toast that live in
    /// the reserved bottom strip (never over the picture) and the top strip.
    fn render_player_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let loading = !self.player_playing && self.video_active;
        let failing = self.player.is_none();
        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .h(relative(1.))
            .on_mouse_move(cx.listener(|this, _ev: &MouseMoveEvent, _w, cx| {
                if this.player_mouse_idle != 0.0 {
                    this.player_mouse_idle = 0.0;
                    cx.notify();
                }
                this.player_idle.pointer_over_bar();
            }));
        // A small honest status when no frame is up yet (the video child covers
        // everything below the top strip once it is playing).
        if loading && !self.player_settings_open {
            root = root.child(
                div()
                    .absolute()
                    .top(px(12.))
                    .left(px(0.))
                    .right(px(0.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_dim)
                            .child("Opening stream… (waiting for the first frame)"),
                    ),
            );
        }
        if failing && !loading {
            root = root.child(
                div()
                    .absolute()
                    .top(px(12.))
                    .left(px(0.))
                    .right(px(0.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_dim)
                            .child("Nothing is playing — press ▶ on a card, or ◀ to leave."),
                    ),
            );
        }
        if self.player_settings_open {
            root = root.child(self.render_player_settings(cx));
        }
        if self.player_controls_visible() {
            root = root.child(self.render_player_controls(cx));
        }
        root.into_any_element()
    }

    /// Item 8: the bottom control bar — the pure
    /// [`player_bar::control_strip`] rendered as real GPUI buttons, plus the now
    /// playing title and the real `mm:ss / mm:ss` time from the last poll.
    fn render_player_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let paused = self.player_state.as_ref().map(|s| s.paused).unwrap_or(false);
        let strip = player_bar::control_strip(
            &self.player_view,
            &self.player_prefs,
            paused,
            self.player_settings_open,
        );
        let title = match &self.player_label {
            Some(l) if !l.trim().is_empty() => titles::display_title(l),
            _ => self
                .player_state
                .as_ref()
                .map(|s| titles::display_title(&player_bar::media_title(&s.path)))
                .unwrap_or_default(),
        };
        let pos = self.player_state.as_ref().map(|s| s.position).unwrap_or(f64::NAN);
        let dur = self.player_state.as_ref().map(|s| s.duration).unwrap_or(f64::NAN);

        let mut bar = div()
            .absolute()
            .left(px(0.))
            .right(px(0.))
            .bottom(px(0.))
            .h(px(PLAYER_BAR_H))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .px(px(14.))
            .bg(t.bg2)
            .border_t_1()
            .border_color(t.border)
            .on_mouse_move(cx.listener(|this, _ev: &MouseMoveEvent, _w, _cx| {
                this.player_mouse_idle = 0.0;
                this.player_idle.pointer_over_bar();
            }));
        for (i, b) in strip.iter().enumerate() {
            let action = b.action;
            let bg = if b.active { t.accent } else { t.bg3 };
            let fg = if b.active { t.on_accent } else { t.text };
            let mut btn = div()
                .id(("pctl", i))
                .flex_none()
                .min_w(px(38.))
                .h(px(34.))
                .px(px(8.))
                .rounded(px(9.))
                .bg(bg)
                .border_1()
                .border_color(if b.active { t.accent } else { t.border_strong })
                .flex()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .text_size(px(13.))
                .text_color(fg);
            if b.enabled {
                btn = btn.cursor_pointer().hover(|s| s.border_color(t.accent).text_color(t.accent));
                btn = btn.on_click(cx.listener(move |this, _, window, cx| {
                    this.player_control(action, window, cx);
                }));
            } else {
                btn = btn.text_color(t.text_faint);
            }
            btn = btn.child(b.glyph);
            bar = bar.child(btn);
        }
        // Right: now-playing title + the real time (mpv's own values).
        bar = bar.child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(10.))
                .child(
                    div()
                        .max_w(px(320.))
                        .overflow_hidden()
                        .line_clamp(1)
                        .text_ellipsis()
                        .text_size(px(12.))
                        .text_color(t.text_dim)
                        .child(title),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(theme::TEXT_TAG))
                        .text_color(t.text_faint)
                        .child(format!(
                            "{} / {}",
                            player_bar::elapsed_label(pos),
                            player_bar::fmt_time(dur)
                        )),
                ),
        );
        bar.into_any_element()
    }

    /// Item 8: the ⚙ settings panel — real rows from [`player_bar::prefs_rows`]
    /// plus working controls. Every button actually applies to mpv (volume /
    /// mute / speed / sub-visibility via IPC).
    fn render_player_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let rows = player_bar::prefs_rows(&self.player_prefs);
        let mut panel = div()
            .absolute()
            .bottom(px(PLAYER_BAR_H + 10.))
            .left(px(14.))
            .w(px(300.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border_strong)
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_faint)
                    .child("PLAYER SETTINGS"),
            );
        for r in rows {
            panel = panel.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_UI))
                            .text_color(t.text_dim)
                            .child(r.label),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_UI))
                            .text_color(t.text)
                            .child(r.value),
                    ),
            );
        }
        let btn = |id: (&'static str, usize), label: &'static str, active: bool| {
            let bg = if active { t.accent } else { t.bg3 };
            let fg = if active { t.on_accent } else { t.text };
            div()
                .id(id)
                .px(px(10.))
                .py(px(6.))
                .rounded(px(theme::RADIUS_PILL))
                .bg(bg)
                .border_1()
                .border_color(if active { t.accent } else { t.border_strong })
                .text_size(px(theme::TEXT_TAG))
                .text_color(fg)
                .cursor_pointer()
                .hover(|s| s.border_color(t.accent).text_color(t.accent))
                .child(label)
        };
        panel = panel.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .child(btn(("ps-vol-dn", 0), "Vol −", false).on_click(cx.listener(|this, _, _, cx| {
                    this.player_volume(-player_bar::VOLUME_STEP, cx);
                })))
                .child(btn(("ps-vol-up", 1), "Vol +", false).on_click(cx.listener(|this, _, _, cx| {
                    this.player_volume(player_bar::VOLUME_STEP, cx);
                })))
                .child(
                    btn(("ps-mute", 2), "Mute", self.player_prefs.muted).on_click(cx.listener(|this, _, _, cx| {
                        this.player_prefs.toggle_mute();
                        this.player_apply_volume(cx);
                    })),
                )
                .child(btn(("ps-sp-dn", 3), "Speed −", false).on_click(cx.listener(|this, _, _, cx| {
                    this.player_prefs.cycle_speed(-1);
                    this.player_apply_speed(cx);
                })))
                .child(btn(("ps-sp-up", 4), "Speed +", false).on_click(cx.listener(|this, _, _, cx| {
                    this.player_prefs.cycle_speed(1);
                    this.player_apply_speed(cx);
                })))
                .child(
                    btn(("ps-subs", 5), "Subtitles", self.player_prefs.subtitles).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.player_prefs.toggle_subtitles();
                            if let Some(ctl) = this.player_ctl.as_mut() {
                                let _ = ctl.set_sub_visibility(this.player_prefs.subtitles);
                            }
                            cx.notify();
                        }),
                    ),
                ),
        );
        panel.into_any_element()
    }

    /// Push the current playback speed onto mpv.
    fn player_apply_speed(&mut self, cx: &mut Context<Self>) {
        if let Some(ctl) = self.player_ctl.as_mut() {
            let _ = ctl.set_speed(self.player_prefs.speed as f64);
        }
        cx.notify();
    }

    // ══════════════════════════════════════════════════════════════════════════
    // W2-A: the Sources card grid + W2-B: the thin source pages.
    // ══════════════════════════════════════════════════════════════════════════

    /// Count of Pluto channels from the last click-only load.
    fn pluto_count(&self) -> usize {
        match &self.pluto_channels {
            Some(Ok(v)) => v.len(),
            _ => 0,
        }
    }

    /// Where a source detail page's ◀ Back returns to. The standalone Sources
    /// tab was removed in wave 2b — the source pages are opened from Settings,
    /// so Back goes there.
    fn sources_home() -> &'static str {
        "settings"
    }

    /// A small section card (uppercase tag + body).
    fn src_section(&self, title: &'static str, body: AnyElement) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_faint)
                    .child(title),
            )
            .child(body)
            .into_any_element()
    }

    /// An honest empty-state card.
    fn src_empty(&self, msg: &str) -> AnyElement {
        let t = self.theme.clone();
        div()
            .p(px(12.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .text_size(px(12.))
            .text_color(t.text_dim)
            .child(msg.to_string())
            .into_any_element()
    }

    /// A small pill badge (`on` = gold).
    fn src_badge(&self, label: String, on: bool) -> AnyElement {
        let t = self.theme.clone();
        div()
            .px(px(7.))
            .py(px(2.))
            .rounded(px(theme::RADIUS_PILL))
            .when(on, |d| d.bg(t.accent_soft).text_color(t.accent))
            .when(!on, |d| d.bg(t.bg4).text_color(t.text_dim))
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(label)
            .into_any_element()
    }

    /// A primary pill button whose click is handled by `on_click`.
    fn src_button(
        &self,
        id: (&'static str, usize),
        label: String,
        cx: &mut Context<Self>,
        on_click: fn(&mut Self, &mut Context<Self>),
    ) -> AnyElement {
        let t = self.theme.clone();
        div()
            .id(id)
            .px(px(12.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.accent)
            .text_color(t.on_accent)
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|s| s.bg(t.accent_hover))
            .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
            .child(label)
            .into_any_element()
    }

    /// The honest note bar shown atop a source page after an action.
    fn source_note_bar(&self, note: &str) -> AnyElement {
        let t = self.theme.clone();
        div()
            .px(px(12.))
            .py(px(8.))
            .rounded(px(10.))
            .bg(t.accent_soft)
            .border_1()
            .border_color(t.accent)
            .text_size(px(11.5))
            .text_color(t.text)
            .child(note.to_string())
            .into_any_element()
    }

    /// The Sources hub (W2-A): one card per source in the navy/gold style, each
    /// with an honest status line, a real `source_speed` line, and an open
    /// button. No fake "online" dots — absence is "not probed yet".
    fn render_sources(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();

        let mut grid = div().flex().flex_row().flex_wrap().gap(px(12.)).w(relative(1.));
        for (i, spec) in sources_ui::CARDS.iter().enumerate() {
            let spec = *spec;
            // L4: the same honest status the source pages and the Discover pane
            // show — a single source of truth for every per-source count.
            let status = self.source_status_line(spec.id);
            let speed = sources_ui::speed_line(&self.speed_samples, spec.id);
            let page = spec.page;
            grid = grid.child(
                div()
                    .id(("src-card", i))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w(px(300.))
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(linear_gradient(
                        135.,
                        linear_color_stop(t.bg2, 0.),
                        linear_color_stop(t.bg3, 1.),
                    ))
                    .border_1()
                    .border_color(t.border)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.page = page;
                        this.source_note = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(div().text_size(px(18.)).text_color(t.accent).child(spec.glyph))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text)
                                    .child(spec.name),
                            ),
                    )
                    .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).child(status))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_faint)
                            .child(format!("speed: {speed}")),
                    )
                    .child(div().pt(px(4.)).text_size(px(11.)).text_color(t.accent).child("Open →")),
            );
        }
        let sub = "Eight sources — each card shows a real status and the fastest measured \
                   source_speed lane (or an honest empty state).";
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(12.))
            .child(self.page_heading("Sources", Some(sub.to_string())))
            .when_some(self.source_note.clone(), |d, n| d.child(self.source_note_bar(&n)))
            .child(
                div()
                    .id("sources-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(grid),
            )
            .into_any_element()
    }

    /// The honest per-source status string shared by the Sources hub, the source
    /// page subtitles and the Discover left pane (L4) — one source of truth, so
    /// every surface reports the same real counts (IPTV sources/channels, Twitch
    /// favourites, …) instead of a blanket "not connected".
    fn source_status_line(&self, id: &str) -> String {
        match id {
            "nepu" => sources_ui::nepu_status(nepu::DEFAULT_DOMAIN),
            "cinejoy" => sources_ui::cinejoy_status(
                sources_ui::measured_lanes(&self.speed_samples, "cinejoy").len(),
            ),
            "movy" => sources_ui::movy_status(movy::LANES.len()),
            "stremio" => {
                sources_ui::stremio_status(self.stremio_configured.len(), self.stremio_enabled)
            }
            "iptv" => sources_ui::iptv_status(
                self.iptv_sources.as_ref().ok().map(|v| v.len()),
                self.iptv_channel_total(),
            ),
            "twitch" => sources_ui::twitch_status(self.twitch_favs.as_ref().ok().map(|v| v.len())),
            "pluto" => sources_ui::pluto_status(self.pluto_channels.is_some(), self.pluto_count()),
            "archive" => sources_ui::archive_status(),
            _ => "not connected".to_string(),
        }
    }

    /// Summed `iptv_sources.channel_count` (0 when the read failed) — the real
    /// channel total behind the IPTV status line.
    fn iptv_channel_total(&self) -> i64 {
        self.iptv_sources
            .as_ref()
            .ok()
            .map(|v| v.iter().map(|s| s.channel_count).sum())
            .unwrap_or(0)
    }

    /// A source page subtitle line (honest status recap).
    fn source_sub(&self, sp: sources_ui::SourcePage) -> String {
        match sp {
            sources_ui::SourcePage::Stremio => format!(
                "{} configured · {} enabled · resolve is click-only",
                self.stremio_configured.len(),
                self.stremio_enabled
            ),
            sources_ui::SourcePage::Iptv => self.source_status_line("iptv"),
            sources_ui::SourcePage::Twitch => {
                sources_ui::twitch_status(self.twitch_favs.as_ref().ok().map(|v| v.len()))
            }
            sources_ui::SourcePage::Pluto => {
                sources_ui::pluto_status(self.pluto_channels.is_some(), self.pluto_count())
            }
            sources_ui::SourcePage::Archive => sources_ui::archive_status(),
            sources_ui::SourcePage::Nepu => sources_ui::nepu_status(nepu::DEFAULT_DOMAIN),
            sources_ui::SourcePage::Movy => sources_ui::movy_status(movy::LANES.len()),
            sources_ui::SourcePage::Cinejoy => {
                sources_ui::cinejoy_status(sources_ui::measured_lanes(&self.speed_samples, "cinejoy").len())
            }
        }
    }

    /// The shared body of every source page: back affordance + heading + note +
    /// a scrollable body.
    fn render_source_page(
        &mut self,
        sp: sources_ui::SourcePage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let sub = self.source_sub(sp);
        let back = div()
            .id("src-back")
            .flex()
            .flex_row()
            .items_center()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .text_size(px(theme::TEXT_TAG))
            .text_color(t.text_dim)
            .cursor_pointer()
            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
            .on_click(cx.listener(|this, _, _, cx| {
                this.page = Self::sources_home();
                this.source_note = None;
                cx.notify();
            }))
            .child(sources_ui::BACK_LABEL);

        let body: AnyElement = match sp {
            sources_ui::SourcePage::Stremio => self.stremio_body(window, cx),
            sources_ui::SourcePage::Iptv => self.iptv_body(window, cx),
            sources_ui::SourcePage::Twitch => self.twitch_body(window, cx),
            sources_ui::SourcePage::Pluto => self.pluto_body(cx),
            sources_ui::SourcePage::Archive => self.archive_body(window, cx),
            sources_ui::SourcePage::Nepu => self.nepu_body(window, cx),
            sources_ui::SourcePage::Movy => self.movy_body(window, cx),
            sources_ui::SourcePage::Cinejoy => self.cinejoy_body(window, cx),
        };

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(back)
            .child(self.page_heading(sp.name(), Some(sub)));
        if let Some(note) = self.source_note.clone() {
            col = col.child(self.source_note_bar(&note));
        }
        col.child(
            div()
                .id("src-scroll")
                .flex()
                .flex_col()
                .gap(px(12.))
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .child(body),
        )
        .into_any_element()
    }

    /// A single-line input bound to one of the source-page buffers.
    fn source_field(
        &self,
        field: SourceField,
        text: &str,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let focus_handle = match field {
            SourceField::StremioTmdb => self.stremio_focus.clone(),
            SourceField::ArchiveQuery => self.archive_focus.clone(),
            SourceField::TwitchChannel => self.twitch_add_focus.clone(),
            SourceField::IptvUrl | SourceField::IptvUrlTab => self.iptv_add_url_focus.clone(),
            SourceField::IptvFile | SourceField::IptvFileTab => self.iptv_add_file_focus.clone(),
            SourceField::IptvSearch => self.iptv_search_focus.clone(),
            SourceField::IptvGroupSearch => self.iptv_group_search_focus.clone(),
            SourceField::TwitchShortsSource => self.twitch_shorts_focus.clone(),
        };
        let focused = focus_handle.is_focused(window);
        let empty = text.is_empty();
        let shown = if empty { placeholder.to_string() } else { text.to_string() };
        let text_color = if empty { t.text_faint } else { t.text };
        let width = match field {
            SourceField::IptvSearch | SourceField::IptvGroupSearch => 320.,
            SourceField::TwitchShortsSource => 320.,
            _ => 240.,
        };
        div()
            .id(match field {
                SourceField::StremioTmdb => "src-stremio-input",
                SourceField::ArchiveQuery => "src-archive-input",
                SourceField::TwitchChannel => "src-twitch-input",
                SourceField::IptvUrl => "src-iptv-url-input",
                SourceField::IptvFile => "src-iptv-file-input",
                SourceField::IptvUrlTab => "iptv-tab-url-input",
                SourceField::IptvFileTab => "iptv-tab-file-input",
                SourceField::IptvSearch => "iptv-tab-search-input",
                SourceField::IptvGroupSearch => "iptv-tab-group-search-input",
                SourceField::TwitchShortsSource => "disc-twitch-shorts-input",
            })
            .track_focus(&focus_handle)
            .flex()
            .flex_row()
            .items_center()
            .w(px(width))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(text_color)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                let f = match field {
                    SourceField::StremioTmdb => this.stremio_focus.clone(),
                    SourceField::ArchiveQuery => this.archive_focus.clone(),
                    SourceField::TwitchChannel => this.twitch_add_focus.clone(),
                    SourceField::IptvUrl | SourceField::IptvUrlTab => this.iptv_add_url_focus.clone(),
                    SourceField::IptvFile | SourceField::IptvFileTab => this.iptv_add_file_focus.clone(),
                    SourceField::IptvSearch => this.iptv_search_focus.clone(),
                    SourceField::IptvGroupSearch => this.iptv_group_search_focus.clone(),
                    SourceField::TwitchShortsSource => this.twitch_shorts_focus.clone(),
                };
                window.focus(&f, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "enter" {
                    match field {
                        SourceField::StremioTmdb => this.run_stremio(cx),
                        SourceField::ArchiveQuery => this.run_archive(cx),
                        SourceField::TwitchChannel => {
                            let ch = this.twitch_add.clone();
                            this.twitch_write(true, ch, cx);
                        }
                        SourceField::IptvUrl => {
                            let u = this.iptv_add_url.clone();
                            this.iptv_add(true, u, cx);
                        }
                        SourceField::IptvFile => {
                            let f = this.iptv_add_file.clone();
                            this.iptv_add(false, f, cx);
                        }
                        SourceField::IptvUrlTab => {
                            let u = this.iptv_add_url.clone();
                            this.iptv_load_playlist(true, u, cx);
                        }
                        SourceField::IptvFileTab => {
                            let f = this.iptv_add_file.clone();
                            this.iptv_load_playlist(false, f, cx);
                        }
                        SourceField::IptvSearch | SourceField::IptvGroupSearch => {}
                        SourceField::TwitchShortsSource => this.run_twitch_shorts(false, cx),
                    }
                    return;
                }
                let buf = match field {
                    SourceField::StremioTmdb => &mut this.stremio_tmdb,
                    SourceField::ArchiveQuery => &mut this.archive_query,
                    SourceField::TwitchChannel => &mut this.twitch_add,
                    SourceField::IptvUrl | SourceField::IptvUrlTab => &mut this.iptv_add_url,
                    SourceField::IptvFile | SourceField::IptvFileTab => &mut this.iptv_add_file,
                    SourceField::IptvSearch => &mut this.iptv_search,
                    SourceField::IptvGroupSearch => &mut this.iptv_group_search,
                    SourceField::TwitchShortsSource => &mut this.twitch_shorts_source,
                };
                if edit_line(buf, ev) {
                    // The channel search is a server-side read (the page query
                    // filters name/url/group); re-run it. The category filter is
                    // purely client-side, so a repaint suffices.
                    if matches!(field, SourceField::IptvSearch) {
                        this.iptv_tab_reload(cx);
                    } else {
                        cx.notify();
                    }
                }
            }))
            .child(shown)
            .into_any_element()
    }

    // ── Stremio page ─────────────────────────────────────────────────────────

    fn stremio_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut rows = div().flex().flex_col().gap(px(6.)).w(relative(1.));
        if self.stremio_configured.is_empty() {
            rows = rows.child(self.src_empty(
                "No Stremio addons are configured in hub.db (settings key `stremio_addons`). \
                 Nothing to list — this is an honest empty state, not an error.",
            ));
        } else {
            for (i, url) in self.stremio_configured.clone().into_iter().enumerate() {
                let enabled = !self
                    .stremio_disabled
                    .iter()
                    .any(|d| stremio::normalize_base(d) == stremio::normalize_base(&url));
                rows = rows.child(
                    div()
                        .id(("src-stremio-addon", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .py(px(3.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_size(px(theme::TEXT_UI))
                                .text_color(t.text)
                                .child(url.clone()),
                        )
                        .child(self.src_badge(
                            if enabled { "enabled".into() } else { "disabled".into() },
                            enabled,
                        )),
                );
            }
        }

        let resolve_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(self.source_field(SourceField::StremioTmdb, &self.stremio_tmdb, "TMDB id (movies)", window, cx))
            .child(self.src_button(("src-stremio-run", 0), "Resolve".into(), cx, |this, cx| this.run_stremio(cx)))
            .when(self.stremio_loading, |d| {
                d.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("resolving…"))
            });

        let mut results = div().flex().flex_col().gap(px(6.)).w(relative(1.));
        match &self.stremio_streams {
            None => {}
            Some(Err(e)) => results = results.child(self.src_empty(&format!("Resolve failed — {e}"))),
            Some(Ok(streams)) if streams.is_empty() => {
                results = results.child(self.src_empty("No streams returned by any enabled addon."))
            }
            Some(Ok(streams)) => {
                for (i, s) in streams.clone().into_iter().enumerate() {
                    let title = if !s.title.is_empty() {
                        s.title.clone()
                    } else if !s.name.is_empty() {
                        s.name.clone()
                    } else {
                        s.note.clone()
                    };
                    let playable = sources_ui::is_direct_url(s.url.as_deref());
                    let url = s.url.clone();
                    let mut row = div()
                        .id(("src-stream", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .p(px(10.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .flex_1()
                                .min_w(px(0.))
                                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).overflow_hidden().child(title.clone()))
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_TAG))
                                        .text_color(t.text_faint)
                                        .child(format!("{} · {}", s.addon, s.note)),
                                ),
                        );
                    if playable {
                        let u = url.clone().unwrap_or_default();
                        row = row.child(
                            div()
                                .id(("src-stream-play", i))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .text_size(px(theme::TEXT_TAG))
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, _, cx| this.play_path(u.clone(), cx)))
                                .child("▶ PLAY"),
                        );
                    } else if s.info_hash.is_some() {
                        row = row.child(
                            div()
                                .text_size(px(theme::TEXT_TAG))
                                .text_color(t.text_faint)
                                .child("torrent — needs a debrid service (not integrated)"),
                        );
                    } else {
                        // No direct url and not a torrent: try the real source
                        // resolvers with the entered TMDB id (when present) and the
                        // stream's own title.
                        let rq = title.clone();
                        let rid = self.stremio_tmdb.trim().to_string();
                        row = row.child(
                            div()
                                .id(("src-stream-resolve", i))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .text_size(px(theme::TEXT_TAG))
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let id = if rid.is_empty() { None } else { Some(rid.as_str()) };
                                    this.resolve_and_play(window, &rq, id, None, &rq, cx);
                                }))
                                .child("▶ Resolve"),
                        );
                    }
                    results = results.child(row);
                }
            }
        }

        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));
        col = col.child(self.src_section("CONFIGURED ADDONS", rows.into_any_element()));
        let mut resolve_body = div().flex().flex_col().gap(px(8.));
        resolve_body = resolve_body.child(resolve_row).child(
            div()
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_faint)
                .child(
                    "Resolve queries every enabled addon's stream resource (network) — click-only. \
                     Needs a TMDB API key in hub.db; without one the IMDb id cannot be resolved.",
                ),
        );
        if self.stremio_streams.is_some() {
            resolve_body = resolve_body.child(results);
        }
        col = col.child(self.src_section("RESOLVE STREAMS (CLICK-ONLY)", resolve_body.into_any_element()));
        col.into_any_element()
    }

    // ── IPTV page ────────────────────────────────────────────────────────────

    fn iptv_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));

        // Sources list.
        let sources: Vec<iptv::IptvSource> = match &self.iptv_sources {
            Ok(v) => v.clone(),
            Err(_) => Vec::new(),
        };
        let mut body = div().flex().flex_col().gap(px(6.)).w(relative(1.));
        match &self.iptv_sources {
            Err(e) => {
                body = body.child(self.src_empty(&format!(
                    "IPTV tables not readable in hub.db — no list loaded ({e})."
                )));
            }
            Ok(srcs) if srcs.is_empty() => {
                body = body.child(self.src_empty(
                    "No IPTV sources loaded. Add a list from the Tauri app; this build holds hub.db \
                     read-only and cannot write new sources.",
                ));
            }
            Ok(_) => {
                for (i, s) in sources.iter().enumerate() {
                    let id = s.id;
                    let active = self.iptv_sel == Some(id);
                    body = body.child(
                        div()
                            .id(("src-iptv-src", i))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .p(px(10.))
                            .rounded(px(theme::RADIUS_CARD))
                            .bg(if active { t.bg4 } else { t.bg2 })
                            .border_1()
                            .border_color(if active { t.accent } else { t.border })
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.border_strong))
                            .on_click(cx.listener(move |this, _, _, cx| this.select_iptv(id, cx)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).overflow_hidden().child(s.name.clone()))
                                    .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).overflow_hidden().child(s.url.clone())),
                            )
                            .child(self.src_badge(format!("{} ch", s.channel_count), active)),
                    );
                }
            }
        }
        col = col.child(self.src_section("SOURCES", body.into_any_element()));

        // Selected source: groups + channels.
        if let Some(sel) = self.iptv_sel {
            let mut gbody = div().flex().flex_col().gap(px(4.)).w(relative(1.));
            if self.iptv_groups.is_empty() && self.iptv_channels.is_empty() {
                gbody = gbody.child(self.src_empty("This source has no groups or channels loaded."));
            }
            for (i, g) in self.iptv_groups.iter().enumerate() {
                gbody = gbody.child(
                    div()
                        .id(("src-iptv-grp", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .py(px(3.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).flex_1().min_w(px(0.)).child(g.name.clone()))
                        .child(if g.favorited { self.src_badge("★".into(), true) } else { self.src_badge(format!("{}", g.count), false) }),
                );
            }
            let mut chrow = div().flex().flex_col().gap(px(4.)).w(relative(1.)).pt(px(6.)).border_t_1().border_color(t.border);
            for (i, c) in self.iptv_channels.iter().enumerate() {
                let url = c.url.clone();
                let group = c.group_name.clone().unwrap_or_default();
                chrow = chrow.child(
                    div()
                        .id(("src-iptv-ch", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .py(px(3.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .flex_1()
                                .min_w(px(0.))
                                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).overflow_hidden().child(c.name.clone()))
                                .child(div().text_size(px(10.)).text_color(t.text_faint).overflow_hidden().child(group)),
                        )
                        .when(c.favorited, |d| d.child(self.src_badge("★".into(), true)))
                        .child(
                            div()
                                .id(("src-iptv-play", i))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .text_size(px(theme::TEXT_TAG))
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, _, cx| this.play_path(url.clone(), cx)))
                                .child("▶"),
                        ),
                );
            }
            let gbody = gbody.child(chrow).child(
                div()
                    .text_size(px(10.))
                    .text_color(t.text_faint)
                    .child("Channels show the first 200 for this source; every Play loads the channel URL directly into mpv."),
            );
            col = col.child(self.src_section("GROUPS & CHANNELS", gbody.into_any_element()));
            let _ = sel;
        }

        // Favourites (across all sources).
        let mut favbody = div().flex().flex_col().gap(px(3.)).w(relative(1.));
        if self.iptv_fav_groups.is_empty() && self.iptv_fav_channels.is_empty() {
            favbody = favbody.child(self.src_empty("No IPTV favourites yet."));
        } else {
            if !self.iptv_fav_groups.is_empty() {
                favbody = favbody.child(div().text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_faint).child("FAVOURITE GROUPS"));
            }
            for g in &self.iptv_fav_groups {
                favbody = favbody.child(
                    div().flex().flex_row().items_center().gap(px(8.)).py(px(2.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).flex_1().min_w(px(0.)).child(format!("{} · {}", g.source_name, g.name)))
                        .child(self.src_badge(format!("{}", g.count), false)),
                );
            }
            if !self.iptv_fav_channels.is_empty() {
                favbody = favbody.child(
                    div().pt(px(4.)).text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_faint).child("FAVOURITE CHANNELS"),
                );
            }
            for (i, c) in self.iptv_fav_channels.iter().enumerate() {
                let url = c.url.clone();
                favbody = favbody.child(
                    div().id(("src-iptv-fav", i)).flex().flex_row().items_center().gap(px(8.)).py(px(2.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).flex_1().min_w(px(0.)).child(c.name.clone()))
                        .child(
                            div().id(("src-iptv-fav-play", i)).px(px(10.)).py(px(3.)).rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg3).border_1().border_color(t.border).text_size(px(theme::TEXT_TAG)).text_color(t.text)
                                .cursor_pointer().hover(|s| s.border_color(t.accent).text_color(t.accent))
                                .on_click(cx.listener(move |this, _, _, cx| this.play_path(url.clone(), cx)))
                                .child("▶"),
                        ),
                );
            }
        }
        col = col.child(self.src_section("FAVOURITES", favbody.into_any_element()));

        // Add-list (gated through iptv_load_*_gated: WriteGate + pre-write backup).
        let gate_open = writes::WriteGate::from_env().is_allowed();
        let add = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(self.source_field(SourceField::IptvUrl, &self.iptv_add_url, "M3U / Xtream URL", window, cx))
                    .child(self.src_button(("src-iptv-add-url", 0), "+ Add list from URL".into(), cx, |this, cx| {
                        let u = this.iptv_add_url.clone();
                        this.iptv_add(true, u, cx)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(self.source_field(SourceField::IptvFile, &self.iptv_add_file, "path to a local .m3u file", window, cx))
                    .child(self.src_button(("src-iptv-add-file", 0), "Add from file".into(), cx, |this, cx| {
                        let f = this.iptv_add_file.clone();
                        this.iptv_add(false, f, cx)
                    })),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(t.text_faint)
                    .child(if gate_open {
                        "Adding downloads the list and writes iptv_sources / iptv_channels through the write gate (pre-write backup of hub.db)."
                    } else {
                        "Adding needs GALAHUB_ALLOW_WRITES=1 and a restart — this build holds hub.db read-only."
                    }),
            );
        col = col.child(self.src_section("ADD A LIST", add.into_any_element()));
        col.into_any_element()
    }

    // ── Twitch page ──────────────────────────────────────────────────────────

    fn twitch_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let gate_open = writes::WriteGate::from_env().is_allowed();
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));

        // Favourites list.
        let mut body = div().flex().flex_col().gap(px(6.)).w(relative(1.));
        match &self.twitch_favs {
            Err(e) => body = body.child(self.src_empty(&format!("Twitch favourites unreadable — {e}"))),
            Ok(favs) if favs.is_empty() => {
                body = body.child(self.src_empty("No Twitch favourites yet — add a channel below."))
            }
            Ok(favs) => {
                for (i, f) in favs.clone().into_iter().enumerate() {
                    let channel = f.channel.clone();
                    body = body.child(
                        div()
                            .id(("src-twitch-fav", i))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .py(px(3.))
                            .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).flex_1().min_w(px(0.)).child(channel.clone()))
                            .when(gate_open, |d| {
                                let rem = channel.clone();
                                d.child(
                                    div()
                                        .id(("src-twitch-rm", i))
                                        .px(px(9.))
                                        .py(px(3.))
                                        .rounded(px(theme::RADIUS_PILL))
                                        .bg(t.bg3)
                                        .border_1()
                                        .border_color(t.border)
                                        .text_size(px(theme::TEXT_TAG))
                                        .text_color(t.text_dim)
                                        .cursor_pointer()
                                        .hover(|s| s.border_color(t.danger).text_color(t.danger))
                                        .on_click(cx.listener(move |this, _, _, cx| this.twitch_write(false, rem.clone(), cx)))
                                        .child("Remove"),
                                )
                            })
                            .when(!gate_open, |d| {
                                d.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("read-only"))
                            }),
                    );
                }
            }
        }
        col = col.child(self.src_section("FAVOURITES", body.into_any_element()));

        // Add a channel (gated).
        let add_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(self.source_field(SourceField::TwitchChannel, &self.twitch_add, "channel or @handle", window, cx))
            .child(self.src_button(("src-twitch-add", 0), "Add".into(), cx, |this, cx| {
                let ch = this.twitch_add.clone();
                this.twitch_write(true, ch, cx);
            }));
        let gate_line = if gate_open {
            "Adding/removing a favourite opens a short-lived read-write hub.db connection and writes \
             the twitch_favorites table (no pre-write backup — the core twitch API takes a Connection, \
             not the WriteGate path)."
        } else {
            "Adding/removing needs GALAHUB_ALLOW_WRITES=1 and a restart — this build holds hub.db read-only."
        };
        col = col.child(self.src_section(
            "ADD A CHANNEL",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(add_row)
                .child(div().text_size(px(10.)).text_color(t.text_faint).child(gate_line))
                .into_any_element(),
        ));

        // Top streams (click-only).
        let mut top = div().flex().flex_col().gap(px(6.)).w(relative(1.)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(self.src_button(("src-twitch-top", 0), "Load top streams".into(), cx, |this, cx| {
                    this.run_twitch_top(cx)
                }))
                .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("no network at startup — click-only")),
        );
        if let Some(top_res) = &self.twitch_top {
            top = top
                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text_dim).child(top_res.message.clone()))
                .child(if top_res.available {
                    self.src_badge(format!("{} streams", top_res.items.len()), true)
                } else {
                    self.src_badge("not available".into(), false)
                });
        }
        col = col.child(self.src_section("TOP STREAMS (CLICK-ONLY)", top.into_any_element()));
        col.into_any_element()
    }

    // ── Pluto page ───────────────────────────────────────────────────────────

    fn pluto_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));
        let load = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(self.src_button(("src-pluto-load", 0), "Load channels".into(), cx, |this, cx| {
                this.load_pluto(cx)
            }))
            .when(self.pluto_loading, |d| {
                d.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("loading…"))
            })
            .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("click-only network fetch"));
        col = col.child(self.src_section("CHANNELS", load.into_any_element()));

        let mut list = div().flex().flex_col().gap(px(4.)).w(relative(1.));
        match &self.pluto_channels {
            None => list = list.child(self.src_empty(sources_ui::NOT_PROBED)),
            Some(Err(e)) => list = list.child(self.src_empty(&format!("Pluto TV load failed — {e}"))),
            Some(Ok(chans)) if chans.is_empty() => {
                list = list.child(self.src_empty("Pluto TV returned no channels."))
            }
            Some(Ok(chans)) => {
                for (i, ch) in chans.clone().into_iter().enumerate() {
                    let url = ch.stream_url.clone();
                    let current = ch.current.as_ref().map(|c| c.title.clone()).unwrap_or_default();
                    let mut row = div()
                        .id(("src-pluto-ch", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .py(px(3.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .flex_1()
                                .min_w(px(0.))
                                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).overflow_hidden().child(format!("{}  ·  ch {}", ch.name, ch.number)))
                                .child(div().text_size(px(10.)).text_color(t.text_faint).overflow_hidden().child(if current.is_empty() { "schedule not available".into() } else { current })),
                        );
                    if sources_ui::is_direct_url(url.as_deref()) {
                        let u = url.clone().unwrap_or_default();
                        row = row.child(
                            div()
                                .id(("src-pluto-play", i))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .text_size(px(theme::TEXT_TAG))
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, _, cx| this.play_path(u.clone(), cx)))
                                .child("▶"),
                        );
                    } else {
                        row = row.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("no stream"));
                    }
                    list = list.child(row);
                }
            }
        }
        col = col.child(self.src_section("LOADED CHANNELS", list.into_any_element()));
        col.into_any_element()
    }

    // ── Archive.org page ─────────────────────────────────────────────────────

    fn archive_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));
        let search = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(self.source_field(SourceField::ArchiveQuery, &self.archive_query, "search archive.org", window, cx))
            .child(self.src_button(("src-archive-run", 0), "Search".into(), cx, |this, cx| this.run_archive(cx)))
            .when(self.archive_loading, |d| {
                d.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("searching…"))
            });
        col = col.child(self.src_section(
            "SEARCH (CLICK-ONLY)",
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(search)
                .child(div().text_size(px(10.)).text_color(t.text_faint).child("Keyless archive.org advanced search — real results, nothing fabricated."))
                .into_any_element(),
        ));

        let mut list = div().flex().flex_col().gap(px(4.)).w(relative(1.));
        match &self.archive_results {
            None => list = list.child(self.src_empty("No search yet — type a query and submit.")),
            Some(Err(e)) => list = list.child(self.src_empty(&format!("Archive.org search failed — {e}"))),
            Some(Ok(res)) if res.items.is_empty() => {
                list = list.child(self.src_empty("No archive.org results for that query."))
            }
            Some(Ok(res)) => {
                list = list.child(div().text_size(px(10.)).text_color(t.text_faint).child(format!("{} results · {} shown", res.total, res.items.len())));
                for (i, it) in res.items.iter().enumerate() {
                    let ident = it.identifier.clone();
                    let year = it.year.map(|y| y.to_string()).unwrap_or_default();
                    let meta = if year.is_empty() { it.mediatype.clone() } else { format!("{} · {}", it.mediatype, year) };
                    list = list.child(
                        div()
                            .id(("src-archive-item", i))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.))
                            .p(px(10.))
                            .rounded(px(theme::RADIUS_CARD))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).overflow_hidden().child(it.title.clone()))
                                    .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(meta)),
                            )
                            .child(
                                div()
                                    .id(("src-archive-resolve", i))
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(theme::RADIUS_PILL))
                                    .bg(t.accent)
                                    .text_color(t.on_accent)
                                    .text_size(px(theme::TEXT_TAG))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(t.accent_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| this.resolve_archive(ident.clone(), cx)))
                                    .child("▶ Resolve & play"),
                            ),
                    );
                }
            }
        }
        col = col.child(self.src_section("RESULTS", list.into_any_element()));
        col.into_any_element()
    }

    // ── NEPU / Movy / Cinejoy pages ──────────────────────────────────────────

    fn nepu_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut rows = div().flex().flex_col().gap(px(4.)).w(relative(1.));
        rows = rows.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Default: "))
                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text_dim).child(nepu::DEFAULT_DOMAIN)),
        );
        rows = rows.child(div().pt(px(4.)).text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_faint).child("KNOWN DOMAINS"));
        for d in nepu::KNOWN_DOMAINS {
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .py(px(2.))
                    .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text_dim).child((*d).to_string()))
                    .child(self.src_badge(sources_ui::NOT_PROBED.into(), false)),
            );
        }
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));
        col = col.child(self.src_section("DOMAINS", rows.into_any_element()));
        col = col.child(self.src_section(
            "BROWSE & RESOLVE",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(self.resolver_block(window, cx))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(t.text_faint)
                        .child(
                            "NEPU sits behind a Cloudflare managed challenge — browse/search/resolve run in \
                             the hidden wry host above. A challenge the host cannot pass surfaces as NEPU's \
                             real error in the note; no fake results are shown.",
                        ),
                )
                .into_any_element(),
        ));
        col.into_any_element()
    }

    fn movy_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut rows = div().flex().flex_col().gap(px(4.)).w(relative(1.));
        for lane in movy::LANES.iter() {
            // A1-02: each lane shows its OWN measured speed (or the honest
            // "no measurement yet") — never the single fastest-lane value.
            let speed = sources_ui::lane_speed_line(&self.speed_samples, "movy", lane);
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .py(px(2.))
                    .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).flex_1().min_w(px(0.)).child((*lane).to_string()))
                    .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(speed)),
            );
        }
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));
        col = col.child(self.src_section("LANES (19)", rows.into_any_element()));
        col = col.child(self.src_section(
            "RESOLVE",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(self.resolver_block(window, cx))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(t.text_faint)
                        .child(
                            "Movy resolves through api.wecollege.net which is Cloudflare-gated — the hidden \
                             wry host above drives it. Movy also needs a numeric TMDB id, which this shell \
                             does not carry for a title-only query, so a title-only resolve reports that \
                             honestly. Lane speeds above come from the real source_speed table.",
                        ),
                )
                .into_any_element(),
        ));
        col.into_any_element()
    }

    fn cinejoy_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let lanes = sources_ui::measured_lanes(&self.speed_samples, "cinejoy");
        let mut rows = div().flex().flex_col().gap(px(4.)).w(relative(1.));
        if lanes.is_empty() {
            rows = rows.child(self.src_empty(
                "No Cinejoy lanes measured yet — the lane list is fetched from api.wing.st on demand \
                 (network, click-only in the reference). Nothing to show.",
            ));
        } else {
            for lane in &lanes {
                rows = rows.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .py(px(2.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).flex_1().min_w(px(0.)).child(lane.clone()))
                        .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(sources_ui::lane_speed_line(&self.speed_samples, "cinejoy", lane))),
                );
            }
        }
        let mut col = div().flex().flex_col().gap(px(12.)).w(relative(1.));
        col = col.child(self.src_section("MEASURED LANES", rows.into_any_element()));
        col = col.child(self.src_section(
            "RESOLVE",
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(self.resolver_block(window, cx))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(t.text_faint)
                        .child(
                            "Cinejoy is tried first (it is HTTP-only, so it needs no page host). The full \
                             Cinejoy resolve — a sealed gateway (enc-dec.app oracle) plus per-server \
                             playlist resolution — runs inside the resolver; a sealed-scheme failure \
                             surfaces its real error. Only real source_speed rows are shown above.",
                        ),
                )
                .into_any_element(),
        ));
        col.into_any_element()
    }

    // ── click-only actions (network only fires here) ─────────────────────────

    /// Stremio resolve (click-only): `stremio::streams` over a fresh read-only
    /// hub.db connection, on a background thread.
    fn run_stremio(&mut self, cx: &mut Context<Self>) {
        let tmdb = self.stremio_tmdb.trim().to_string();
        if tmdb.is_empty() {
            self.source_note = Some("Stremio: enter a TMDB id first.".into());
            cx.notify();
            return;
        }
        if self.stremio_loading {
            return;
        }
        self.stremio_loading = true;
        self.source_note = None;
        cx.notify();
        let dbp = paths::default_db_path();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                match dbp {
                    Err(e) => Err(e),
                    Ok(p) => match db::open_read_only(&p) {
                        Err(e) => Err(e.to_string()),
                        Ok(conn) => stremio::streams(&conn, &tmdb, "movie", None, None),
                    },
                }
            });
            let result = work.await;
            let _ = this.update(cx, |view, cx| {
                view.stremio_loading = false;
                view.stremio_streams = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Read a selected IPTV source's groups + first channel page (read-only).
    fn select_iptv(&mut self, source_id: i64, cx: &mut Context<Self>) {
        self.iptv_sel = Some(source_id);
        match paths::default_db_path().and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string())) {
            Ok(conn) => {
                self.iptv_groups = iptv::iptv_groups(&conn, Some(source_id)).unwrap_or_default();
                self.iptv_channels = iptv::iptv_list_channels(&conn, Some(source_id), None, None, Some(200), Some(0))
                    .map(|p| p.items)
                    .unwrap_or_default();
            }
            Err(e) => {
                self.source_note = Some(format!("IPTV: nothing read — {e}"));
                self.iptv_groups.clear();
                self.iptv_channels.clear();
            }
        }
        cx.notify();
    }

    /// Twitch favourite add/remove through the U7 write gate.
    fn twitch_write(&mut self, add: bool, channel: String, cx: &mut Context<Self>) {
        let channel = channel.trim().to_string();
        if channel.is_empty() {
            self.source_note = Some("Twitch: enter a channel first.".into());
            cx.notify();
            return;
        }
        if !writes::WriteGate::from_env().is_allowed() {
            self.source_note = Some(format!("Twitch favourites: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        // Task item 11: route through the core write session so hub.db is backed
        // up first (twitch::open_db would open read-write with no backup).
        let backed = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match backed {
            Ok((conn, backup)) => {
                let res = if add {
                    twitch::twitch_add_favorite(&conn, &channel).map(|_| "added")
                } else {
                    twitch::twitch_remove_favorite(&conn, &channel).map(|_| "removed")
                };
                let bak = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                match res {
                    Ok(what) => {
                        self.source_note = Some(format!(
                            "Twitch favourite {what}: “{channel}”. hub.db updated (pre-write backup {bak})."
                        ));
                        if add {
                            self.twitch_add.clear();
                        }
                        self.load();
                    }
                    Err(e) => self.source_note = Some(format!("Twitch favourite: nothing written — {e}")),
                }
            }
            Err(e) => self.source_note = Some(format!("Twitch favourite: nothing written — {e}")),
        }
        cx.notify();
    }

    /// Load the live top-streams directory off the UI thread (real network).
    /// Every caller (the `source-twitch` page and the Discover TWITCH tab) goes
    /// through here so the fetch is shared and never blocks the window.
    fn run_twitch_top(&mut self, cx: &mut Context<Self>) {
        if self.twitch_top_loading {
            return;
        }
        self.twitch_top_loading = true;
        self.twitch_tab_note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move { twitch::twitch_top_streams() });
            let top = work.await;
            // Phase 1: show the directory at once.
            let jobs: Vec<(String, String)> = if top.available {
                top.items
                    .iter()
                    .filter(|s| !s.thumbnail.is_empty())
                    .map(|s| (s.login.clone(), s.thumbnail.clone()))
                    .collect()
            } else {
                Vec::new()
            };
            let _ = this.update(cx, |view, cx| {
                view.twitch_top = Some(top);
                view.twitch_top_loading = false;
                cx.notify();
            });
            // Phase 2: fetch each preview to disk (real Twitch CDN bytes) so the
            // grid can render them — the app has no GPUI HTTP client.
            let dir = paths::app_data_dir().map(|d| d.join("twitch-thumb"));
            if let (Some(dir), false) = (dir, jobs.is_empty()) {
                let work = cx.background_spawn(async move {
                    let mut map: HashMap<String, String> = HashMap::new();
                    for (login, url) in jobs {
                        if let Ok(p) = twitch::fetch_thumbnail(&url, &dir, &login) {
                            map.insert(login, p.to_string_lossy().to_string());
                        }
                    }
                    map
                });
                let thumbs = work.await;
                let _ = this.update(cx, |view, cx| {
                    view.twitch_thumbs = thumbs;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The TWITCH tab body: the live top-streams grid, a channel Play/Favourite
    /// input, and the favourites list — all real fields, honest empty/error
    /// states, network work off the UI thread.
    fn render_twitch_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let gate_open = writes::WriteGate::from_env().is_allowed();
        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(12.));

        if let Some(note) = &self.twitch_tab_note {
            col = col.child(self.source_note_bar(note));
        }

        // ── Channel input: Play (resolve + mpv) / Favourite (gated write) ──
        let input = self.twitch_play_field(window, cx);
        let play_btn = self.src_button(("disc-twitch-play", 0), "▶ Play".into(), cx, |this, cx| {
            let ch = this.twitch_play_input.clone();
            this.twitch_resolve_channel(ch, true, cx);
        });
        let fav_btn = self.src_button(("disc-twitch-fav", 0), "★ Favourite".into(), cx, |this, cx| {
            let ch = this.twitch_play_input.clone();
            this.twitch_write(true, ch, cx);
        });
        let input_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(input)
            .child(play_btn)
            .child(fav_btn)
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child("Channel, @handle or URL — resolved live with yt-dlp, played in mpv."),
            );
        col = col.child(self.src_section("OPEN A CHANNEL", input_row.into_any_element()));

        // ── Live top-streams directory ──
        let mut live = div().flex().flex_col().gap(px(10.)).w(relative(1.));
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child("LIVE NOW — TWITCH DIRECTORY"),
            )
            .child(self.src_button(("disc-twitch-reload", 0), "↻ Reload".into(), cx, |this, cx| {
                this.twitch_top = None;
                this.run_twitch_top(cx);
            }))
            .when(self.twitch_top_loading, |d| {
                d.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("loading…"))
            });
        live = live.child(header);
        if let Some(top_res) = self.twitch_top.clone() {
            live = live.child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child(top_res.message.clone()),
            );
            if top_res.available && !top_res.items.is_empty() {
                let mut grid = div().flex().flex_row().flex_wrap().gap(px(10.)).w(relative(1.));
                for (i, s) in top_res.items.iter().enumerate() {
                    grid = grid.child(self.twitch_stream_card(s, i, cx));
                }
                live = live.child(grid);
            }
        } else {
            live = live.child(self.src_empty(
                "No directory loaded yet — press Reload to fetch Twitch's live streams.",
            ));
        }
        col = col.child(self.src_section("TOP STREAMS", live.into_any_element()));

        // ── Live chat (anonymous IRC) ──
        col = col.child(self.render_twitch_chat(window, cx));

        // ── Favourites ──
        let mut favs = div().flex().flex_col().gap(px(6.)).w(relative(1.));
        match &self.twitch_favs {
            Err(e) => {
                favs = favs.child(self.src_empty(&format!("Twitch favourites unreadable — {e}")))
            }
            Ok(list) if list.is_empty() => favs = favs.child(self.src_empty(
                "No favourites yet — add a channel above (★ Favourite) to keep it here.",
            )),
            Ok(list) => {
                for (i, f) in list.clone().into_iter().enumerate() {
                    let channel = f.channel.clone();
                    let login = channel.clone();
                    let probe = self.twitch_probe.get(&login).cloned();
                    let pending = self.twitch_probe_pending.contains(&login);
                    let status = if pending {
                        "checking…".to_string()
                    } else {
                        twitch_ui::probe_label(probe.as_ref())
                    };
                    let status_color = if probe.as_ref().map(|p| p.live).unwrap_or(false) {
                        t.accent
                    } else {
                        t.text_dim
                    };
                    let mut row = div()
                        .id(("disc-twitch-fave", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .py(px(4.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_UI))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text)
                                .child(format!("@{channel}")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_size(px(11.))
                                .text_color(status_color)
                                .child(status),
                        );
                    let play_ch = login.clone();
                    row = row.child(
                        div()
                            .id(("disc-twitch-fplay", i))
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.accent)
                            .text_color(t.on_accent)
                            .text_size(px(theme::TEXT_TAG))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .hover(|s| s.bg(t.accent_hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.twitch_resolve_channel(play_ch.clone(), true, cx)
                            }))
                            .child("▶ Play"),
                    );
                    let chk_ch = login.clone();
                    row = row.child(
                        div()
                            .id(("disc-twitch-fcheck", i))
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.bg3)
                            .border_1()
                            .border_color(t.border)
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_dim)
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.twitch_resolve_channel(chk_ch.clone(), false, cx)
                            }))
                            .child("⟳ Check"),
                    );
                    if gate_open {
                        let rm = login.clone();
                        row = row.child(
                            div()
                                .id(("disc-twitch-frm", i))
                                .px(px(9.))
                                .py(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg3)
                                .border_1()
                                .border_color(t.border)
                                .text_size(px(theme::TEXT_TAG))
                                .text_color(t.text_dim)
                                .cursor_pointer()
                                .hover(|s| s.border_color(t.danger).text_color(t.danger))
                                .on_click(cx.listener(move |this, _, _, cx| this.twitch_write(false, rm.clone(), cx)))
                                .child("✕"),
                        );
                    }
                    favs = favs.child(row);
                }
            }
        }
        col = col.child(self.src_section("FAVOURITES", favs.into_any_element()));

        // ── Commercial breaks / ad probe (honest heuristic) ──
        let mut breaks = div().flex().flex_col().gap(px(8.)).w(relative(1.));
        breaks = breaks.child(
            div()
                .text_size(px(11.))
                .text_color(t.text_dim)
                .child(
                    "Honest detection. Twitch gives an unauthenticated viewer no reliable ad signal, \
                     so this is a heuristic and is always reported as unverified — it samples mpv's \
                     playback timelines and flags a frozen video timeline while audio keeps advancing \
                     (the classic unauthenticated-ad glitch). It can be wrong both ways. The manual \
                     switch always works.",
                ),
        );
        let watching = if self.twitch_current_channel.trim().is_empty() {
            "Watching: — nothing set (Play a channel)".to_string()
        } else {
            format!("Watching: @{}", self.twitch_current_channel)
        };
        let auto_check = self.twitch_ad_auto_check;
        let auto_switch = self.twitch_ad_auto_switch;
        let pending = self.twitch_ad_probe_pending;
        let check_label = if pending { "… checking".to_string() } else { "⟳ Check now".to_string() };
        let ctl_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(10.))
            .child(div().text_size(px(11.)).text_color(t.text_dim).child(watching))
            .child(div().flex_1())
            .child(
                div()
                    .id("disc-twitch-adcheck")
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(if auto_check { t.accent } else { t.text_dim })
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let on = this.twitch_ad_auto_check;
                        this.twitch_set_auto_check(!on, cx)
                    }))
                    .child(if auto_check { "☑ auto-check" } else { "☐ auto-check" }),
            )
            .child(
                div()
                    .id("disc-twitch-adswitch")
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(if auto_switch { t.accent } else { t.text_faint })
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.twitch_ad_auto_check {
                            let on = this.twitch_ad_auto_switch;
                            this.twitch_set_auto_switch(!on, cx);
                        }
                    }))
                    .child(if auto_switch { "☑ auto-switch on suspicion" } else { "☐ auto-switch on suspicion" }),
            )
            .child(self.src_button(("disc-twitch-checknow", 0), check_label, cx, |this, cx| {
                this.twitch_check_ad(cx)
            }));
        breaks = breaks.child(ctl_row);

        let suspected = twitch_ui::ad_suspected(self.twitch_ad_probe.as_ref());
        let detection = twitch_ui::ad_detection_line(self.twitch_ad_probe.as_ref());
        let probe_note = self
            .twitch_ad_probe
            .as_ref()
            .map(|p| p.note.clone())
            .unwrap_or_else(|| "No probe yet.".to_string());
        let mut probe_card = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .max_w(px(720.))
            .p(px(10.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg3)
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(if suspected { t.danger } else { t.text_dim })
                    .font_weight(if suspected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .child(detection),
            )
            .child(div().text_size(px(11.)).text_color(t.text_dim).child(probe_note));
        if let Some(metrics) = self
            .twitch_ad_probe
            .as_ref()
            .and_then(twitch_ui::ad_metrics_line)
        {
            probe_card = probe_card.child(div().text_size(px(11.)).text_color(t.text_faint).child(metrics));
        }
        breaks = breaks.child(probe_card);

        let shorts_field = self.source_field(
            SourceField::TwitchShortsSource,
            &self.twitch_shorts_source,
            "Shorts source (optional) — a /shorts URL, ytsearchN:query, or a playlist URL. Default: a Shorts channel tab.",
            window,
            cx,
        );
        let in_break = self.twitch_in_break;
        let break_channel = self.twitch_break_channel.clone();
        let mut break_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(shorts_field);
        if in_break {
            break_row = break_row.child(self.src_button(("disc-twitch-back", 0), "⏹ Back to stream".into(), cx, |this, cx| {
                let ch = this.twitch_break_channel.clone();
                this.twitch_return_to_stream(ch, cx)
            }));
        } else {
            break_row = break_row.child(self.src_button(("disc-twitch-break", 0), "⏩ Ad break → Shorts".into(), cx, |this, cx| {
                let ch = this.twitch_current_channel.clone();
                this.twitch_enter_break(ch, cx)
            }));
            if self.twitch_current_channel.trim().is_empty() {
                break_row = break_row.child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_faint)
                        .child("Play a channel first to start a break."),
                );
            }
        }
        break_row = break_row.child(self.src_button(("disc-twitch-browse", 0), "Shorts browse".into(), cx, |this, cx| {
            this.run_twitch_shorts(false, cx)
        }));
        breaks = breaks.child(break_row);

        if in_break {
            let elapsed = self.twitch_break_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            let note = self.twitch_break_note.clone().unwrap_or_default();
            let count = self.twitch_shorts.len();
            let idx = self.twitch_short_idx;
            let shown_idx = if count > 0 { idx + 1 } else { 0 };
            let cap_min = twitch_ui::MAX_BREAK_MS / 60_000;
            breaks = breaks.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .p(px(10.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(t.danger)
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(t.text)
                            .child(format!(
                                "AD BREAK — Shorts on the player, returns to @{break_channel} when the queue \
                                 finishes (or after {cap_min} min), or press Back to stream."
                            )),
                    )
                    .child(div().text_size(px(11.)).text_color(t.text_dim).child(format!("elapsed {elapsed}s • {note}")))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(self.src_button(("disc-twitch-next", 0), "⏭ Next Short".into(), cx, |this, cx| {
                                match twitch_ui::next_short_index(this.twitch_short_idx, this.twitch_shorts.len()) {
                                    Some(i) => this.twitch_shorts_play(i, cx),
                                    None => {
                                        let ch = this.twitch_break_channel.clone();
                                        this.twitch_return_to_stream(ch, cx);
                                    }
                                }
                            }))
                            .child(self.src_button(("disc-twitch-back2", 0), "⏹ Back to stream".into(), cx, |this, cx| {
                                let ch = this.twitch_break_channel.clone();
                                this.twitch_return_to_stream(ch, cx)
                            }))
                            .child(div().text_size(px(11.)).text_color(t.text_faint).child(format!("Short {shown_idx}/{count}"))),
                    ),
            );
        }
        col = col.child(self.src_section("COMMERCIAL BREAKS", breaks.into_any_element()));

        // ── Shorts (browse the resolved queue + play one) ──
        let mut shorts_sec = div().flex().flex_col().gap(px(6.)).w(relative(1.));
        if self.twitch_shorts_loading {
            shorts_sec = shorts_sec.child(self.src_empty("Resolving Shorts…"));
        } else if self.twitch_shorts.is_empty() {
            shorts_sec = shorts_sec.child(self.src_empty(
                "No Shorts loaded yet — press “Shorts browse” above to resolve a queue from the source.",
            ));
        } else {
            let count = self.twitch_shorts.len();
            shorts_sec = shorts_sec.child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child(format!("{count} Short(s) resolved — click one to load it into the player.")),
            );
            let mut grid = div().flex().flex_row().flex_wrap().gap(px(8.)).w(relative(1.));
            for (i, item) in self.twitch_shorts.clone().into_iter().enumerate() {
                let title = if item.title.trim().is_empty() {
                    item.id.clone()
                } else {
                    item.title.clone()
                };
                let label = if item.duration > 0.0 {
                    format!("{title} · {:.0}s", item.duration)
                } else {
                    title
                };
                grid = grid.child(
                    div()
                        .id(("disc-twitch-short", i))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg3)
                        .border_1()
                        .border_color(t.border)
                        .max_w(px(320.))
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_size(px(11.))
                        .text_color(t.text)
                        .cursor_pointer()
                        .hover(|s| s.border_color(t.accent))
                        .on_click(cx.listener(move |this, _, _, cx| this.twitch_shorts_play(i, cx)))
                        .child(label),
                );
            }
            shorts_sec = shorts_sec.child(grid);
        }
        col = col.child(self.src_section("SHORTS", shorts_sec.into_any_element()));

        col.into_any_element()
    }

    /// One top-stream card: real preview thumbnail (loaded from Twitch's CDN),
    /// login, game + viewer count, and the stream title. Clicking it plays.
    fn twitch_stream_card(
        &self,
        s: &twitch::TopStream,
        idx: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let login = s.login.clone();
        let meta = twitch_ui::stream_meta(&s.game, s.viewers);
        let title = if s.title.trim().is_empty() {
            "—".to_string()
        } else {
            s.title.clone()
        };
        let mut thumb = div()
            .w(relative(1.))
            .h(px(158.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg3)
            .overflow_hidden();
        let art = self
            .twitch_thumbs
            .get(&s.login)
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_file());
        if let Some(file) = art {
            // Real preview bytes fetched from Twitch's CDN to disk.
            thumb = thumb.child(
                img(file)
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            );
        } else {
            thumb = thumb.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(relative(1.))
                    .h(relative(1.))
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child(if s.thumbnail.is_empty() { "no preview" } else { "preview loading…" }),
            );
        }
        let play_login = login.clone();
        div()
            .id(("disc-twitch-card", idx))
            .flex()
            .flex_col()
            .gap(px(6.))
            .w(px(280.))
            .p(px(8.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .cursor_pointer()
            .hover(|d| d.border_color(t.accent))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.twitch_resolve_channel(play_login.clone(), true, cx)
            }))
            .child(thumb)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_UI))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.accent)
                            .child(format!("@{login}")),
                    )
                    .child(div().flex_1())
                    .child(self.src_badge("● LIVE".into(), true)),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child(meta),
            )
            .child(
                div()
                    .w(relative(1.))
                    .overflow_hidden()
                    .line_clamp(2)
                    .text_ellipsis()
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(title),
            )
            .into_any_element()
    }

    /// The TWITCH tab's channel input (a real text field with its own focus).
    fn twitch_play_field(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let focus = self.twitch_play_focus.clone();
        let focused = focus.is_focused(window);
        let empty = self.twitch_play_input.is_empty();
        let shown = if empty {
            "channel or @handle".to_string()
        } else {
            self.twitch_play_input.clone()
        };
        div()
            .id("disc-twitch-input")
            .track_focus(&focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(280.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(if empty { t.text_faint } else { t.text })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.twitch_play_focus.clone(), cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "enter" {
                    let ch = this.twitch_play_input.clone();
                    this.twitch_resolve_channel(ch, true, cx);
                    return;
                }
                if edit_line(&mut this.twitch_play_input, ev) {
                    cx.notify();
                }
            }))
            .child(shown)
            .into_any_element()
    }

    /// The CHAT panel body: connection status, a channel input, and the
    /// scrollable message list (newest at the bottom).
    fn render_twitch_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let status = self.tw_chat_status.clone();
        let chip_color = match &status {
            ChatStatus::Connected { .. } => t.ok,
            ChatStatus::Disconnected { .. } => t.danger,
            _ => t.accent,
        };
        let status_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(
                div()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg4)
                    .text_color(chip_color)
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(status.label()),
            )
            .child(div().text_size(px(11.)).text_color(t.text_dim).child(status.detail()))
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_faint)
                    .child(twitch_ui::chatters_label(self.tw_chat_chatters)),
            );

        let mut body = div().flex().flex_col().gap(px(8.)).w(relative(1.)).child(status_row);
        if let Some(note) = &self.tw_chat_note {
            body = body.child(div().text_size(px(11.)).text_color(t.text_faint).child(note.clone()));
        }

        // Channel input + Join.
        let field = self.twitch_chat_field(window, cx);
        let join_btn = self.src_button(
            ("disc-twitch-chatjoin", 0),
            "Join chat".into(),
            cx,
            |this, cx| this.twitch_chat_set_channel(cx),
        );
        let input_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(field)
            .child(join_btn)
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child("Anonymous, read-only (justinfan) — no login. Follows the played channel."),
            );
        body = body.child(input_row);

        // Message list (newest at the bottom, auto-scrolled).
        let mut list = div()
            .id("disc-twitch-chat-list")
            .flex()
            .flex_col()
            .gap(px(2.))
            .w(relative(1.))
            .h(px(260.))
            .p(px(8.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg)
            .border_1()
            .border_color(t.border)
            .overflow_y_scroll()
            .track_scroll(&self.tw_chat_scroll);
        if self.tw_chat_log.is_empty() {
            list = list.child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_faint)
                    .child("No messages yet — join a channel's chat to see it live."),
            );
        } else {
            for (i, m) in self.tw_chat_log.iter().enumerate() {
                let name_color = hex_to_rgb(&irc::user_color(&m.login, m.color.as_deref()));
                let prefix = twitch_ui::badge_prefix(&m.badges);
                let display = if m.display.trim().is_empty() {
                    m.login.clone()
                } else {
                    m.display.clone()
                };
                list = list.child(
                    div()
                        .id(("disc-twitch-chatmsg", i))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(4.))
                        .text_size(px(11.5))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(name_color)
                                .child(format!("{prefix}{display}:")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_color(t.text)
                                .child(m.text.clone()),
                        ),
                );
            }
        }
        body = body.child(list);

        self.src_section("CHAT", body.into_any_element())
    }

    /// The CHAT panel's channel input field (Enter / the Join button switches
    /// the joined channel).
    fn twitch_chat_field(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let focus = self.tw_chat_input_focus.clone();
        let focused = focus.is_focused(window);
        let empty = self.tw_chat_channel_input.is_empty();
        let shown = if empty {
            "channel".to_string()
        } else {
            self.tw_chat_channel_input.clone()
        };
        div()
            .id("disc-twitch-chat-input")
            .track_focus(&focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(200.))
            .h(px(28.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(if empty { t.text_faint } else { t.text })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.tw_chat_input_focus.clone(), cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "enter" {
                    this.twitch_chat_set_channel(cx);
                    return;
                }
                if edit_line(&mut this.tw_chat_channel_input, ev) {
                    cx.notify();
                }
            }))
            .child(shown)
            .into_any_element()
    }

    /// Resolve a channel off the UI thread; when `play`, load the winner into
    /// mpv (with the resolver headers), otherwise just record the probe result.
    fn twitch_resolve_channel(&mut self, channel: String, play: bool, cx: &mut Context<Self>) {
        let ch = channel.trim().to_string();
        if ch.is_empty() {
            self.twitch_tab_note = Some(if play {
                "Twitch: enter a channel first.".into()
            } else {
                "Twitch: enter a channel to check.".into()
            });
            cx.notify();
            return;
        }
        let (_, login) = twitch::normalize(&ch);
        let key = if login.is_empty() { ch.clone() } else { login.clone() };
        if !self.twitch_probe_pending.insert(key.clone()) {
            return; // already probing this channel
        }
        self.twitch_tab_note = Some(if play {
            format!("Resolving Twitch channel “{ch}”…")
        } else {
            format!("Checking @{key}…")
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ch2 = ch.clone();
            let work = cx.background_spawn(async move { twitch::twitch_resolve(&ch2) });
            let res = work.await;
            let _ = this.update(cx, |view, cx| {
                view.twitch_probe_finished(key, res, play, cx);
            });
        })
        .detach();
    }

    /// Main-thread completion of a channel resolve. Records the probe, and on a
    /// Play loads the stream (with yt-dlp's `http_headers`) into mpv.
    fn twitch_probe_finished(
        &mut self,
        key: String,
        res: Result<twitch::TwitchResolve, String>,
        play: bool,
        cx: &mut Context<Self>,
    ) {
        self.twitch_probe_pending.remove(&key);
        match res {
            Ok(r) => {
                let note = twitch_ui::resolve_note(&r);
                let store_key = if r.login.is_empty() { key.clone() } else { r.login.clone() };
                let url = r.url.clone();
                let headers = r.headers.clone();
                let title = if r.title.trim().is_empty() {
                    format!("@{store_key}")
                } else {
                    r.title.clone()
                };
                self.twitch_probe.insert(store_key.clone(), r);
                if play {
                    match url {
                        Some(u) => {
                            self.twitch_tab_note = Some(note.clone());
                            // The channel now on the player — what an ad break returns to.
                            self.twitch_current_channel = store_key.clone();
                            // Chat follows playback: join the channel's chat.
                            self.twitch_chat_join(store_key.clone(), cx);
                            eprintln!("[twitch] PLAY {note} — {u}");
                            self.play_path_with_headers(u, headers, Some(title), cx);
                            return; // play_path already notified
                        }
                        None => self.twitch_tab_note = Some(note),
                    }
                } else {
                    self.twitch_tab_note = Some(note);
                }
            }
            Err(e) => {
                self.twitch_tab_note = Some(format!("Twitch resolve failed: {e}"));
            }
        }
        cx.notify();
    }

    // ── TWITCH tab: live chat (anonymous IRC) ────────────────────────────────
    //
    // The worker (crates/app/src/twitch_chat.rs) owns the socket; these methods
    // start/stop it, drain its events on the UI thread, and keep it in step with
    // what is playing (a Play follows the channel's chat).

    /// Join (or switch to) a channel's chat: stop any existing worker, start a
    /// fresh anonymous worker, and arm the drain timer. No OAuth, read-only.
    fn twitch_chat_join(&mut self, channel: String, cx: &mut Context<Self>) {
        let login = irc::channel_login(&channel);
        if login.is_empty() {
            self.tw_chat_note = Some("Chat: enter a channel to join its chat.".into());
            cx.notify();
            return;
        }
        if login == self.tw_chat_channel && self.tw_chat_rx.is_some() {
            // Already joined to this channel — just make sure the loop runs.
            self.ensure_twitch_chat_timer(cx);
            return;
        }
        // Stop the previous worker before starting the new one.
        if let Some(stop) = &self.tw_chat_stop {
            stop.store(true, Ordering::Relaxed);
        }
        self.tw_chat_gen = self.tw_chat_gen.wrapping_add(1);
        self.tw_chat_channel = login.clone();
        self.tw_chat_channel_input = login.clone();
        self.tw_chat_log.clear();
        self.tw_chat_chatters = 0;
        self.tw_chat_note = None;
        self.tw_chat_status = ChatStatus::Connecting;
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = twitch_chat::spawn(login.clone(), tx);
        self.tw_chat_rx = Some(rx);
        self.tw_chat_stop = Some(stop);
        self.ensure_twitch_chat_timer(cx);
        cx.notify();
    }

    /// Stop the chat worker with an honest reason (tab left, channel cleared, or
    /// the followed player stopped).
    fn twitch_chat_stop(&mut self, reason: String, cx: &mut Context<Self>) {
        if let Some(stop) = &self.tw_chat_stop {
            stop.store(true, Ordering::Relaxed);
        }
        self.tw_chat_stop = None;
        self.tw_chat_rx = None;
        self.tw_chat_gen = self.tw_chat_gen.wrapping_add(1);
        self.tw_chat_timer_started = false;
        if self.tw_chat_status.is_active() {
            self.tw_chat_status = ChatStatus::Disconnected { reason };
        }
        cx.notify();
    }

    /// Change the chat channel from the panel's input field.
    fn twitch_chat_set_channel(&mut self, cx: &mut Context<Self>) {
        let ch = self.tw_chat_channel_input.trim().to_string();
        if ch.is_empty() {
            self.tw_chat_note = Some("Chat: type a channel name to join its chat.".into());
            cx.notify();
            return;
        }
        self.twitch_chat_join(ch, cx);
    }

    /// Start the chat drain loop once (mirrors the resolver pump / ad timer):
    /// a ~120 ms tick that applies queued worker events on the UI thread and
    /// self-stops when the tab is left / the worker is gone.
    fn ensure_twitch_chat_timer(&mut self, cx: &mut Context<Self>) {
        // Run a loop for the current generation; a channel switch bumps the
        // generation, so the old loop (which then sees a mismatch and exits)
        // must be replaced by a fresh one for the new generation.
        if self.tw_chat_timer_started && self.tw_chat_timer_gen == self.tw_chat_gen {
            return;
        }
        self.tw_chat_timer_started = true;
        self.tw_chat_timer_gen = self.tw_chat_gen;
        let gen_id = self.tw_chat_gen;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.twitch_chat_tick(gen_id, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One chat drain tick. Applies queued events and returns whether the loop
    /// (and the worker) should keep going: it stops when the tab is left, the
    /// followed player stops, or no worker remains.
    fn twitch_chat_tick(&mut self, gen_id: u64, cx: &mut Context<Self>) -> bool {
        if gen_id != self.tw_chat_gen {
            return false;
        }
        if self.tw_chat_rx.is_none() {
            return false;
        }
        // The tab was left — stop the socket.
        if self.discover_tab != DiscoverTab::Twitch {
            self.twitch_chat_stop("Chat stopped — the TWITCH tab is closed.".into(), cx);
            return false;
        }
        // Chat follows playback: once it has joined, stop when the channel we're
        // following is no longer playing (the player stopped).
        let following_current =
            !self.tw_chat_channel.is_empty() && self.tw_chat_channel == self.twitch_current_channel;
        let joined = matches!(self.tw_chat_status, ChatStatus::Connected { .. });
        let player_active = self.player_state.as_ref().map(|s| s.active).unwrap_or(false);
        if following_current && joined && !player_active {
            let ch = self.tw_chat_channel.clone();
            self.twitch_chat_stop(format!("Chat stopped — @{ch} is no longer playing."), cx);
            return false;
        }
        // Drain the worker's events. The receiver is taken out for the loop so
        // `twitch_chat_apply` can borrow `self` mutably, then put back.
        let mut got = false;
        let mut disconnected = false;
        if let Some(rx) = self.tw_chat_rx.take() {
            loop {
                match rx.try_recv() {
                    Ok(ev) => {
                        self.twitch_chat_apply(ev);
                        got = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if !disconnected {
                self.tw_chat_rx = Some(rx);
            }
        }
        if disconnected && self.tw_chat_status.is_active() {
            self.tw_chat_status = ChatStatus::Disconnected {
                reason: "The chat worker ended.".into(),
            };
            got = true;
        }
        if got {
            cx.notify();
        }
        true
    }

    /// Fold one worker event into the view state.
    fn twitch_chat_apply(&mut self, ev: ChatEvent) {
        match ev {
            ChatEvent::Connecting => self.tw_chat_status = ChatStatus::Connecting,
            ChatEvent::Connected { channel } => {
                self.tw_chat_status = ChatStatus::Connected { channel }
            }
            ChatEvent::Retry { reason, secs } => {
                self.tw_chat_status = ChatStatus::Retrying { reason, secs }
            }
            ChatEvent::Message(m) => {
                twitch_ui::push_message(&mut self.tw_chat_log, m);
                // Keep the newest line in view.
                self.tw_chat_scroll.scroll_to_bottom();
            }
            ChatEvent::Notice(n) => self.tw_chat_note = Some(format!("Twitch IRC: {n}")),
            ChatEvent::Chatters(n) => self.tw_chat_chatters = n,
        }
    }

    // ── TWITCH tab: commercial breaks + Shorts ──────────────────────────────

    /// Start the ad/break scheduler if it is not already running. The loop
    /// ticks every 1.5 s and self-stops when there is nothing to do (the tab is
    /// left, auto-check is off, or no channel is playing).
    fn ensure_twitch_ad_timer(&mut self, cx: &mut Context<Self>) {
        if self.twitch_ad_timer_started {
            return;
        }
        self.twitch_ad_timer_started = true;
        self.twitch_ad_gen = self.twitch_ad_gen.wrapping_add(1);
        let gen_id = self.twitch_ad_gen;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(1500))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.twitch_ad_tick(gen_id, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One scheduler tick. Returns whether to keep the loop alive and performs
    /// the work it decides on: progress an active break, or run an auto-check
    /// while a channel is playing.
    fn twitch_ad_tick(&mut self, gen_id: u64, cx: &mut Context<Self>) -> bool {
        if gen_id != self.twitch_ad_gen {
            return false;
        }
        if self.discover_tab != DiscoverTab::Twitch {
            self.twitch_ad_timer_started = false;
            return false;
        }
        if self.twitch_in_break {
            self.twitch_break_progress(cx);
            return true;
        }
        if self.twitch_ad_auto_check && !self.twitch_current_channel.is_empty() {
            self.twitch_check_ad(cx);
            return true;
        }
        // Nothing to schedule right now — stop until re-armed (auto-check
        // toggled on, a break started, or a channel begins playing).
        self.twitch_ad_timer_started = false;
        false
    }

    /// Toggle the "auto-check" option and (re)arm the scheduler so it runs
    /// while a channel is playing.
    fn twitch_set_auto_check(&mut self, on: bool, cx: &mut Context<Self>) {
        self.twitch_ad_auto_check = on;
        if on {
            self.ensure_twitch_ad_timer(cx);
        }
        cx.notify();
    }

    /// Toggle the "auto-switch" option (only meaningful with auto-check on).
    fn twitch_set_auto_switch(&mut self, on: bool, cx: &mut Context<Self>) {
        self.twitch_ad_auto_switch = on;
        cx.notify();
    }

    /// Manual "Check now": take one timeline sample, wait ~0.9 s off the UI
    /// thread, take a second, and score them with the core heuristic. Nothing
    /// blocks the window.
    fn twitch_check_ad(&mut self, cx: &mut Context<Self>) {
        if self.twitch_ad_probe_pending {
            return;
        }
        let s0 = match self.player_ctl.as_mut() {
            Some(ctl) if self.player_state.as_ref().map(|s| s.active).unwrap_or(false) => {
                ctl.twitch_sample()
            }
            _ => {
                self.twitch_tab_note = Some("Ad probe: nothing playing (no active mpv session).".into());
                cx.notify();
                return;
            }
        };
        self.twitch_ad_probe_pending = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(900))
                .await;
            let _ = this.update(cx, |view, cx| {
                let s1 = match view.player_ctl.as_mut() {
                    Some(ctl) => ctl.twitch_sample(),
                    None => empty_play_sample(),
                };
                view.twitch_ad_probe_finished(s0, s1, cx);
            });
        })
        .detach();
    }

    /// Main-thread completion of an ad probe: store it, advance the suspicion
    /// streak, and auto-switch to a break when armed and confirmed.
    fn twitch_ad_probe_finished(
        &mut self,
        s0: twitch::PlaySample,
        s1: twitch::PlaySample,
        cx: &mut Context<Self>,
    ) {
        self.twitch_ad_probe_pending = false;
        let probe = twitch::analyze(&s0, &s1);
        self.twitch_ad_streak = if probe.state == "suspected_ad" {
            self.twitch_ad_streak.saturating_add(1)
        } else {
            0
        };
        let auto = twitch_ui::auto_switch_fires(
            self.twitch_ad_streak,
            self.twitch_ad_auto_switch,
            self.twitch_in_break,
            !self.twitch_current_channel.is_empty(),
        );
        self.twitch_ad_probe = Some(probe);
        if auto {
            self.twitch_ad_streak = 0;
            let ch = self.twitch_current_channel.clone();
            self.twitch_tab_note =
                Some("Heuristic ad suspicion confirmed — switching to Shorts.".into());
            self.twitch_enter_break(ch, cx);
            return;
        }
        cx.notify();
    }

    /// Enter an ad break: resolve Shorts for the given channel and start them.
    fn twitch_enter_break(&mut self, channel: String, cx: &mut Context<Self>) {
        let ch = channel.trim().to_string();
        if ch.is_empty() {
            self.twitch_tab_note = Some("Play a channel first, then start an ad break.".into());
            cx.notify();
            return;
        }
        self.twitch_in_break = true;
        self.twitch_break_channel = ch;
        self.twitch_break_started = Some(Instant::now());
        self.twitch_shorts.clear();
        self.twitch_short_idx = 0;
        self.twitch_break_note = Some("Resolving Shorts…".into());
        self.twitch_tab_note = Some("Ad break — resolving Shorts…".into());
        self.ensure_twitch_ad_timer(cx);
        self.run_twitch_shorts(true, cx);
    }

    /// Leave the break: reset the state and re-resolve/play the channel.
    fn twitch_return_to_stream(&mut self, channel: String, cx: &mut Context<Self>) {
        let ch = channel.trim().to_string();
        self.twitch_in_break = false;
        self.twitch_break_started = None;
        self.twitch_break_note = None;
        if ch.is_empty() {
            self.twitch_tab_note = Some("Ad break ended — no channel to return to.".into());
            cx.notify();
            return;
        }
        self.twitch_tab_note = Some(format!("Ad break ended — returning to {ch}…"));
        cx.notify();
        self.twitch_resolve_channel(ch, true, cx);
    }

    /// Advance / cap an active break: enforce the safety cap, and when the
    /// current Short has ended play the next (or return to the stream).
    fn twitch_break_progress(&mut self, cx: &mut Context<Self>) {
        let elapsed = self
            .twitch_break_started
            .map(|t| t.elapsed().as_millis())
            .unwrap_or(0);
        if twitch_ui::break_capped(elapsed) {
            self.twitch_tab_note =
                Some("Ad break hit its time cap — returning to the stream.".into());
            let ch = self.twitch_break_channel.clone();
            self.twitch_return_to_stream(ch, cx);
            return;
        }
        if self.twitch_shorts_loading {
            return;
        }
        let ended = self
            .player_ctl
            .as_mut()
            .map(|ctl| {
                let s = ctl.twitch_sample();
                s.loaded && (s.eof || (s.duration > 0.0 && s.time_pos >= s.duration - 0.4))
            })
            .unwrap_or(false);
        if !ended {
            return;
        }
        match twitch_ui::next_short_index(self.twitch_short_idx, self.twitch_shorts.len()) {
            Some(i) => self.twitch_shorts_play(i, cx),
            None => {
                let ch = self.twitch_break_channel.clone();
                self.twitch_return_to_stream(ch, cx);
            }
        }
    }

    /// Resolve the Shorts source (off the UI thread) into the list. When
    /// `for_break`, the first Short is started immediately; otherwise it is a
    /// plain browse of the queue.
    fn run_twitch_shorts(&mut self, for_break: bool, cx: &mut Context<Self>) {
        if self.twitch_shorts_loading {
            return;
        }
        self.twitch_shorts_loading = true;
        self.twitch_shorts_for_break = for_break;
        let source = self.twitch_shorts_source.clone();
        if for_break {
            self.twitch_break_note = Some("Resolving Shorts…".into());
        } else {
            self.twitch_tab_note = Some("Resolving Shorts…".into());
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let src = Some(source).filter(|s| !s.trim().is_empty());
                twitch::twitch_shorts_resolve(src, Some(24))
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.twitch_shorts_resolved(res, cx));
        })
        .detach();
    }

    /// Main-thread completion of a Shorts resolve.
    fn twitch_shorts_resolved(
        &mut self,
        res: Result<twitch::ShortsList, String>,
        cx: &mut Context<Self>,
    ) {
        self.twitch_shorts_loading = false;
        match res {
            Ok(list) => {
                let n = list.items.len();
                self.twitch_shorts = list.items;
                self.twitch_short_idx = 0;
                if self.twitch_shorts_for_break {
                    self.twitch_break_note = Some(twitch_ui::shorts_ready_note(n, &list.source));
                    self.twitch_tab_note = Some(format!("Shorts ready ({n}) — playing."));
                } else {
                    self.twitch_tab_note = Some(format!("Shorts ready ({n}) from {}.", list.source));
                }
                cx.notify();
                if self.twitch_shorts_for_break {
                    self.twitch_shorts_play(0, cx);
                }
            }
            Err(e) => {
                if self.twitch_shorts_for_break {
                    self.twitch_break_note = None;
                    self.twitch_tab_note = Some(format!("Shorts error: {e}"));
                    cx.notify();
                    let ch = self.twitch_break_channel.clone();
                    self.twitch_return_to_stream(ch, cx);
                } else {
                    self.twitch_tab_note = Some(format!("Shorts error: {e}"));
                    cx.notify();
                }
            }
        }
    }

    /// Load one Short into the player (mpv's ytdl_hook resolves the YouTube URL
    /// with yt-dlp's own headers — pre-resolving does not work). Past the end of
    /// the queue, the break returns to the stream.
    fn twitch_shorts_play(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.twitch_shorts.len() {
            if self.twitch_in_break {
                let ch = self.twitch_break_channel.clone();
                self.twitch_return_to_stream(ch, cx);
            }
            return;
        }
        self.twitch_short_idx = idx;
        let item = self.twitch_shorts[idx].clone();
        let len = self.twitch_shorts.len();
        let title = if item.title.trim().is_empty() {
            item.id.clone()
        } else {
            item.title.clone()
        };
        if self.twitch_in_break {
            self.twitch_break_note = Some(twitch_ui::short_playing_note(idx, len, &item.title));
        }
        self.twitch_tab_note = Some(twitch_ui::short_playing_note(idx, len, &item.title));
        self.play_path_with_headers(item.url.clone(), None, Some(title), cx);
    }

    /// IPTV add through the gated core door (`iptv_load_*_gated`: WriteGate check +
    /// pre-write hub.db backup + the write). Runs on a background thread because
    /// URL loads fetch the playlist over the network.
    fn iptv_add(&mut self, from_url: bool, input: String, cx: &mut Context<Self>) {
        let input = input.trim().to_string();
        if input.is_empty() {
            self.source_note = Some(if from_url {
                "IPTV: enter a playlist URL first.".into()
            } else {
                "IPTV: enter a path to a local .m3u file first.".into()
            });
            cx.notify();
            return;
        }
        if !writes::WriteGate::from_env().is_allowed() {
            self.source_note = Some(sources_ui::IPTV_ADD_READONLY_NOTE.into());
            cx.notify();
            return;
        }
        self.source_note = Some(if from_url {
            "IPTV: loading the playlist and writing hub.db (backup first)…".into()
        } else {
            "IPTV: adding the local list and writing hub.db (backup first)…".into()
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let p = paths::default_db_path().map_err(|e| e.to_string())?;
                let (conn, backup) = writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                    .map_err(|e| e.to_string())?;
                let res = if from_url {
                    iptv::iptv_load_url_gated(&conn, &writes::WriteGate::Allowed, &input, None)
                } else {
                    iptv::iptv_load_file_gated(&conn, &writes::WriteGate::Allowed, &input, None)
                };
                let bak = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                Ok::<_, String>((res, bak))
            });
            let outcome = work.await;
            let _ = this.update(cx, |view, cx| {
                match outcome {
                    Ok((Ok(r), bak)) => {
                        view.source_note = Some(format!(
                            "IPTV list added: “{}” — {} channels (source #{}). hub.db updated (pre-write backup {bak}).",
                            r.name, r.channel_count, r.source_id
                        ));
                        if from_url { view.iptv_add_url.clear(); } else { view.iptv_add_file.clear(); }
                        view.load();
                        if let Some(id) = view.iptv_sel.or(Some(r.source_id)) {
                            view.select_iptv(id, cx);
                        }
                    }
                    Ok((Err(e), _)) => {
                        view.source_note = Some(format!("IPTV list: nothing written — {e}"));
                    }
                    Err(e) => {
                        view.source_note = Some(format!("IPTV list: nothing written — {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Pluto TV channel load (click-only network, background thread).
    fn load_pluto(&mut self, cx: &mut Context<Self>) {
        if self.pluto_loading {
            return;
        }
        self.pluto_loading = true;
        self.source_note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move { plutotv::pluto_channels() });
            let result = work.await;
            let _ = this.update(cx, |view, cx| {
                view.pluto_loading = false;
                view.pluto_channels = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Archive.org search (click-only network, background thread).
    fn run_archive(&mut self, cx: &mut Context<Self>) {
        let q = self.archive_query.trim().to_string();
        if q.is_empty() {
            self.source_note = Some("Archive.org: type a search first.".into());
            cx.notify();
            return;
        }
        if self.archive_loading {
            return;
        }
        self.archive_loading = true;
        self.source_note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move { archiveorg::archiveorg_search(&q, None) });
            let result = work.await;
            let _ = this.update(cx, |view, cx| {
                view.archive_loading = false;
                view.archive_results = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Resolve one archive.org identifier to a direct file URL, then play it
    /// (click-only network, background thread).
    fn resolve_archive(&mut self, identifier: String, cx: &mut Context<Self>) {
        self.source_note = Some(format!("Resolving archive.org/{identifier}…"));
        cx.notify();
        let ident = identifier.clone();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move { archiveorg::archiveorg_resolve(&ident) });
            let result = work.await;
            let _ = this.update(cx, |view, cx| view.finish_archive_play(result, cx));
        })
        .detach();
    }

    /// Apply a finished archive.org resolve: play the direct URL, or an honest
    /// "no playable file" note.
    fn finish_archive_play(&mut self, result: Result<archiveorg::ArchiveResolve, String>, cx: &mut Context<Self>) {
        match result {
            Ok(r) => match r.play_url {
                Some(url) => {
                    let name = r.filename.unwrap_or_default();
                    self.source_note = Some(format!("Playing “{}” ({name}) — direct archive.org file URL.", r.title));
                    self.play_path(url, cx);
                }
                None => {
                    self.source_note = Some(format!(
                        "archive.org “{}”: {}",
                        r.title,
                        r.reason.unwrap_or_else(|| "no playable file".into())
                    ));
                }
            },
            Err(e) => self.source_note = Some(format!("archive.org resolve failed — {e}")),
        }
        cx.notify();
    }

    fn page_heading(&self, title: &'static str, sub: Option<String>) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .pb(px(14.))
            .child(div().text_size(px(22.)).font_weight(FontWeight::BOLD).text_color(t.text).child(title))
            .when_some(sub, |d, s| d.child(div().text_size(px(12.)).text_color(t.text_faint).child(s)))
            .into_any_element()
    }

    /// Rotating movie-showcase banner (H3): real library movie + honest meta
    /// derived from the row only. No art yet (U8 supplies backdrops/posters),
    /// so the right side is a warm navy→gold gradient instead of fake art.
    fn render_showcase(&self, item: &LibraryItem, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let pos = self.showcase.pos();
        let mut meta: Vec<String> = vec![library::badge(item).to_string()];
        if library::has_4k(item) {
            meta.push("4K".into());
        }
        if library::has_hdr(item) {
            meta.push("HDR".into());
        }
        let added = library::fmt_date(item.added_at);
        if !added.is_empty() {
            meta.push(format!("Added {added}"));
        }
        if item.favourite {
            meta.push("★ Favourite".into());
        }
        let mut pills = div().flex().flex_row().items_center().gap(px(6.));
        for m in meta {
            pills = pills.child(
                div()
                    .px(px(9.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg4)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .child(m),
            );
        }

        let mut dots = div().flex().flex_row().items_center().gap(px(5.));
        for i in 0..count {
            let active = i == pos;
            dots = dots.child(
                div()
                    .id(("sc-dot", i))
                    .w(px(if active { 18. } else { 6. }))
                    .h(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(if active { t.accent } else { t.border_strong })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.showcase.jump(i);
                        cx.notify();
                    })),
            );
        }

        let shuffle = div()
            .id("sc-shuffle")
            .ml(px(6.))
            .px(px(10.))
            .py(px(4.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .text_size(px(theme::TEXT_TAG))
            .text_color(t.text)
            .cursor_pointer()
            .hover(|s| s.border_color(t.accent))
            .on_click(cx.listener(|this, _, _, cx| {
                this.showcase.reshuffle(now_seed());
                cx.notify();
            }))
            .child("↻ Shuffle");

        let chevron_style = |active: bool| {
            div()
                .w(px(30.))
                .h(px(30.))
                .rounded(px(theme::RADIUS_PILL))
                .flex()
                .items_center()
                .justify_center()
                .bg(t.bg2)
                .border_1()
                .border_color(t.border)
                .text_color(if active { t.text } else { t.text_faint })
        };
        let prev = chevron_style(true)
            .id("sc-prev")
            .cursor_pointer()
            .hover(|s| s.border_color(t.accent))
            .on_click(cx.listener(|this, _, _, cx| {
                this.showcase.prev();
                cx.notify();
            }))
            .child("‹");
        let next = chevron_style(true)
            .id("sc-next")
            .cursor_pointer()
            .hover(|s| s.border_color(t.accent))
            .on_click(cx.listener(|this, _, _, cx| {
                this.showcase.next();
                cx.notify();
            }))
            .child("›");

        let backdrop = art::backdrop_for(&self.art_keys, &self.art_root, &item.path);
        let scrim = t.bg;
        div()
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .w(relative(1.))
            .h(px(190.))
            .p(px(22.))
            .rounded(px(20.))
            .border_1()
            .border_color(t.border)
            .bg(linear_gradient(
                115.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.accent_soft, 1.),
            ))
            .when_some(backdrop, |d, file| {
                d.child(
                    img(file)
                        .absolute()
                        .top(px(0.))
                        .left(px(0.))
                        .w(relative(1.))
                        .h(relative(1.))
                        .object_fit(ObjectFit::Cover)
                        .image_cache(&self.art_cache),
                )
                .child(
                    // Left-to-right scrim so the title stays readable on art.
                    div()
                        .absolute()
                        .top(px(0.))
                        .left(px(0.))
                        .w(relative(1.))
                        .h(relative(1.))
                        .bg(linear_gradient(
                            90.,
                            linear_color_stop(scrim.opacity(0.92), 0.),
                            linear_color_stop(scrim.opacity(0.0), 1.),
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.accent)
                            .child("FROM YOUR LIBRARY"),
                    )
                    .child(
                        div()
                            .text_size(px(26.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.text)
                            .overflow_hidden()
                            .child(titles::display_title(&item.title)),
                    )
                    .child(pills),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().flex().flex_row().items_center().gap(px(5.)).child(dots).child(shuffle))
                    .child(div().flex().flex_row().items_center().gap(px(6.)).child(prev).child(next)),
            )
            .into_any_element()
    }

    /// The 2:3 poster tile base shared by the Library and Discover walls:
    /// real on-disk art (`img()` through the bounded texture LRU) when the U8a
    /// store holds the file for this path, else the honest gradient +
    /// "no poster yet" placeholder.
    fn poster_tile(&self, path: &str, url: Option<&str>) -> gpui_kit::Div {
        let t = self.theme.clone();
        let base = div()
            .relative()
            .w(relative(1.))
            .aspect_ratio(2. / 3.)
            .bg(linear_gradient(
                160.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.bg2, 1.),
            ));
        match art::poster_for(&self.art_keys, &self.art_root, path)
            .or_else(|| art::local_art_file(&self.art_root, path))
            .or_else(|| url.and_then(|u| art::poster_for_url(&self.art_root, u)))
        {
            Some(file) => base.child(
                img(file)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            ),
            None => base.flex().items_center().justify_center().child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child("no poster yet"),
            ),
        }
    }

    /// Filter chip row (All, Movies, TV, Anime, NEPU, Local files, 4K, HDR,
    /// Unwatched) + an honest "N shown · M in library" count.
    fn render_chips(&self, shown: usize, total: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut row = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (i, chip) in CHIPS.iter().enumerate() {
            let chip = *chip;
            let active = self.chip == chip;
            row = row.child(
                div()
                    .id(("chip", i))
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.chip = chip;
                        cx.notify();
                    }))
                    .child(chip.label()),
            );
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(row)
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child(format!("{shown} shown · {total} in library")),
            )
            .into_any_element()
    }

    /// One poster-wall tile: 2:3 placeholder (U8 adds real art), corner badge,
    /// gold progress bar when `watch_history` has progress, gold outline +
    /// check when selected.
    fn render_card(
        &self,
        item: &LibraryItem,
        progress: Option<&WatchProgress>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let id = item.id;
        // L1/L2: clean the stored title (strip a duplicated quality tail, turn
        // junk filenames/URLs into an honest label).
        let title = titles::display_title(&item.title);
        let badge = library::badge(item);
        let active = self.selected == Some(id);
        let frac = progress.map(|p| p.fraction()).filter(|f| *f > 0.0);
        let watched = progress.map(|p| p.completed).unwrap_or(false);
        let badge_bg = match badge {
            "NEPU" => t.accent_soft,
            "URL" => t.bg4,
            _ => t.bg4,
        };
        let badge_fg = match badge {
            "NEPU" => t.accent,
            _ => t.text_dim,
        };
        let poster = self.poster_tile(
            &item.path,
            self.library_poster_urls.get(&item.path).map(|s| s.as_str()),
        )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(badge_bg)
                    .text_size(px(9.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(badge_fg)
                    .child(badge),
            )
            .when(active, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(8.))
                        .right(px(8.))
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(px(9.))
                        .bg(t.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(t.on_accent)
                        .child("✓"),
                )
            })
            .when(watched, |d| {
                d.child(
                    div()
                        .absolute()
                        .bottom(px(6.))
                        .right(px(8.))
                        .text_size(px(10.))
                        .text_color(t.watched)
                        .child("watched"),
                )
            })
            .when_some(frac, |d, f| {
                d.child(
                    div()
                        .absolute()
                        .bottom(px(0.))
                        .left(px(0.))
                        .right(px(0.))
                        .h(px(3.))
                        .bg(t.bg4)
                        .child(div().w(relative(f)).h(px(3.)).bg(t.accent)),
                )
            })
            // Play affordance (MP3b): spawns/loads the mpv session for this path.
            .child({
                let pp = item.path.clone();
                let pt = item.title.clone();
                div()
                    .id(("card-play", id as usize))
                    .absolute()
                    .bottom(px(8.))
                    .left(px(8.))
                    .w(px(28.))
                    .h(px(28.))
                    .rounded(px(14.))
                    .bg(t.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .text_color(t.on_accent)
                    .cursor_pointer()
                    .hover(|s| s.bg(t.accent_hover))
                    .on_click(cx.listener(move |this, _, window, cx| this.play_target(window, &pp, &pt, cx)))
                    .child("▶")
            });

        div()
            .id(("card", id as usize))
            .flex()
            .flex_col()
            // Fixed 5-across column width (10 px gaps): with `flex_1` a row
            // holding fewer than POSTER_COLS items let one card stretch across
            // the whole wall (a single library item became a full-width tile).
            .flex_none()
            .w(relative(0.192))
            .min_w(px(0.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(if active { t.bg4 } else { t.bg2 })
            .border_1()
            .border_color(if active { t.accent } else { t.border })
            .overflow_hidden()
            .cursor_pointer()
            .hover(|s| s.border_color(t.border_strong))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = Some(id);
                cx.notify();
            }))
            .child(poster)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(12.))
                            .text_color(t.text)
                            // L3: clamp to 2 lines with an ellipsis so a long
                            // junk title cannot draw past the card panel.
                            .line_clamp(2)
                            .text_ellipsis()
                            .child(title),
                    )
                    .child({
                        let fav = item.favourite;
                        let fp = item.path.clone();
                        let ft = item.title.clone();
                        div()
                            .id(("card-fav", id as usize))
                            .flex_none()
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(11.))
                            .bg(if fav { t.accent_soft } else { t.bg })
                            .border_1()
                            .border_color(if fav { t.accent } else { t.border_strong })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .text_color(if fav { t.accent } else { t.text_dim })
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.accent).text_color(t.accent))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_favourite(fp.clone(), ft.clone(), fav, cx);
                            }))
                            .child(if fav { "★" } else { "☆" })
                    }),
            )
            .into_any_element()
    }

    // ── Playlists tab (Library page) ───────────────────────────────────

    /// The Library page's sub-tab strip (`LIBRARY | PLAYLISTS`), matching the
    /// reference Playlists-as-a-Library-tab placement.
    fn render_library_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut row = div().flex().flex_row().items_center().gap(px(8.));
        for (i, tab) in LibraryTab::ALL.iter().enumerate() {
            let tab = *tab;
            let active = self.lib_tab == tab;
            row = row.child(
                div()
                    .id(("lib-tab", i))
                    .px(px(14.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.lib_tab != tab {
                            this.lib_tab = tab;
                            this.playlist_note = None;
                            if tab == LibraryTab::Playlists {
                                this.load();
                            }
                        }
                        cx.notify();
                    }))
                    .child(tab.label()),
            );
        }
        div().flex().flex_row().items_center().child(row).into_any_element()
    }

    /// A pill button for the Playlists tab. `on_click` runs on the main thread;
    /// a disabled button keeps its place but attaches no handler.
    fn pl_btn<F, I>(
        &self,
        id: I,
        label: &str,
        primary: bool,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: F,
    ) -> AnyElement
    where
        F: Fn(&mut Self, &mut Context<Self>) + 'static,
        I: Into<ElementId>,
    {
        let t = self.theme.clone();
        let mut d = div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .px(px(12.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .text_size(px(theme::TEXT_UI))
            .child(label.to_string());
        if enabled {
            d = d.cursor_pointer();
            if primary {
                d = d
                    .bg(t.accent)
                    .text_color(t.on_accent)
                    .font_weight(FontWeight::SEMIBOLD)
                    .hover(|s| s.bg(t.accent_hover));
            } else {
                d = d
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_color(t.text)
                    .hover(|s| s.bg(t.hover_bg).border_color(t.border_strong));
            }
            d = d.on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)));
        } else {
            d = d
                .bg(t.bg3)
                .border_1()
                .border_color(t.border)
                .text_color(t.text_faint);
        }
        d.into_any_element()
    }

    /// A single-line text field for the Playlists tab (Enter submits).
    fn pl_text_input(
        &self,
        window: &Window,
        id: &'static str,
        field: PlaylistField,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let focus = self.pl_focus(field).clone();
        let focused = focus.is_focused(window);
        let value = self.pl_buf(field).to_string();
        let empty = value.is_empty();
        let shown = if empty {
            playlists_ui::placeholder(field).to_string()
        } else {
            value
        };
        div()
            .id(id)
            .track_focus(&focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(width))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(if empty { t.text_faint } else { t.text })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.pl_focus(field).clone(), cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "enter" {
                    this.playlist_submit(field, cx);
                    return;
                }
                if this.playlist_field_edit(field, ev) {
                    cx.notify();
                }
            }))
            .child(shown)
            .into_any_element()
    }

    fn pl_focus(&self, field: PlaylistField) -> &FocusHandle {
        match field {
            PlaylistField::New => &self.playlist_new_focus,
            PlaylistField::Add => &self.playlist_add_focus,
            PlaylistField::Import => &self.playlist_import_focus,
            PlaylistField::Export => &self.playlist_export_focus,
        }
    }

    fn pl_buf(&self, field: PlaylistField) -> &str {
        match field {
            PlaylistField::New => &self.playlist_new,
            PlaylistField::Add => &self.playlist_add,
            PlaylistField::Import => &self.playlist_import,
            PlaylistField::Export => &self.playlist_export,
        }
    }

    fn pl_buf_mut(&mut self, field: PlaylistField) -> &mut String {
        match field {
            PlaylistField::New => &mut self.playlist_new,
            PlaylistField::Add => &mut self.playlist_add,
            PlaylistField::Import => &mut self.playlist_import,
            PlaylistField::Export => &mut self.playlist_export,
        }
    }

    /// Edit a Playlists-tab buffer from a key event (the same rules as the
    /// top-strip search field, but a longer cap for file paths).
    fn playlist_field_edit(&mut self, field: PlaylistField, ev: &KeyDownEvent) -> bool {
        let cap = match field {
            PlaylistField::New => 64,
            _ => 400,
        };
        let ks = &ev.keystroke;
        let buf = self.pl_buf_mut(field);
        match ks.key.as_str() {
            "backspace" => buf.pop().is_some(),
            "escape" => {
                if buf.is_empty() {
                    false
                } else {
                    buf.clear();
                    true
                }
            }
            "enter" | "tab" | "up" | "down" | "left" | "right" | "home" | "end" | "delete" => false,
            "space" => {
                if !ks.modifiers.control && !ks.modifiers.alt && buf.chars().count() < cap {
                    buf.push(' ');
                    true
                } else {
                    false
                }
            }
            _ => {
                if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                    let typed = ks.key_char.as_deref().or_else(|| {
                        if ks.key.chars().count() == 1 {
                            Some(ks.key.as_str())
                        } else {
                            None
                        }
                    });
                    if let Some(s) = typed {
                        if buf.chars().count() < cap && !s.chars().any(|c| c.is_control()) {
                            buf.push_str(s);
                            return true;
                        }
                    }
                }
                false
            }
        }
    }

    /// Enter in a Playlists-tab field dispatches the matching action.
    fn playlist_submit(&mut self, field: PlaylistField, cx: &mut Context<Self>) {
        match field {
            PlaylistField::New => self.playlist_create(cx),
            PlaylistField::Add => self.playlist_add(cx),
            PlaylistField::Import => self.playlist_import(cx),
            PlaylistField::Export => self.playlist_export(cx),
        }
    }

    /// The body of the Playlists tab: a playlist list + the selected detail
    /// (reference `Playlists.tsx` two-pane layout).
    fn render_playlists_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut col = div().flex().flex_col().flex_1().min_h(px(0.)).gap(px(12.));

        let count = match &self.playlists {
            Ok(v) => v.len(),
            Err(_) => 0,
        };
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(div().text_size(px(18.)).font_weight(FontWeight::BOLD).text_color(t.text).child("Playlists"))
                .child(
                    div()
                        .text_size(px(theme::TEXT_TAG))
                        .text_color(t.text_faint)
                        .child(playlists_ui::header_label(count)),
                ),
        );

        // A persistent honest line when the write gate is closed (nothing can be
        // created / added / removed until it is opened).
        if !writes::WriteGate::from_env().is_allowed() {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(11.5))
                    .text_color(t.text_dim)
                    .child(playlists_ui::gate_note()),
            );
        }

        // Create row: name input + Create.
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(8.))
                .child(self.pl_text_input(window, "pl-new", PlaylistField::New, 240., cx))
                .child(self.pl_btn("pl-create", "Create", true, true, cx, |this, cx| this.playlist_create(cx))),
        );

        // Import row: path input + Import.
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(8.))
                .child(self.pl_text_input(window, "pl-import", PlaylistField::Import, 320., cx))
                .child(self.pl_btn("pl-import-btn", "Import…", false, true, cx, |this, cx| this.playlist_import(cx))),
        );

        // Action note / error (reference `.mh-pl-status` / `.mh-pl-error`).
        if let Some(note) = self.playlist_note.clone() {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note),
            );
        }

        // Playlist list (left) — the read error, an honest empty state, or rows.
        let list: AnyElement = {
            let mut l = div()
                .id("pl-list")
                .flex()
                .flex_col()
                .gap(px(6.))
                .w(px(280.))
                .flex_none()
                .h(relative(1.))
                .min_h(px(0.))
                .overflow_y_scroll();
            match &self.playlists {
                Err(e) => {
                    l = l.child(self.src_empty(&format!("Could not read playlists: {e}")));
                }
                Ok(v) if v.is_empty() => {
                    l = l.child(self.src_empty(playlists_ui::no_playlists_label()));
                }
                Ok(v) => {
                    for (i, p) in v.iter().enumerate() {
                        let id = p.id;
                        let active = self.playlist_sel == Some(id);
                        let name = p.name.clone();
                        let count = p.count;
                        l = l.child(
                            div()
                                .id(("pl-row", i))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .px(px(12.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .cursor_pointer()
                                .when(active, |d| {
                                    d.bg(t.accent_soft).border_1().border_color(t.accent).text_color(t.text)
                                })
                                .when(!active, |d| {
                                    d.bg(t.bg2)
                                        .border_1()
                                        .border_color(t.border)
                                        .text_color(t.text_dim)
                                        .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| this.playlist_select(id, cx)))
                                .child(div().overflow_hidden().child(name))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(theme::TEXT_TAG))
                                        .text_color(t.text_faint)
                                        .child(playlists_ui::items_label(count as usize)),
                                ),
                        );
                    }
                }
            }
            l.into_any_element()
        };

        // Detail (right): the selected playlist's head, add row and items.
        let sel = self
            .playlist_sel
            .and_then(|id| self.playlists.as_ref().ok().and_then(|v| v.iter().find(|p| p.id == id).cloned()));

        let detail: AnyElement = match sel {
            None => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(self.src_empty(playlists_ui::select_label()))
                .into_any_element(),
            Some(sel) => {
                let sel_name = sel.name.clone();
                let n_items = self.playlist_items.len();
                let mut d = div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .h(relative(1.))
                    .min_h(px(0.))
                    .gap(px(10.));

                // Head: name + Play / Export / Delete.
                d = d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_size(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text)
                                .child(sel_name.clone()),
                        )
                        .child(self.pl_btn("pl-play", "▶ Play", true, n_items > 0, cx, |this, cx| {
                            this.playlist_play(cx)
                        }))
                        .child(self.pl_btn("pl-export", "Export…", false, n_items > 0, cx, |this, cx| {
                            this.playlist_export(cx)
                        }))
                        .child(self.pl_btn("pl-delete", "Delete", false, true, cx, |this, cx| {
                            this.playlist_delete(cx)
                        })),
                );

                // Export path field (blank = default location).
                d = d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(self.pl_text_input(window, "pl-export-path", PlaylistField::Export, 320., cx)),
                );

                // Add row: path/URL input + Add.
                d = d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(self.pl_text_input(window, "pl-add", PlaylistField::Add, 320., cx))
                        .child(self.pl_btn("pl-add-btn", "Add", false, true, cx, |this, cx| this.playlist_add(cx))),
                );

                // Items.
                if n_items == 0 {
                    d = d.child(self.src_empty(playlists_ui::empty_playlist_label()));
                } else {
                    let mut items = div()
                        .id("pl-items")
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll();
                    for (i, it) in self.playlist_items.iter().enumerate() {
                        let item_id = it.id;
                        let up = it.position - 1;
                        let down = it.position + 1;
                        let is_first = i == 0;
                        let is_last = i + 1 == n_items;
                        let path = it.path.clone();
                        let title = it.title.clone();
                        let kind = it.kind.clone();
                        let pos = i + 1;
                        items = items.child(
                            div()
                                .id(("pl-item", i))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .px(px(12.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .bg(t.bg2)
                                .border_1()
                                .border_color(t.border)
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(20.))
                                        .text_size(px(theme::TEXT_TAG))
                                        .text_color(t.text_faint)
                                        .child(format!("{pos}")),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .text_color(t.text)
                                                .child(title),
                                        )
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .text_size(px(theme::TEXT_TAG))
                                                .text_color(t.text_faint)
                                                .child(path),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .px(px(8.))
                                        .py(px(2.))
                                        .rounded(px(theme::RADIUS_PILL))
                                        .bg(t.bg3)
                                        .text_size(px(theme::TEXT_TAG))
                                        .text_color(t.text_dim)
                                        .child(playlists_ui::kind_label(&kind)),
                                )
                                .child(self.pl_btn(
                                    ("pl-up", i),
                                    "↑",
                                    false,
                                    !is_first,
                                    cx,
                                    move |this, cx| this.playlist_move_item(item_id, up, true, cx),
                                ))
                                .child(self.pl_btn(
                                    ("pl-down", i),
                                    "↓",
                                    false,
                                    !is_last,
                                    cx,
                                    move |this, cx| this.playlist_move_item(item_id, down, false, cx),
                                ))
                                .child(self.pl_btn(
                                    ("pl-rm", i),
                                    "✕",
                                    false,
                                    true,
                                    cx,
                                    move |this, cx| this.playlist_remove_item(item_id, cx),
                                )),
                        );
                    }
                    d = d.child(items);
                }
                d.into_any_element()
            }
        };

        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(16.))
                .flex_1()
                .min_h(px(0.))
                .child(list)
                .child(detail),
        );
        col.into_any_element()
    }

    /// Select a playlist in the Playlists tab (reloads its items).
    fn playlist_select(&mut self, id: i64, cx: &mut Context<Self>) {
        self.playlist_sel = Some(id);
        self.playlist_note = None;
        self.load();
        cx.notify();
    }

    /// Create a playlist (gated; reloads the tab).
    fn playlist_create(&mut self, cx: &mut Context<Self>) {
        let name = self.playlist_new.trim().to_string();
        if name.is_empty() {
            self.playlist_note = Some("Enter a playlist name first.".into());
            cx.notify();
            return;
        }
        if !writes::WriteGate::from_env().is_allowed() {
            self.playlist_note = Some(playlists_ui::gate_note().into());
            cx.notify();
            return;
        }
        let opened = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match opened {
            Ok((conn, _backup)) => match playlists::create_playlist_gated(&conn, &writes::WriteGate::Allowed, &name) {
                Ok(pl) => {
                    self.playlist_new.clear();
                    self.playlist_note = Some(playlists_ui::created_note(&pl.name));
                    self.playlist_sel = Some(pl.id);
                    self.load();
                }
                Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
            },
            Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
        }
        cx.notify();
    }

    /// Add a path/URL to the selected playlist (gated; reloads the tab).
    fn playlist_add(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.playlist_sel else {
            self.playlist_note = Some("Select a playlist first.".into());
            cx.notify();
            return;
        };
        let path = self.playlist_add.trim().to_string();
        if path.is_empty() {
            self.playlist_note = Some("Enter a path or URL first.".into());
            cx.notify();
            return;
        }
        if !writes::WriteGate::from_env().is_allowed() {
            self.playlist_note = Some(playlists_ui::gate_note().into());
            cx.notify();
            return;
        }
        let kind = playlists::derive_kind(&path);
        let opened = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match opened {
            Ok((conn, _backup)) => {
                match playlists::add_to_playlist_gated(&conn, &writes::WriteGate::Allowed, id, &path, "", "") {
                    Ok(_) => {
                        self.playlist_add.clear();
                        self.playlist_note = Some(playlists_ui::added_note(kind, &path));
                        self.load();
                    }
                    Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
                }
            }
            Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
        }
        cx.notify();
    }

    /// Remove an item from the selected playlist (gated; reloads the tab).
    fn playlist_remove_item(&mut self, item_id: i64, cx: &mut Context<Self>) {
        let Some(id) = self.playlist_sel else { return };
        if !writes::WriteGate::from_env().is_allowed() {
            self.playlist_note = Some(playlists_ui::gate_note().into());
            cx.notify();
            return;
        }
        let opened = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match opened {
            Ok((conn, _backup)) => {
                match playlists::remove_from_playlist_gated(&conn, &writes::WriteGate::Allowed, id, item_id) {
                    Ok(()) => {
                        self.playlist_note = Some(playlists_ui::removed_note().into());
                        self.load();
                    }
                    Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
                }
            }
            Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
        }
        cx.notify();
    }

    /// Move an item up/down the selected playlist (gated; reloads the tab).
    fn playlist_move_item(&mut self, item_id: i64, new_position: i64, up: bool, cx: &mut Context<Self>) {
        let Some(id) = self.playlist_sel else { return };
        if !writes::WriteGate::from_env().is_allowed() {
            self.playlist_note = Some(playlists_ui::gate_note().into());
            cx.notify();
            return;
        }
        let opened = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match opened {
            Ok((conn, _backup)) => {
                match playlists::move_playlist_item_gated(
                    &conn,
                    &writes::WriteGate::Allowed,
                    id,
                    item_id,
                    new_position,
                ) {
                    Ok(()) => {
                        self.playlist_note = Some(playlists_ui::moved_note(up).into());
                        self.load();
                    }
                    Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
                }
            }
            Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
        }
        cx.notify();
    }

    /// Delete the selected playlist (gated; reloads the tab).
    fn playlist_delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.playlist_sel else {
            self.playlist_note = Some("Select a playlist first.".into());
            cx.notify();
            return;
        };
        if !writes::WriteGate::from_env().is_allowed() {
            self.playlist_note = Some(playlists_ui::gate_note().into());
            cx.notify();
            return;
        }
        let opened = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match opened {
            Ok((conn, _backup)) => {
                match playlists::delete_playlist_gated(&conn, &writes::WriteGate::Allowed, id) {
                    Ok(()) => {
                        self.playlist_sel = None;
                        self.playlist_note = Some(playlists_ui::deleted_note().into());
                        self.load();
                    }
                    Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
                }
            }
            Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
        }
        cx.notify();
    }

    /// Play the selected playlist: write its `.m3u` and hand it to mpv (Next/Prev
    /// then work natively). Ungated — no hub.db row changes.
    fn playlist_play(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.selected_playlist() else {
            self.playlist_note = Some("Select a playlist first.".into());
            cx.notify();
            return;
        };
        let dir = paths::app_data_dir()
            .map(|d| d.join("playlists"))
            .unwrap_or_else(|| std::env::temp_dir().join("galahub-playlists"));
        let res = paths::default_db_path()
            .and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string()))
            .and_then(|conn| playlists::prepare_playlist_play(&conn, sel.id, &dir));
        match res {
            Ok(m3u) => {
                self.playlist_note = Some(playlists_ui::playing_note(&sel.name));
                self.play_path(m3u.to_string_lossy().into_owned(), cx);
                return; // play_path already notified
            }
            Err(e) => {
                self.playlist_note = Some(format!("Playlist play: nothing played — {e}"));
                cx.notify();
            }
        }
    }

    /// Export the selected playlist to JSON (ungated — writes only a file).
    fn playlist_export(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.selected_playlist() else {
            self.playlist_note = Some("Select a playlist first.".into());
            cx.notify();
            return;
        };
        let app_dir = paths::app_data_dir().unwrap_or_else(std::env::temp_dir);
        let dest = playlists_ui::resolve_export_path(&app_dir, &sel.name, &self.playlist_export);
        let res = paths::default_db_path()
            .and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string()))
            .and_then(|conn| playlists::export_playlist(&conn, sel.id, &dest));
        match res {
            Ok(p) => self.playlist_note = Some(playlists_ui::exported_note(&p.display().to_string())),
            Err(e) => self.playlist_note = Some(format!("Export: nothing written — {e}")),
        }
        cx.notify();
    }

    /// Import a playlist from a JSON file (gated; reloads the tab).
    fn playlist_import(&mut self, cx: &mut Context<Self>) {
        let p = self.playlist_import.trim().to_string();
        if p.is_empty() {
            self.playlist_note = Some("Enter a path to a playlist .json first.".into());
            cx.notify();
            return;
        }
        if !writes::WriteGate::from_env().is_allowed() {
            self.playlist_note = Some(playlists_ui::gate_note().into());
            cx.notify();
            return;
        }
        let path = std::path::PathBuf::from(p.as_str());
        let opened = paths::default_db_path().and_then(|d| {
            writes::open_write_session(&d, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match opened {
            Ok((conn, _backup)) => {
                match playlists::import_playlist_gated(&conn, &writes::WriteGate::Allowed, &path) {
                    Ok(pl) => {
                        self.playlist_import.clear();
                        self.playlist_note = Some(playlists_ui::imported_note(&pl.name, pl.count));
                        self.playlist_sel = Some(pl.id);
                        self.load();
                    }
                    Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
                }
            }
            Err(e) => self.playlist_note = Some(playlists_ui::write_fail(&e)),
        }
        cx.notify();
    }

    /// The currently-selected playlist row (from the last read), if any.
    fn selected_playlist(&self) -> Option<playlists::Playlist> {
        let id = self.playlist_sel?;
        self.playlists
            .as_ref()
            .ok()
            .and_then(|v| v.iter().find(|p| p.id == id).cloned())
    }

    fn render_library(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let tabbar = self.render_library_tabs(cx);

        // Playlists sub-tab (reference Playlists.tsx embedded in Library).
        if self.lib_tab == LibraryTab::Playlists {
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .gap(px(12.))
                .child(tabbar)
                .child(self.render_playlists_body(window, cx))
                .into_any_element();
        }

        let items: Vec<LibraryItem> = match &self.library {
            Ok(v) => v.clone(),
            Err(msg) => {
                let msg = msg.clone();
                return div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .gap(px(12.))
                    .child(tabbar)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .p(px(14.))
                            .rounded(px(theme::RADIUS_CARD))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .child(div().text_color(t.danger).font_weight(FontWeight::SEMIBOLD).child("Could not read hub.db"))
                            .child(div().text_size(px(12.)).text_color(t.text_dim).child(msg))
                            .child(div().text_size(px(12.)).text_color(t.text_faint).child(format!("Path: {}", self.db_path))),
                    )
                    .into_any_element();
            }
        };

        // Showcase banner: current slide of the shuffled movie candidates that
        // have art (auto-rotated every 8 s while on this page).
        let candidates = self.showcase_items();
        let banner: Option<(LibraryItem, usize)> = if candidates.is_empty() {
            None
        } else {
            let n = candidates.len();
            let idx = self.showcase.current().filter(|i| *i < n).unwrap_or(0);
            Some((candidates[idx].clone(), n))
        };

        let shown: Vec<LibraryItem> = items
            .iter()
            .filter(|i| self.chip.matches(i, self.progress.get(&i.path)))
            .cloned()
            .collect();
        let total = items.len();
        let searching = !self.search.trim().is_empty();
        let search_text = self.search.trim().to_string();
        let chips = self.render_chips(shown.len(), total, cx);

        let mut wall = div()
            .id("library-scroll")
            .flex()
            .flex_col()
            .gap(px(10.))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_y_scroll();
        if shown.is_empty() {
            let msg = if searching {
                format!("No items match “{search_text}”.")
            } else {
                "Nothing in your library yet — add local files or finish a download and they show up here.".to_string()
            };
            wall = wall.child(
                div()
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_color(t.text_dim)
                    .child(msg),
            );
        } else {
            for row in library::card_rows(shown, POSTER_COLS) {
                let mut r = div().flex().flex_row().items_start().gap(px(10.)).w(relative(1.));
                for it in &row {
                    let prog = self.progress.get(&it.path);
                    r = r.child(self.render_card(it, prog, cx));
                }
                wall = wall.child(r);
            }
        }

        let mut col = div().flex().flex_col().flex_1().min_h(px(0.)).gap(px(12.));
        col = col.child(tabbar);
        if let Some((cur, n)) = banner {
            col = col.child(self.render_showcase(&cur, n, cx));
        }
        col = col.child(chips);
        if let Some(note) = &self.discover_note {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }
        // Item 2: the poster wall is a direct flex child of the page column so
        // its `overflow_y_scroll` gets a BOUNDED height (the old wrapper used
        // `items_start`, which left the wall at its content height and made the
        // wheel do nothing; only the first rows were reachable).
        col.child(wall).into_any_element()
    }

    /// Home (H1): a cinematic LIBRARY SPOTLIGHT hero slideshow (real
    /// `recommendations` rows that have poster art), 5-across single-row PICKED
    /// FOR YOU, arrow-paged CONTINUE WATCHING and WATCHLIST rows, and the live
    /// CPU/RAM footer. The old Downloads row and the TV rail tab were removed
    /// by the owner (wave 1).
    /// Whether the Home top-10 popular browse is in flight.
    fn home_popular_gate_running(&self) -> bool {
        self.home_popular_inflight
    }

    /// Fetch the top 10 NEPU popular movies for the Home hero once (non-blocking,
    /// over the shared resolver pump). It borrows whichever NEPU page host is
    /// idle (Anime tab's host first, else the primary) and skips when both are
    /// busy — the next repaint retries. Nothing is fabricated: rows are the real
    /// NEPU /movies popular listing, truncated to 10.
    fn ensure_home_popular(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.home_popular.is_some() || self.home_popular_inflight {
            return;
        }
        let use_anime = !self.anime_catalog_gate.is_running();
        let use_primary = !use_anime && !self.resolver_gate.is_running();
        if !use_anime && !use_primary {
            return;
        }
        if let Err(e) = self.ensure_resolver_hosts(window) {
            self.home_popular = Some(Err(format!("resolver host unavailable — {e}")));
            cx.notify();
            return;
        }
        if use_anime {
            if !self.anime_catalog_gate.begin() {
                return;
            }
        } else if !self.resolver_gate.begin() {
            return;
        }
        let host = if use_anime { HostId::NepuAnime } else { HostId::Nepu };
        let bridge = match &self.resolver_pump {
            Some(pump) => pump.bridge(host),
            None => {
                if use_anime {
                    self.anime_catalog_gate.finish();
                } else {
                    self.resolver_gate.finish();
                }
                self.home_popular = Some(Err("the webview hosts were not available".to_string()));
                cx.notify();
                return;
            }
        };
        let url = apply_nepu_domain(
            "https://nepu.us/movies?filter=%7B%22sorting%22%3A%22popular%22%7D",
            self.nepu_domain_host().as_deref(),
        );
        self.home_popular_req = self.home_popular_req.wrapping_add(1);
        let req = self.home_popular_req;
        self.home_popular_inflight = true;
        self.ensure_resolver_pump_tick(cx);
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let mut svc = ResolverService::default();
                svc.overrides = resolver_host::DomainOverrides::load();
                svc.nepu_host = Some(Box::new(bridge));
                svc.nepu_browse(&url)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| view.home_popular_finished(use_anime, req, res, cx));
        })
        .detach();
    }

    /// Completion of the Home top-10 browse (main thread): release the borrowed
    /// gate, keep the first 10 real rows, pick the featured one at random from
    /// the nanosecond clock, and prefetch their posters off the UI thread.
    fn home_popular_finished(
        &mut self,
        use_anime: bool,
        req: u64,
        res: Result<nepu::NepuPage, String>,
        cx: &mut Context<Self>,
    ) {
        self.home_popular_inflight = false;
        if use_anime {
            self.anime_catalog_gate.finish();
        } else {
            self.resolver_gate.finish();
        }
        if req != self.home_popular_req {
            return;
        }
        match res {
            Ok(page) => {
                let mut cards = catalog::page_from(&page, req).cards;
                cards.truncate(10);
                let seed = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                self.home_popular_pick = home::popular_pick_index(cards.len(), seed);
                eprintln!(
                    "[home] top 10 popular movies: {} row(s) from {} — featuring #{}",
                    cards.len(),
                    page.url,
                    self.home_popular_pick + 1
                );
                let posters = cards.clone();
                self.home_popular = Some(Ok(cards));
                self.spawn_home_popular_posters(posters, cx);
            }
            Err(e) => {
                eprintln!("[home] top 10 popular browse FAILED: {e}");
                self.home_popular = Some(Err(e));
            }
        }
        cx.notify();
    }

    /// Download poster art for the Home top-10 cards into the shared on-disk
    /// poster store (same rules as the catalog: card URL first, TMDB lookup only
    /// when a key is set; a card with no art keeps the honest gradient tile).
    fn spawn_home_popular_posters(&mut self, cards: Vec<catalog::CatalogCard>, cx: &mut Context<Self>) {
        if cards.is_empty() {
            return;
        }
        let dir = match paths::default_db_path().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            Some(d) => d,
            None => return,
        };
        let tmdb_key = db::open_read_only(&dir.join(paths::DB_FILE))
            .ok()
            .and_then(|c| db::settings_get(&c, "tmdb_api_key").ok().flatten())
            .unwrap_or_default();
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                let mut items: Vec<poster_store::PrefetchItem> = Vec::new();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                for c in &cards {
                    let mut u = c.poster_url.trim().to_string();
                    if u.is_empty() || poster_store::key_from_url(&u).is_none() {
                        u = posters::tmdb_poster_url_for_title(&c.title, &tmdb_key)
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                    }
                    if u.is_empty() {
                        continue;
                    }
                    if let Some(key) = poster_store::key_from_url(&u) {
                        if seen.insert(key.clone()) {
                            items.push(poster_store::PrefetchItem {
                                key,
                                kind: poster_store::ArtKind::Poster,
                                url: u,
                            });
                        }
                    }
                }
                if !items.is_empty() {
                    if let Ok(idx) = poster_store::ArtIndex::open(
                        &poster_store::index_db_path(&dir),
                        &poster_store::posters_root(&dir),
                    ) {
                        let _ = poster_store::prefetch(
                            &idx,
                            &items,
                            poster_store::DEFAULT_WORKERS,
                            poster_store::now(),
                        );
                    }
                }
            })
            .await;
            let _ = this.update(cx, |_v, cx| cx.notify());
        })
        .detach();
    }

    /// The Home feature hero: one random top-10 NEPU popular movie as a
    /// full-bleed 340 px banner — poster cover, dark scrims, "POPULAR NOW" tag
    /// with its rank, big title, year/NEPU meta, ▶ PLAY and ⟳ SHUFFLE (re-roll
    /// another random top-10 title).
    fn render_home_popular_hero(
        &mut self,
        card: catalog::CatalogCard,
        idx: usize,
        shown: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let mut banner = div()
            .relative()
            .flex()
            .flex_col()
            .justify_end()
            .flex_none()
            .w(relative(1.))
            .h(px(340.))
            .rounded(px(20.))
            .overflow_hidden()
            .border_1()
            .border_color(t.border)
            .bg(linear_gradient(
                115.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.accent_soft, 1.),
            ));
        if let Some(file) = art::poster_for_url(&self.art_root, &card.poster_url) {
            banner = banner.child(
                img(file)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            );
        }
        banner = banner
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .bg(linear_gradient(
                        90.,
                        linear_color_stop(t.bg.opacity(0.97), 0.),
                        linear_color_stop(t.bg.opacity(0.0), 0.9),
                    )),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .h(px(150.))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(t.bg.opacity(0.0), 0.),
                        linear_color_stop(t.bg.opacity(0.82), 1.),
                    )),
            );
        let r = idx.min(9) + 1;
        let top = shown.min(10);
        let mut meta = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(div().text_size(px(theme::TEXT_UI)).text_color(rgb(0xd6dbe6)).child(
                if card.year.trim().is_empty() {
                    "NEPU · Movie".to_string()
                } else {
                    format!("{} · NEPU · Movie", card.year.trim())
                },
            ));
        let pill = catalog::card_pill(&card);
        if !pill.is_empty() {
            meta = meta.child(
                div()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(rgba(0x00000099))
                    .border_1()
                    .border_color(rgba(0xffffff33))
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xffffff))
                    .child(pill),
            );
        }
        let play_card = card.clone();
        banner = banner.child(
            div()
                .absolute()
                .left(px(28.))
                .bottom(px(24.))
                .flex()
                .flex_col()
                .items_start()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child(format!("POPULAR NOW · #{r} OF TOP {top}")),
                )
                .child(
                    div()
                        .text_size(px(32.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0xffffff))
                        .line_clamp(1)
                        .text_ellipsis()
                        .child(card.title.clone()),
                )
                .child(meta)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .id("home-popular-play")
                                .px(px(20.))
                                .py(px(9.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .text_size(px(13.))
                                .font_weight(FontWeight::BOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.catalog_play(play_card.clone(), window, cx);
                                }))
                                .child("▶ PLAY"),
                        )
                        .child(
                            div()
                                .id("home-popular-shuffle")
                                .px(px(14.))
                                .py(px(9.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(rgba(0x00000099))
                                .border_1()
                                .border_color(rgba(0xffffff44))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xffffff))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgba(0x000000cc)))
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    let n = match &this.home_popular {
                                        Some(Ok(cards)) => cards.len(),
                                        _ => 0,
                                    };
                                    if n > 1 {
                                        let seed = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_nanos() as u64)
                                            .unwrap_or(0);
                                        let mut next = home::popular_pick_index(n, seed);
                                        if next == this.home_popular_pick % n {
                                            next = (next + 1) % n;
                                        }
                                        this.home_popular_pick = next;
                                        cx.notify();
                                    }
                                }))
                                .child("⟳ SHUFFLE"),
                        ),
                ),
        );
        banner.into_any_element()
    }

    fn render_home(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut col = div()
            // The epoch makes the scroll element a fresh id on every rail-nav to
            // Home, so it always opens at offset 0 (a stale restored scroll
            // offset used to clip the hero by ~70 px).
            .id(("home-scroll", self.home_epoch))
            .flex()
            .flex_col()
            .gap(px(16.))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_y_scroll();

        // A resolve/player note (e.g. "Resolving via Cinejoy → Movy → NEPU…" or
        // the failure list) is shown on Home too, so a ▶ click on Continue
        // Watching always has visible feedback.
        if let Some(note) = self.discover_note.clone() {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note),
            );
        }

        // Feature hero: a RANDOM pick from the top 10 NEPU popular movies (real
        // browse rows, seeded random per load, re-rolled by SHUFFLE). Honest
        // loading / error states when the browse has not returned yet.
        self.ensure_home_popular(window, cx);
        let hero: AnyElement = match &self.home_popular {
            None => div()
                .h(px(120.))
                .w(relative(1.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme::TEXT_UI))
                .text_color(t.text_faint)
                .child("Loading the top 10 popular movies from NEPU…")
                .into_any_element(),
            Some(Err(e)) => self.home_error_card("Could not load popular movies from NEPU", e),
            Some(Ok(cards)) if cards.is_empty() => self.home_empty_card(
                "POPULAR NOW",
                "NEPU returned no popular movies right now.",
            ),
            Some(Ok(cards)) => {
                let idx = self.home_popular_pick % cards.len();
                let card = cards[idx].clone();
                self.render_home_popular_hero(card, idx, cards.len(), cx)
            }
        };
        col = col.child(hero);

        // Continue Watching — a single row of cards, 3 visible at a time, paged
        // with ◀ / ▶ buttons by a page index (NOT a nested scroll container, so
        // the mouse wheel only ever scrolls the page vertically).
        let cont: AnyElement = match &self.continue_rows {
            Ok(rows) if rows.is_empty() => self.home_empty_card(
                "",
                "Nothing in progress. Cards appear here once watch_history has an unfinished title (under 95% watched).",
            ),
            Ok(rows) => {
                let (page, pages) = home::page_bounds(rows.len(), self.continue_page, CONTINUE_PER_PAGE);
                let start = page * CONTINUE_PER_PAGE;
                let mut cards = div().flex().flex_row().items_center().gap(px(10.)).flex_1().min_w(px(0.));
                for e in rows.iter().skip(start).take(CONTINUE_PER_PAGE).cloned() {
                    let pct = home::progress_pct(&e);
                    let tag = home::source_tag(&e.path, &e.source);
                    let ep = home::episode_pill(&titles::display_title(&e.title));
                    let watched = library::fmt_date(e.watched_at);
                    let sub = if watched.is_empty() {
                        "in progress".to_string()
                    } else {
                        format!("last watched {watched}")
                    };
                    let mut meta_row = div()
                        .flex().flex_row().items_center().gap(px(6.))
                        .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(sub));
                    if let Some(ep) = ep {
                        meta_row = meta_row.child(
                            div()
                                .px(px(7.)).py(px(1.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg4)
                                .text_size(px(9.)).font_weight(FontWeight::SEMIBOLD).text_color(t.accent)
                                .child(ep),
                        );
                    }
                    cards = cards.child(
                        div()
                            .flex().flex_row().items_center().gap(px(12.))
                            .flex_1().min_w(px(0.))
                            .p(px(12.))
                            .rounded(px(theme::RADIUS_CARD))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .child(
                                div()
                                    .flex().items_center().justify_center().flex_none()
                                    .w(px(48.)).h(px(48.))
                                    .rounded(px(12.))
                                    .bg(t.bg4)
                                    .text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_dim)
                                    .child(tag),
                            )
                            .child(
                                div()
                                    .flex().flex_col().flex_1().min_w(px(0.)).gap(px(5.))
                                    .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).line_clamp(2).text_ellipsis().child(titles::display_title(&e.title)))
                                    .child(meta_row)
                                    .child(
                                        div()
                                            .flex().flex_row().items_center().gap(px(8.))
                                            .child(
                                                div()
                                                    .flex_1().h(px(4.))
                                                    .rounded(px(theme::RADIUS_PILL))
                                                    .bg(t.bg4)
                                                    .child(div().w(relative(pct as f32 / 100.0)).h(px(4.)).rounded(px(theme::RADIUS_PILL)).bg(t.accent)),
                                            )
                                            .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).child(format!("{pct}%"))),
                                    ),
                            )
                            .child({
                                let pp = e.path.clone();
                                let pt = e.title.clone();
                                div()
                                    .id(("cont-play", e.id as usize))
                                    .flex_none()
                                    .w(px(30.))
                                    .h(px(30.))
                                    .rounded(px(15.))
                                    .bg(t.accent_soft)
                                    .border_1()
                                    .border_color(t.accent)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.))
                                    .text_color(t.accent)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(t.accent).text_color(t.on_accent))
                                    .on_click(cx.listener(move |this, _, window, cx| this.play_target(window, &pp, &pt, cx)))
                                    .child("▶")
                            }),
                    );
                }
                let mut wrap = div()
                    .flex().flex_row().items_center().gap(px(10.)).w(relative(1.))
                    .child(cards);
                if pages > 1 {
                    let prev = self.arrow_button("cont-prev", page, "◀", cx, |this, cx| {
                        let n = this.continue_rows.as_ref().map(|r| r.len()).unwrap_or(0);
                        let pages = n.div_ceil(CONTINUE_PER_PAGE).max(1);
                        this.continue_page = this.continue_page.saturating_sub(1).min(pages - 1);
                        cx.notify();
                    });
                    let next = self.arrow_button("cont-next", page, "▶", cx, |this, cx| {
                        let n = this.continue_rows.as_ref().map(|r| r.len()).unwrap_or(0);
                        let (_p, pages) = home::page_bounds(n, this.continue_page, CONTINUE_PER_PAGE);
                        if this.continue_page + 1 < pages {
                            this.continue_page += 1;
                        }
                        cx.notify();
                    });
                    wrap = wrap.child(
                        div().flex().flex_col().gap(px(6.)).flex_none().child(prev).child(next),
                    );
                }
                wrap.into_any_element()
            }
            Err(msg) => self.home_error_card("Could not read watch_history", msg),
        };
        col = col.child(self.home_section("CONTINUE WATCHING", cont));

        // PICKED FOR YOU — exactly one row of five equal-width poster cards
        // (no wrap, no second row). Real `recommendations` rows only; poster art
        // from each row's `poster` TMDB URL (gradient tile when a poster is not
        // yet on disk). A card hover shows the ▶ PLAY / ⤓ overlay.
        let picked: AnyElement = match &self.recs {
            Ok(recs) if recs.is_empty() => {
                let msg = if self.dismissed_count > 0 {
                    "No picks right now — press REFRESH to ask the model, or use “Restore dismissed” above to bring picks back."
                } else {
                    "No picks stored yet. Press REFRESH to ask the model for suggestions grounded in your real watch history and library."
                };
                self.home_empty_card("", msg)
            }
            Ok(recs) => {
                let mut row = div().flex().flex_row().gap(px(12.)).w(relative(1.));
                for (i, r) in recs.iter().take(PICKS_PER_ROW).cloned().enumerate() {
                    let art = r
                        .poster
                        .as_deref()
                        .and_then(|u| art::poster_for_url(&self.art_root, u));
                    let key = format!("pick:{i}");
                    let hovered = self.home_hover.as_deref() == Some(key.as_str());
                    let play_url = r.play_url.clone().unwrap_or_default();
                    let title = r.title.clone();
                    // The autodl journal marks a pick already downloaded/saving
                    // (reference `Recommended.tsx` "Saved" badge).
                    let saved = autodl::pick_is_saved(&r.title, &self.autodl.items);
                    let mut poster = div()
                        .relative()
                        .w(relative(1.))
                        .aspect_ratio(2. / 3.)
                        .rounded(px(theme::RADIUS_CARD))
                        .overflow_hidden()
                        .bg(linear_gradient(
                            160.,
                            linear_color_stop(t.bg3, 0.),
                            linear_color_stop(t.bg2, 1.),
                        ));
                    match art {
                        Some(file) => {
                            poster = poster.child(
                                img(file)
                                    .absolute()
                                    .top(px(0.))
                                    .left(px(0.))
                                    .w(relative(1.))
                                    .h(relative(1.))
                                    .object_fit(ObjectFit::Cover)
                                    .image_cache(&self.art_cache),
                            );
                        }
                        None => {
                            poster = poster.flex().items_center().justify_center().child(
                                div()
                                    .text_size(px(theme::TEXT_TAG))
                                    .text_color(t.text_faint)
                                    .child(home::rec_source_label(&r.source)),
                            );
                        }
                    }
                    if hovered
                        && let Some(ov) =
                            self.poster_hover_overlay(i, play_url.clone(), title.clone(), cx)
                    {
                        poster = poster.child(ov);
                    }
                    let hover_key = key.clone();
                    row = row.child(
                        div()
                            .id(("picked", i))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .flex_1()
                            .min_w(px(0.))
                            .rounded(px(theme::RADIUS_CARD))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.play_target(window, &play_url, &title, cx)
                            }))
                            .on_hover({
                                let k = hover_key.clone();
                                cx.listener(move |this, h: &bool, _, cx| {
                                    if *h {
                                        if this.home_hover.as_deref() != Some(k.as_str()) {
                                            this.home_hover = Some(k.clone());
                                            cx.notify();
                                        }
                                    } else if this.home_hover.as_deref() == Some(k.as_str()) {
                                        this.home_hover = None;
                                        cx.notify();
                                    }
                                })
                            })
                            .child(poster)
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_UI))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text)
                                    .line_clamp(2)
                                    .text_ellipsis()
                                    .child(titles::display_title(&r.title)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(theme::RADIUS_PILL))
                                            .bg(t.accent_soft)
                                            .text_size(px(theme::TEXT_TAG))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.accent)
                                            .child(home::rec_source_label(&r.source)),
                                    )
                                    .when(saved, |d| {
                                        d.child(
                                            div()
                                                .px(px(7.))
                                                .py(px(2.))
                                                .rounded(px(theme::RADIUS_PILL))
                                                .bg(t.bg3)
                                                .border_1()
                                                .border_color(t.accent)
                                                .text_size(px(theme::TEXT_TAG))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(t.accent)
                                                .child("SAVED"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(theme::TEXT_TAG))
                                            .text_color(t.text_faint)
                                            .line_clamp(2)
                                            .child(r.reason.clone()),
                                    ),
                            )
                            // Per-pick "× Not interested" (reference dismiss): a
                            // gated hub.db write off the UI thread, then the pick
                            // disappears from every ranking. stop_propagation keeps
                            // the card's own play click from also firing.
                            .child(
                                div().flex().flex_row().child(
                                    div()
                                        .id(("pick-dismiss", i))
                                        .px(px(7.))
                                        .py(px(1.))
                                        .rounded(px(theme::RADIUS_PILL))
                                        .border_1()
                                        .border_color(t.border)
                                        .text_size(px(theme::TEXT_TAG))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.text_dim)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.bg4).text_color(t.accent))
                                        .on_click({
                                            let dt = r.title.clone();
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.dismiss_pick(dt.clone(), cx);
                                            })
                                        })
                                        .child("× Not interested"),
                                ),
                            ),
                    );
                }
                // Spacers keep a short row at the full 5-slot rhythm, so one
                // pick does not stretch across the entire row.
                for _ in recs.iter().take(PICKS_PER_ROW).count()..PICKS_PER_ROW {
                    row = row.child(div().flex_1().min_w(px(0.)));
                }
                row.into_any_element()
            }
            Err(msg) => self.home_error_card("Could not read recommendations", msg),
        };
        col = col.child(self.picked_section(picked, cx));

        // WATCHLIST — the real `releases_watchlist` rows flagged `watched`
        // (tracked), same single-row arrow-paged card layout as Continue
        // Watching. Poster art from the row's TMDB `poster_path` when the store
        // holds it, else the honest gradient tile; a date pill from the real
        // release date (or TBA). Clicking opens the title (resolve by title).
        let wl_rows: Vec<WatchItem> = match &self.watchlist {
            Ok(rows) => rows.iter().filter(|w| w.watched).cloned().collect(),
            Err(_) => Vec::new(),
        };
        let watch: AnyElement = match &self.watchlist {
            Err(msg) => self.home_error_card("Could not read releases_watchlist", msg),
            Ok(_) if wl_rows.is_empty() => self.home_empty_card(
                "",
                "Nothing on your watchlist yet — track a release from Calendar, or run HUB > RELEASES “Run now” to check your hearted titles on NEPU and add new-on-NEPU picks.",
            ),
            Ok(_) => {
                let (page, pages) = home::page_bounds(wl_rows.len(), self.watchlist_page, WATCHLIST_PER_PAGE);
                let start = page * WATCHLIST_PER_PAGE;
                let mut cards = div().flex().flex_row().gap(px(12.)).flex_1().min_w(px(0.));
                for (j, w) in wl_rows.iter().skip(start).take(WATCHLIST_PER_PAGE).cloned().enumerate() {
                    let uid = 1000 + start + j;
                    let key = format!("watch:{uid}");
                    let hovered = self.home_hover.as_deref() == Some(key.as_str());
                    let art = w
                        .poster_path
                        .as_deref()
                        .and_then(releases::release_poster_url)
                        .and_then(|u| art::poster_for_url(&self.art_root, &u));
                    let date = releases::parse_ymd(&w.release_date)
                        .map(|(y, m, d)| releases::date_block(y, m, d))
                        .unwrap_or_else(|| "TBA".to_string());
                    let title = w.title.clone();
                    let mut poster = div()
                        .relative()
                        .w(relative(1.))
                        .aspect_ratio(2. / 3.)
                        .rounded(px(theme::RADIUS_CARD))
                        .overflow_hidden()
                        .bg(linear_gradient(
                            160.,
                            linear_color_stop(t.bg3, 0.),
                            linear_color_stop(t.bg2, 1.),
                        ));
                    match art {
                        Some(file) => {
                            poster = poster.child(
                                img(file)
                                    .absolute()
                                    .top(px(0.))
                                    .left(px(0.))
                                    .w(relative(1.))
                                    .h(relative(1.))
                                    .object_fit(ObjectFit::Cover)
                                    .image_cache(&self.art_cache),
                            );
                        }
                        None => {
                            poster = poster.flex().items_center().justify_center().child(
                                div()
                                    .text_size(px(theme::TEXT_TAG))
                                    .text_color(t.text_faint)
                                    .child(releases::kind_label(&w.kind)),
                            );
                        }
                    }
                    if hovered
                        && let Some(ov) = self.poster_hover_overlay(
                            uid,
                            String::new(),
                            title.clone(),
                            cx,
                        )
                    {
                        poster = poster.child(ov);
                    }
                    let hover_key = key.clone();
                    let play_title = title.clone();
                    cards = cards.child(
                        div()
                            .id(("wl", uid))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .flex_1()
                            .min_w(px(0.))
                            .rounded(px(theme::RADIUS_CARD))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.play_target(window, "", &play_title, cx)
                            }))
                            .on_hover({
                                let k = hover_key.clone();
                                cx.listener(move |this, h: &bool, _, cx| {
                                    if *h {
                                        if this.home_hover.as_deref() != Some(k.as_str()) {
                                            this.home_hover = Some(k.clone());
                                            cx.notify();
                                        }
                                    } else if this.home_hover.as_deref() == Some(k.as_str()) {
                                        this.home_hover = None;
                                        cx.notify();
                                    }
                                })
                            })
                            .child(poster)
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_UI))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text)
                                    .line_clamp(2)
                                    .text_ellipsis()
                                    .child(title.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(theme::RADIUS_PILL))
                                            .bg(t.bg3)
                                            .text_size(px(theme::TEXT_TAG))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.accent)
                                            .child(date),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_TAG))
                                            .text_color(t.text_faint)
                                            .child(releases::kind_label(&w.kind)),
                                    ),
                            ),
                    );
                }
                let mut wrap = div()
                    .flex().flex_row().items_center().gap(px(10.)).w(relative(1.))
                    .child(cards);
                if pages > 1 {
                    let prev = self.arrow_button("wl-prev", page, "◀", cx, |this, cx| {
                        this.watchlist_page = this.watchlist_page.saturating_sub(1);
                        cx.notify();
                    });
                    let next = self.arrow_button("wl-next", page, "▶", cx, |this, cx| {
                        let n = this.watchlist.as_ref().map(|r| r.iter().filter(|w| w.watched).count()).unwrap_or(0);
                        let (_p, pages) = home::page_bounds(n, this.watchlist_page, WATCHLIST_PER_PAGE);
                        if this.watchlist_page + 1 < pages {
                            this.watchlist_page += 1;
                        }
                        cx.notify();
                    });
                    wrap = wrap.child(
                        div().flex().flex_col().gap(px(6.)).flex_none().child(prev).child(next),
                    );
                }
                wrap.into_any_element()
            }
        };
        col = col.child(self.home_section("WATCHLIST", watch));

        // Live CPU/RAM footer (real Win32 counters)
        col = col.child(
            div()
                .pt(px(6.))
                .border_t_1()
                .border_color(t.border)
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_faint)
                .child(home::cpu_ram_line(self.sys.as_ref())),
        );

        col.into_any_element()
    }

    /// The slideshow candidates for the Home hero: real stored picks that have
    /// poster art on disk, up to [`HERO_MAX_SLIDES`], meaningful title first.
    /// Falls back to the single meaningful pick (or the single stored pick)
    /// when none has downloaded art, so Home still shows something real.
    fn hero_slides(&self) -> Vec<Recommendation> {
        let has_art = |u: &str| art::poster_for_url(&self.art_root, u).is_some();
        let mut slides = match &self.recs {
            Ok(recs) if !recs.is_empty() => home::featured(recs, HERO_MAX_SLIDES, &has_art),
            _ => Vec::new(),
        };
        if slides.is_empty() {
            slides = match &self.recs {
                Ok(recs) if !recs.is_empty() => home::pick_hero(recs).into_iter().collect(),
                _ => self.rec.as_ref().ok().cloned().flatten().into_iter().collect(),
            };
        }
        slides
    }

    /// One full-bleed cinematic hero slide (340 logical px, rounded 20, overflow
    /// hidden): the pick's poster art scaled to cover with a left→right dark
    /// scrim + bottom fade so the white title/meta/reason stay readable, a big
    /// ▶ PLAY button, and (when there is more than one slide) prev/next chevrons
    /// and dot indicators (active dot gold).
    #[allow(dead_code)] // retained: old LIBRARY SPOTLIGHT hero / retired pane, now unused
    fn render_hero_slide(
        &mut self,
        r: Recommendation,
        idx: usize,
        n: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let art_file = r
            .poster
            .as_deref()
            .and_then(|u| art::poster_for_url(&self.art_root, u));

        let mut banner = div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(relative(1.))
            .h(px(340.))
            .rounded(px(20.))
            .overflow_hidden()
            .border_1()
            .border_color(t.border)
            .bg(linear_gradient(
                115.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.accent_soft, 1.),
            ));
        if let Some(file) = art_file {
            banner = banner.child(
                img(file)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            );
        }
        // Left→right dark scrim (theme bg → transparent) so white text is always
        // readable, plus a bottom fade for the dots/chevrons over bright posters.
        banner = banner
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .bg(linear_gradient(
                        90.,
                        linear_color_stop(t.bg.opacity(0.97), 0.),
                        linear_color_stop(t.bg.opacity(0.0), 0.9),
                    )),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .h(px(150.))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(t.bg.opacity(0.0), 0.),
                        linear_color_stop(t.bg.opacity(0.82), 1.),
                    )),
            );

        let mut meta = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .px(px(9.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.accent_soft)
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.accent)
                    .child(home::rec_source_label(&r.source)),
            );
        let picked = home::picked_label(r.created_at);
        if !picked.is_empty() {
            meta = meta.child(
                div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).child(picked),
            );
        }

        let play_url = r.play_url.clone().unwrap_or_default();
        let play_title = r.title.clone();
        let play_btn = div()
            .id("hero-play")
            .flex_none()
            .px(px(22.))
            .py(px(11.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.accent)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .text_size(px(14.))
            .font_weight(FontWeight::BOLD)
            .text_color(t.on_accent)
            .cursor_pointer()
            .hover(|s| s.bg(t.accent_hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.play_target(window, &play_url, &play_title, cx)
            }))
            .child("▶")
            .child("PLAY");

        banner = banner.child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_start()
                .justify_end()
                .gap(px(10.))
                .p(px(28.))
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child("LIBRARY SPOTLIGHT"),
                )
                .child(
                    div()
                        .max_w(px(880.))
                        .text_size(px(38.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(t.text)
                        .line_clamp(2)
                        .text_ellipsis()
                        .child(titles::display_title(&r.title)),
                )
                .child(meta)
                .when(!r.reason.is_empty(), |d| {
                    d.child(
                        div()
                            .max_w(px(720.))
                            .text_size(px(theme::TEXT_UI))
                            .text_color(t.text_dim)
                            .line_clamp(2)
                            .child(r.reason.clone()),
                    )
                })
                .child(play_btn),
        );

        if n > 1 {
            let prev = self.arrow_button("hero-prev", idx, "‹", cx, |this, cx| {
                this.hero_manual(false, cx)
            });
            let next = self.arrow_button("hero-next", idx, "›", cx, |this, cx| {
                this.hero_manual(true, cx)
            });
            banner = banner.child(
                div()
                    .absolute()
                    .bottom(px(22.))
                    .right(px(22.))
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .child(prev)
                    .child(next),
            );
            let mut dots = div()
                .absolute()
                .bottom(px(28.))
                .left(px(0.))
                .right(px(0.))
                .flex()
                .flex_row()
                .justify_center()
                .items_center()
                .gap(px(6.));
            for k in 0..n {
                let active = k == idx;
                dots = dots.child(
                    div()
                        .w(px(if active { 10. } else { 7. }))
                        .h(px(if active { 10. } else { 7. }))
                        .rounded(px(5.))
                        .bg(if active { t.accent } else { t.text_faint }),
                );
            }
            banner = banner.child(dots);
        }
        banner.into_any_element()
    }

    /// Manual hero prev/next: move the slide and restart the 6 s auto-advance so
    /// it does not immediately fire after a click.
    #[allow(dead_code)] // retained: old LIBRARY SPOTLIGHT hero / retired pane, now unused
    fn hero_manual(&mut self, forward: bool, cx: &mut Context<Self>) {
        let n = self.hero_slides().len();
        if n == 0 {
            return;
        }
        self.hero_slide = if forward {
            (self.hero_slide + 1) % n
        } else {
            (self.hero_slide + n - 1) % n
        };
        self.hero_gen = self.hero_gen.wrapping_add(1);
        self.hero_timer_started = false;
        self.ensure_hero_timer(cx);
        cx.notify();
    }

    /// Start the hero auto-advance loop once (6 s per slide). Each iteration
    /// captures the current generation so a manual prev/next (or leaving Home)
    /// invalidates it; the loop also stops itself when Home is not showing or
    /// there is only one slide, clearing `hero_timer_started` so it can re-arm.
    fn ensure_hero_timer(&mut self, cx: &mut Context<Self>) {
        if self.hero_timer_started {
            return;
        }
        self.hero_timer_started = true;
        let ticket = self.hero_gen;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(HERO_INTERVAL_SECS))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.hero_tick(ticket, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// One 6 s hero tick. Returns whether the loop should keep running.
    fn hero_tick(&mut self, ticket: u64, cx: &mut Context<Self>) -> bool {
        if ticket != self.hero_gen {
            // A manual prev/next or a page change superseded this loop.
            return false;
        }
        if self.page != "home" {
            self.hero_timer_started = false;
            return false;
        }
        let n = self.hero_slides().len();
        if n < 2 {
            self.hero_timer_started = false;
            return false;
        }
        self.hero_slide = (self.hero_slide + 1) % n;
        cx.notify();
        true
    }

    /// A small round paged-row arrow button (`◀`/`▶`) with a real handler.
    fn arrow_button(
        &self,
        key: &'static str,
        idn: usize,
        glyph: &'static str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let t = self.theme.clone();
        div()
            .id((key, idn))
            .flex_none()
            .w(px(30.))
            .h(px(30.))
            .rounded(px(15.))
            .bg(t.bg)
            .border_1()
            .border_color(t.border_strong)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(13.))
            .text_color(t.text_dim)
            .cursor_pointer()
            .hover(|s| s.border_color(t.accent).text_color(t.accent))
            .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
            .child(glyph)
            .into_any_element()
    }

    /// The poster-tile hover overlay: a big centred ▶ PLAY button (click → the
    /// same play/resolve path as the card) and a top-right ⤓ button that starts a
    /// real background download (resolve-then-queue; never plays). Both stop
    /// click propagation so the card's own on_click does not also fire.
    fn poster_hover_overlay(
        &self,
        uid: usize,
        play_path: String,
        title: String,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = self.theme.clone();
        let pp = play_path.clone();
        let pt = title.clone();
        let dp = play_path;
        let dt = title;
        Some(
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .right(px(0.))
                .bottom(px(0.))
                .bg(t.bg.opacity(0.55))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id(("home-dl", uid))
                        .absolute()
                        .top(px(8.))
                        .right(px(8.))
                        .w(px(30.))
                        .h(px(30.))
                        .rounded(px(15.))
                        .bg(t.bg)
                        .border_1()
                        .border_color(t.border_strong)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(14.))
                        .text_color(t.text)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg4).text_color(t.accent))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.download_target(window, dp.clone(), dt.clone(), cx);
                        }))
                        .child("⤓"),
                )
                .child(
                    div()
                        .id(("home-play", uid))
                        .flex_none()
                        .px(px(18.))
                        .py(px(10.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.accent)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(t.on_accent)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.accent_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.play_target(window, &pp, &pt, cx);
                        }))
                        .child("▶")
                        .child("PLAY"),
                )
                .into_any_element(),
        )
    }

    /// Route a poster ⤓ click: a direct http(s) URL queues a real download now;
    /// anything else (a library / `nepu:` / local row, or a title-only watchlist
    /// pick) is resolved in the background and then queued — playback is never
    /// started.
    fn download_target(
        &mut self,
        window: &mut Window,
        path: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if downloads_ui::download_action(Some(path.as_str())) == DownloadAction::Queue {
            self.download_item(path, title, None, None, cx);
            return;
        }
        let q = titles::search_query(&title);
        if q.is_empty() || q == titles::UNTITLED_FILE || q == titles::VIDEO_STREAM {
            self.set_resolver_note(format!(
                "Download “{title}”: no usable title to resolve — nothing was queued."
            ));
            cx.notify();
            return;
        }
        self.resolve_and_download(window, &q, None, &q, cx);
    }

    fn home_section(&self, title: &'static str, body: AnyElement) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(relative(1.))
            .when(!title.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(theme::TEXT_TAG))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text_dim)
                        .child(title),
                )
            })
            .child(body)
            .into_any_element()
    }

    fn home_empty_card(&self, title: &'static str, msg: &str) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .w(relative(1.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .when(!title.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child(title),
                )
            })
            .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text_dim).child(msg.to_string()))
            .into_any_element()
    }

    fn home_error_card(&self, title: &str, msg: &str) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .w(relative(1.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(t.danger).child(title.to_string()))
            .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text_dim).child(msg.to_string()))
            .into_any_element()
    }

    /// Left SOURCES pane (H2, 240px): the known sources, each with the same
    /// honest status the Sources tab and the source pages show (L4) plus its
    /// real `source_speed` lanes when that table exists — nothing here invents
    /// an "online" status or a count.
    #[allow(dead_code)] // Discover SOURCES pane removed in wave 2b
    // ── Nepu.tsx parity: search box, results body, and title detail view ──

    /// The catalog SEARCH box shown on the Discover/Movies and Anime catalogs
    /// (Nepu.tsx's `mh-nepu-search`): a text field (`Enter` searches), a Search
    /// pill, and a Clear pill while a search is active.
    fn render_catalog_search_box(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let focused = self.catalog_query_focus.is_focused(window);
        let empty = self.catalog_query.is_empty();
        let shown = if empty {
            "Search NEPU movies, shows, anime…".to_string()
        } else {
            self.catalog_query.clone()
        };
        let text_color = if empty { t.text_faint } else { t.text };
        let searching = !matches!(self.catalog_search, CatalogState::Idle);
        let input = div()
            .id("catalog-search")
            .track_focus(&self.catalog_query_focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(320.))
            .h(px(32.))
            .px(px(12.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(text_color)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.catalog_query_focus, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "enter" {
                    this.run_catalog_search(window, cx);
                    return;
                }
                if edit_line(&mut this.catalog_query, ev) {
                    cx.notify();
                }
            }))
            .child(shown)
            .when(focused && !empty, |d| d.child(div().text_color(t.accent).child("▏")));
        let search_btn = div()
            .id("catalog-search-btn")
            .px(px(14.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.accent)
            .text_color(t.on_accent)
            .text_size(px(theme::TEXT_UI))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|s| s.bg(t.accent_hover))
            .on_click(cx.listener(|this, _, window, cx| this.run_catalog_search(window, cx)))
            .child("Search");
        let mut row = div().flex().flex_row().items_center().gap(px(8.)).child(input).child(search_btn);
        if searching {
            row = row.child(
                div()
                    .id("catalog-search-clear")
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.catalog_search = CatalogState::Idle;
                        this.catalog_search_term.clear();
                        cx.notify();
                    }))
                    .child("✕ Clear search"),
            );
        }
        row.into_any_element()
    }

    /// The catalog SEARCH results wall (or an honest loading / empty / error
    /// panel). Reuses the shared catalog card renderer + PLAY path.
    fn render_search_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let term = self.catalog_search_term.clone();
        let state = self.catalog_search.clone();
        let mut wall = div()
            .id("catalog-search-scroll")
            .flex()
            .flex_col()
            .gap(px(10.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        let heading = if term.is_empty() {
            "Search results".to_string()
        } else {
            format!("Results for “{term}”")
        };
        wall = wall.child(
            div()
                .text_size(px(theme::TEXT_UI))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text)
                .child(heading),
        );
        match &state {
            CatalogState::Loading { .. } => {
                wall = wall.child(self.catalog_panel(&format!("Searching NEPU for “{term}”…")));
            }
            CatalogState::Error(e) => {
                wall = wall.child(self.catalog_panel(&format!("NEPU search failed — {e}")));
            }
            CatalogState::Idle => {}
            CatalogState::Loaded(page) if page.cards.is_empty() => {
                wall = wall.child(self.catalog_panel(&format!("0 results for “{term}”.")));
            }
            CatalogState::Loaded(page) => {
                for (ri, chunk) in page.cards.chunks(browse::MOVIE_COLS).enumerate() {
                    let mut r = div().flex().flex_row().items_start().gap(px(10.)).w(relative(1.));
                    for (ci, c) in chunk.iter().enumerate() {
                        r = r.child(self.render_catalog_card(
                            c,
                            100_000 + ri * browse::MOVIE_COLS + ci,
                            cx,
                        ));
                    }
                    wall = wall.child(r);
                }
            }
        }
        wall.into_any_element()
    }

    /// The NEPU title DETAIL view (Nepu.tsx's `mh-nepu-detail`): Back, a poster
    /// hero with title / year / type / quality pill / plot, then either the
    /// series' season + episode list (each ▶ PLAY resolves that episode's page)
    /// or the movie's stream list. Only real data is shown — a missing field is
    /// omitted, never invented.
    fn render_catalog_detail(&self, page: &nepu::NepuPage, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let title = if page.title.trim().is_empty() {
            "(untitled)".to_string()
        } else {
            page.title.clone()
        };
        let mut col = div()
            .id("catalog-detail")
            .flex()
            .flex_col()
            .gap(px(12.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(
                div()
                    .id("catalog-detail-back")
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_UI))
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.catalog_detail = None;
                        this.catalog_detail_note = None;
                        cx.notify();
                    }))
                    .child("← Back to catalog"),
            );

        // Poster hero with a scrim + meta block.
        let mut hero = div()
            .relative()
            .flex()
            .flex_col()
            .justify_end()
            .min_h(px(260.))
            .w(relative(1.))
            .rounded(px(theme::RADIUS_CARD))
            .overflow_hidden()
            .bg(linear_gradient(
                160.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.bg2, 1.),
            ));
        if let Some(file) = art::poster_for_url(&self.art_root, &page.poster_url) {
            hero = hero.child(
                img(file)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            );
        }
        hero = hero.child(
            div()
                .absolute()
                .left(px(0.))
                .right(px(0.))
                .bottom(px(0.))
                .h(px(200.))
                .bg(linear_gradient(
                    0.,
                    linear_color_stop(rgba(0x00000000), 0.),
                    linear_color_stop(rgba(0x000000d9), 1.),
                )),
        );
        let kind_label = match page.kind.as_str() {
            "series" => "Series",
            "detail" => "Movie",
            "" => "",
            other => other,
        };
        let meta = if page.year.trim().is_empty() {
            if kind_label.is_empty() { "NEPU".to_string() } else { format!("NEPU · {kind_label}") }
        } else if kind_label.is_empty() {
            page.year.trim().to_string()
        } else {
            format!("{} · {}", page.year.trim(), kind_label)
        };
        let pill = page
            .streams
            .first()
            .map(|s| s.label.trim().to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_default();
        let plot = page.plot.trim().to_string();
        let mut meta_block = div()
            .absolute()
            .left(px(24.))
            .right(px(24.))
            .bottom(px(20.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(24.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(0xffffff))
                    .line_clamp(2)
                    .child(title.clone()),
            );
        let mut metarow = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(div().text_size(px(theme::TEXT_UI)).text_color(rgb(0xd6dbe6)).child(meta));
        if !pill.is_empty() {
            metarow = metarow.child(
                div()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(rgba(0x00000099))
                    .border_1()
                    .border_color(rgba(0xffffff33))
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xffffff))
                    .child(pill),
            );
        }
        meta_block = meta_block.child(metarow);
        if !plot.is_empty() {
            meta_block = meta_block.child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(0xd6dbe6))
                    .line_clamp(4)
                    .child(plot),
            );
        }
        hero = hero.child(meta_block);
        col = col.child(hero);

        if let Some(note) = &self.catalog_detail_note {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }

        if page.kind == "series" && !page.seasons.is_empty() {
            col = col.child(self.render_detail_episodes(page, cx));
        } else if !page.streams.is_empty() {
            col = col.child(self.render_detail_streams(page, cx));
        } else {
            col = col.child(
                self.catalog_panel("No playable streams or episodes were found on this NEPU page."),
            );
        }
        col.into_any_element()
    }

    /// The detail view's movie stream list (each ▶ PLAY resolves that stream id).
    fn render_detail_streams(&self, page: &nepu::NepuPage, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let title = if page.title.trim().is_empty() { "this title".to_string() } else { page.title.clone() };
        let page_url = page.url.clone();
        let mut list = div().flex().flex_col().gap(px(6.)).child(
            div()
                .text_size(px(theme::TEXT_UI))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text)
                .child(format!("Streams ({})", page.streams.len())),
        );
        for (i, s) in page.streams.iter().enumerate() {
            let sid = s.stream_id.clone();
            let label = s.label.trim().to_string();
            let purl = page_url.clone();
            let ttl = title.clone();
            let label_for_play = label.clone();
            list = list.child(
                div()
                    .id(("detail-stream", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .child(
                        div()
                            .text_size(px(theme::TEXT_UI))
                            .text_color(t.text)
                            .child(if label.is_empty() {
                                format!("Source {sid}")
                            } else {
                                label.clone()
                            }),
                    )
                    .child(
                        div()
                            .id(("detail-stream-play", i))
                            .px(px(14.))
                            .py(px(5.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.accent)
                            .text_color(t.on_accent)
                            .font_weight(FontWeight::BOLD)
                            .text_size(px(10.))
                            .cursor_pointer()
                            .hover(|s| s.bg(t.accent_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.catalog_play_stream(
                                    sid.clone(),
                                    purl.clone(),
                                    ttl.clone(),
                                    label_for_play.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child("▶ PLAY"),
                    ),
            );
        }
        list.into_any_element()
    }

    /// The detail view's series season + episode list (each ▶ PLAY resolves that
    /// episode's own page through the shared catalog-play path).
    fn render_detail_episodes(&self, page: &nepu::NepuPage, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let seasons = &page.seasons;
        let sel = self.catalog_detail_season.min(seasons.len().saturating_sub(1));
        let mut col = div().flex().flex_col().gap(px(8.));
        let mut pills = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("SEASON"));
        for (i, s) in seasons.iter().enumerate() {
            let active = i == sel;
            let label = if s.label.trim().is_empty() {
                format!("Season {}", s.number)
            } else {
                s.label.clone()
            };
            pills = pills.child(
                div()
                    .id(("detail-season", i))
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_TAG))
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD))
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.catalog_detail_season = i;
                        cx.notify();
                    }))
                    .child(format!("{label} · {} ep", s.episodes.len())),
            );
        }
        col = col.child(pills);

        let series_title = if page.title.trim().is_empty() { "Series".to_string() } else { page.title.clone() };
        if let Some(s) = seasons.get(sel) {
            if s.episodes.is_empty() {
                col = col.child(self.catalog_panel("No episodes listed for this season."));
            } else {
                let mut list = div().flex().flex_col().gap(px(6.));
                for (i, ep) in s.episodes.iter().enumerate() {
                    let code = format!("S{:02}E{:02}", ep.season, ep.episode);
                    let ep_title = if ep.title.trim().is_empty() {
                        format!("Episode {}", ep.episode)
                    } else {
                        ep.title.clone()
                    };
                    let href = ep.href.clone();
                    let label = format!("{series_title} {code} · {ep_title}");
                    let mut row = div()
                        .id(("detail-ep", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.accent)
                                        .child(code),
                                )
                                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child(ep_title)),
                        );
                    if href.trim().is_empty() {
                        row = row.child(
                            div()
                                .text_size(px(10.))
                                .text_color(t.text_faint)
                                .child("no episode page"),
                        );
                    } else {
                        row = row.child(
                            div()
                                .id(("detail-ep-play", i))
                                .px(px(14.))
                                .py(px(5.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .font_weight(FontWeight::BOLD)
                                .text_size(px(10.))
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.catalog_play_href(href.clone(), label.clone(), window, cx);
                                }))
                                .child("▶ PLAY"),
                        );
                    }
                    list = list.child(row);
                }
                col = col.child(list);
            }
        }
        col.into_any_element()
    }

    /// Discover / Movies (owner wave 2b): the NEPU catalog **hub**. There are no
    /// library rows and no SOURCES pane — the live NEPU catalog is the whole
    /// page. Five tabs (Movies / Series / Cartoons / 4K / 3D) drive a filtered
    /// browse; Sort / Quality / Genre cycle as pills plus a Clear-filters pill,
    /// and an honest "Catalog sources" row names NEPU (active) and the
    /// not-yet-wired Movy / Cinejoy / TMDB-popular entries.

    #[allow(dead_code)] // retained: old LIBRARY SPOTLIGHT hero / retired pane, now unused
    fn render_discover_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut col = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(discover::SOURCES_PANE_W))
            .gap(px(6.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_PANEL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .pb(px(4.))
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_dim)
                    .child("SOURCES"),
            );
        match &self.speeds {
            Err(e) => {
                col = col.child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.danger)
                        .child(format!("source_speed unreadable: {e}")),
                );
            }
            Ok(rows) => {
                for g in discover::build_groups(rows, now) {
                    let glyph = g.glyph;
                    let label = g.label.clone();
                    let has_lanes = !g.lanes.is_empty();
                    // L4: a source with real measured lanes keeps its honest lane
                    // summary; one without reuses the Sources-tab status text
                    // (IPTV "1 source · 1519 ch", Twitch "2 favourites", …)
                    // instead of a blanket "not connected".
                    let status = if has_lanes {
                        g.status()
                    } else {
                        self.source_status_line(&g.id)
                    };
                    // L8: the status line is clamped to the pane width — an
                    // unconstrained row let long honest notes draw outside the
                    // panel over the Discover heading and chips.
                    col = col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .pt(px(4.))
                            .w(relative(1.))
                            .min_w(px(0.))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(if has_lanes { t.accent } else { t.text_faint })
                                            .child(glyph),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_UI))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.text)
                                            .flex_1()
                                            .min_w(px(0.))
                                            .child(label),
                                    ),
                            )
                            .child(
                                div()
                                    .w(relative(1.))
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .line_clamp(2)
                                    .text_ellipsis()
                                    .text_size(px(10.5))
                                    .text_color(if has_lanes { t.text_dim } else { t.text_faint })
                                    .child(status),
                            ),
                    );
                    for l in g.lanes {
                        let edge = if l.fastest { t.accent } else { t.bg2 };
                        col = col.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .pl(px(10.))
                                .py(px(4.))
                                .rounded(px(8.))
                                .bg(if l.fastest { t.accent_soft } else { t.bg2 })
                                .border_1()
                                .border_color(if l.fastest { t.accent } else { t.border })
                                .child(div().w(px(2.)).h(px(14.)).rounded(px(1.)).bg(edge))
                                .child(div().text_size(px(11.)).text_color(t.text_dim).child(l.lane))
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(if l.measured { t.text } else { t.text_faint })
                                        .child(l.status),
                                ),
                        );
                    }
                }
                col = col.child(
                    div()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(t.border)
                        .text_size(px(10.5))
                        .text_color(t.text_faint)
                        .child("Resolve (Cinejoy → Movy → NEPU) runs from the source pages through the hidden wry host; speeds come from the real source_speed table when present."),
                );
            }
        }
        let _ = cx;
        col.into_any_element()
    }

    /// One Discover wall tile (H2): 2:3 placeholder, quality pill top-right,
    /// and — only while hovered — the bookmark + download round buttons
    /// top-right and the gold PLAY bar across the bottom of the poster. The
    /// ⇩ button enqueues a real download when the row carries a direct URL,
    /// and otherwise says resolution needs the wry resolver host (W2-D).
    #[allow(dead_code)] // Discover library wall removed in wave 2b
    fn render_discover_card(
        &self,
        item: &LibraryItem,
        hovered: bool,
        pill: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let id = item.id;
        // L1/L2: the visible card title is the cleaned display title.
        let title = titles::display_title(&item.title);
        let badge = library::badge(item);
        let added = library::fmt_date(item.added_at);
        let sub = if added.is_empty() {
            badge.to_string()
        } else {
            format!("{badge} · Added {added}")
        };
        let mut poster = self.poster_tile(
            &item.path,
            self.library_poster_urls.get(&item.path).map(|s| s.as_str()),
        );
        if hovered {
            let bm_path = item.path.clone();
            let bm_title = item.title.clone();
            let bm_fav = item.favourite;
            let bm_glyph = if item.favourite { "★" } else { "☆" };
            let dl_path = item.path.clone();
            let dl_title = item.title.clone();
            let play_path_str = item.path.clone();
            let play_title = item.title.clone();
            poster = poster
                .child(
                    div()
                        .absolute()
                        .top(px(8.))
                        .right(px(8.))
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .child(
                            div()
                                .id(("disc-bm", id as usize))
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(12.))
                                .bg(t.bg)
                                .border_1()
                                .border_color(t.border_strong)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(t.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.bg4).text_color(t.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_favourite(bm_path.clone(), bm_title.clone(), bm_fav, cx);
                                }))
                                .child(bm_glyph),
                        )
                        .child(
                            div()
                                .id(("disc-dl", id as usize))
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(12.))
                                .bg(t.bg)
                                .border_1()
                                .border_color(t.border_strong)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(t.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.bg4).text_color(t.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.download_item(dl_path.clone(), dl_title.clone(), None, None, cx);
                                }))
                                .child("⇩"),
                        ),
                )
                .child(
                    div()
                        .id(("disc-play", id as usize))
                        .absolute()
                        .left(px(8.))
                        .right(px(8.))
                        .bottom(px(8.))
                        .h(px(32.))
                        .rounded(px(10.))
                        .bg(t.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(t.on_accent)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.accent_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            // A direct target (a media URL, or a local file that
                            // exists) plays as-is; anything else is resolved through
                            // Cinejoy → Movy → NEPU.
                            if is_direct_target(&play_path_str, std::path::Path::new(&play_path_str).is_file()) {
                                this.play_path(play_path_str.clone(), cx);
                            } else {
                                let q = play_title.clone();
                                this.resolve_and_play(window, &q, None, None, &q, cx);
                            }
                        }))
                        .child("▶ PLAY"),
                );
        } else if !pill.is_empty() {
            poster = poster.child(
                div()
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg)
                    .border_1()
                    .border_color(t.border_strong)
                    .text_size(px(9.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_dim)
                    .child(pill),
            );
        }
        div()
            .id(("disc-card", id as usize))
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(if hovered { t.bg4 } else { t.bg2 })
            .border_1()
            .border_color(if hovered { t.accent } else { t.border })
            .overflow_hidden()
            .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                if *h {
                    if this.discover_hover != Some(id) {
                        this.discover_hover = Some(id);
                        cx.notify();
                    }
                } else if this.discover_hover == Some(id) {
                    this.discover_hover = None;
                    cx.notify();
                }
            }))
            .child(poster)
            .child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(t.text)
                            // L3: 2-line clamp so a long title cannot overflow.
                            .line_clamp(2)
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(div().text_size(px(10.5)).text_color(t.text_faint).child(sub)),
            )
            .into_any_element()
    }

    // ── Discover tab strip (NEPU | TWITCH | IPTV | HUB) ────────────────────────

    /// The Discover (Movies) page — four tabs at the top (NEPU | TWITCH | IPTV |
    /// HUB) plus the active tab's body. NEPU keeps the existing live catalog
    /// (`render_discover_nepu`); TWITCH = live top streams + favourites; IPTV =
    /// the M3U playlist browser; HUB = watch stats + releases / NEPU picks.
    fn render_discover(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let strip = self.render_discover_tabs(cx);
        let sub = if self.discover_tab == DiscoverTab::Nepu {
            Some(self.discover_status())
        } else {
            None
        };
        let body: AnyElement = match self.discover_tab {
            DiscoverTab::Nepu => self.render_discover_nepu(window, cx),
            DiscoverTab::Iptv => self.render_iptv_tab(window, cx),
            DiscoverTab::Twitch => self.render_twitch_tab(window, cx),
            DiscoverTab::Hub => self.render_hub(window, cx),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(self.page_heading("Discover", sub))
            .child(strip)
            .child(body)
            .into_any_element()
    }

    /// The four-tab strip at the top of the Discover page.
    fn render_discover_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut row = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (i, tab) in DiscoverTab::ALL.iter().enumerate() {
            let tab = *tab;
            let active = self.discover_tab == tab;
            row = row.child(
                div()
                    .id(("disc-strip", i))
                    .px(px(14.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent)
                            .text_color(t.on_accent)
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| this.set_discover_tab(tab, cx)))
                    .child(tab.label()),
            );
        }
        row.into_any_element()
    }

    /// Switch the Discover tab. Entering IPTV lazily selects the newest source
    /// (once) and reads its page.
    fn set_discover_tab(&mut self, tab: DiscoverTab, cx: &mut Context<Self>) {
        self.discover_tab = tab;
        if tab == DiscoverTab::Twitch && self.twitch_top.is_none() && !self.twitch_top_loading {
            self.run_twitch_top(cx);
        }
        if tab == DiscoverTab::Twitch && (self.twitch_ad_auto_check || self.twitch_in_break) {
            self.ensure_twitch_ad_timer(cx);
        }
        // Live chat follows the tab + the playing channel.
        if tab == DiscoverTab::Twitch
            && self.tw_chat_rx.is_none()
            && !self.twitch_current_channel.is_empty()
            && self.player_state.as_ref().map(|s| s.active).unwrap_or(false)
        {
            let ch = self.twitch_current_channel.clone();
            self.twitch_chat_join(ch, cx);
        }
        if tab != DiscoverTab::Twitch && self.tw_chat_rx.is_some() {
            self.twitch_chat_stop("Chat stopped — the TWITCH tab is closed.".into(), cx);
        }
        if tab == DiscoverTab::Hub && self.hub_tab == HubTab::Releases {
            self.ensure_hub_media(cx);
        }
        if tab == DiscoverTab::Iptv {
            if self.iptv_sel.is_none() {
                if let Ok(srcs) = &self.iptv_sources {
                    self.iptv_sel = srcs.first().map(|s| s.id);
                }
            }
            self.iptv_tab_reload(cx);
        }
        cx.notify();
    }

    /// Read the active source's groups + one channel page (or the favourites
    /// page) for the IPTV tab from hub.db, read-only, plus the favourites meta.
    /// Called on source / group / view / search change and after a favourite
    /// toggle. Never writes.
    fn iptv_tab_reload(&mut self, cx: &mut Context<Self>) {
        self.iptv_tab_seq = self.iptv_tab_seq.wrapping_add(1);
        let source = self.iptv_sel;
        let group = self.iptv_active_group.clone();
        let search = self.iptv_search.clone();
        match paths::default_db_path().and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string())) {
            Ok(conn) => {
                self.iptv_groups = iptv::iptv_groups(&conn, source).unwrap_or_default();
                match self.iptv_view {
                    IptvView::Channels => {
                        match iptv::iptv_list_channels(
                            &conn,
                            source,
                            group,
                            Some(search),
                            Some(iptv_ui::PAGE_SIZE),
                            Some(0),
                        ) {
                            Ok(page) => {
                                self.iptv_total = page.total;
                                self.iptv_channels = page.items;
                            }
                            Err(e) => {
                                self.iptv_tab_note = Some(format!("IPTV: channels not read — {e}"));
                                self.iptv_channels.clear();
                                self.iptv_total = 0;
                            }
                        }
                    }
                    IptvView::Favorites => {
                        match iptv::iptv_fav_channels(&conn, None, Some(search), Some(iptv_ui::PAGE_SIZE), Some(0)) {
                            Ok(page) => {
                                self.iptv_fav_channel_count = page.total;
                                self.iptv_fav_channels = page.items;
                            }
                            Err(e) => {
                                self.iptv_tab_note = Some(format!("IPTV: favourites not read — {e}"));
                                self.iptv_fav_channels.clear();
                            }
                        }
                    }
                }
                self.iptv_fav_groups = iptv::iptv_fav_groups(&conn).unwrap_or_default();
            }
            Err(e) => {
                self.iptv_tab_note = Some(format!("IPTV: hub.db not readable — {e}"));
                self.iptv_groups.clear();
                self.iptv_channels.clear();
                self.iptv_fav_channels.clear();
            }
        }
        self.iptv_fetch_logos(cx);
        cx.notify();
    }

    /// Best-effort logo download: fetch any channel logos in the current lists
    /// that are not yet cached under `<data>/iptv-logos`. Bounded + deduped; the
    /// render falls back to the 📺 placeholder when a logo is absent (honest).
    fn iptv_fetch_logos(&mut self, cx: &mut Context<Self>) {
        let mut urls: Vec<String> = Vec::new();
        for ch in self.iptv_channels.iter().chain(self.iptv_fav_channels.iter()) {
            if let Some(url) = ch.logo.as_ref().filter(|u| !u.trim().is_empty()) {
                if self.iptv_logos_inflight.contains(url) || iptv_ui::logo_file(&self.art_root, url).is_some() {
                    continue;
                }
                if !urls.contains(url) {
                    urls.push(url.clone());
                }
            }
        }
        urls.truncate(48);
        if urls.is_empty() {
            return;
        }
        for u in &urls {
            self.iptv_logos_inflight.insert(u.clone());
        }
        let dir = self.art_root.clone();
        let inflight: Vec<String> = urls.clone();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let fetcher = poster_store::HttpFetcher::new();
                for url in urls {
                    let key = match iptv_ui::logo_key(&url) {
                        Some(k) => k,
                        None => continue,
                    };
                    if let Ok(bytes) = poster_store::ArtFetcher::fetch(&fetcher, &url) {
                        if let Some(ext) = iptv_ui::logo_ext(&bytes) {
                            let d = iptv_ui::logo_dir(&dir);
                            if std::fs::create_dir_all(&d).is_ok() {
                                let tmp = d.join(format!("{key}.{ext}.part"));
                                let path = d.join(format!("{key}.{ext}"));
                                if std::fs::write(&tmp, &bytes).is_ok() {
                                    let _ = std::fs::rename(&tmp, &path);
                                }
                            }
                        }
                    }
                }
                inflight
            });
            let done = work.await;
            let _ = this.update(cx, |view, cx| {
                for u in &done {
                    view.iptv_logos_inflight.remove(u);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// IPTV tab: the Favorites entry / a category row click (switches view).
    fn iptv_set_view(&mut self, view: IptvView, cx: &mut Context<Self>) {
        self.iptv_view = view;
        self.iptv_tab_reload(cx);
    }

    /// IPTV tab: pick a source (resets the category filter, back to channels).
    fn iptv_select_source(&mut self, id: i64, cx: &mut Context<Self>) {
        self.iptv_sel = Some(id);
        self.iptv_active_group = None;
        self.iptv_view = IptvView::Channels;
        self.iptv_show_rare = false;
        self.iptv_tab_reload(cx);
    }

    /// IPTV tab: pick a category (`None` = all categories).
    fn iptv_select_group(&mut self, group: Option<String>, cx: &mut Context<Self>) {
        self.iptv_view = IptvView::Channels;
        self.iptv_active_group = group;
        self.iptv_tab_reload(cx);
    }

    /// IPTV tab: append the next channel (or favourites) page.
    fn iptv_load_more(&mut self, cx: &mut Context<Self>) {
        if self.iptv_loading_more {
            return;
        }
        self.iptv_loading_more = true;
        let source = self.iptv_sel;
        let group = self.iptv_active_group.clone();
        let search = self.iptv_search.clone();
        let view = self.iptv_view;
        let offset = match view {
            IptvView::Channels => self.iptv_channels.len() as i64,
            IptvView::Favorites => self.iptv_fav_channels.len() as i64,
        };
        let seq = self.iptv_tab_seq;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let conn = paths::default_db_path()
                    .and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string()))?;
                match view {
                    IptvView::Channels => iptv::iptv_list_channels(
                        &conn,
                        source,
                        group,
                        Some(search),
                        Some(iptv_ui::PAGE_SIZE),
                        Some(offset),
                    ),
                    IptvView::Favorites => {
                        iptv::iptv_fav_channels(&conn, None, Some(search), Some(iptv_ui::PAGE_SIZE), Some(offset))
                    }
                }
            });
            let outcome = work.await;
            let _ = this.update(cx, |view_state, cx| {
                view_state.iptv_loading_more = false;
                if view_state.iptv_tab_seq != seq {
                    cx.notify();
                    return;
                }
                match outcome {
                    Ok(page) => {
                        match view {
                            IptvView::Channels => {
                                view_state.iptv_total = page.total;
                                view_state.iptv_channels.extend(page.items);
                            }
                            IptvView::Favorites => {
                                view_state.iptv_fav_channel_count = page.total;
                                view_state.iptv_fav_channels.extend(page.items);
                            }
                        }
                        view_state.iptv_fetch_logos(cx);
                    }
                    Err(e) => view_state.iptv_tab_note = Some(format!("IPTV load more: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// IPTV tab: add a playlist (URL or local file) through the gated core door,
    /// off the UI thread, then reload. Honest on a closed gate.
    fn iptv_load_playlist(&mut self, from_url: bool, input: String, cx: &mut Context<Self>) {
        let input = input.trim().to_string();
        if input.is_empty() {
            self.iptv_tab_note = Some(if from_url {
                "IPTV: enter a playlist URL first.".into()
            } else {
                "IPTV: enter a path to a local .m3u file first.".into()
            });
            cx.notify();
            return;
        }
        if !writes::WriteGate::from_env().is_allowed() {
            self.iptv_tab_note = Some(sources_ui::IPTV_ADD_READONLY_NOTE.into());
            cx.notify();
            return;
        }
        self.iptv_tab_note = Some(if from_url {
            "IPTV: downloading the playlist and writing hub.db (backup first)…".into()
        } else {
            "IPTV: reading the local list and writing hub.db (backup first)…".into()
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let p = paths::default_db_path().map_err(|e| e.to_string())?;
                let (conn, backup) =
                    writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                        .map_err(|e| e.to_string())?;
                let res = if from_url {
                    iptv::iptv_load_url_gated(&conn, &writes::WriteGate::Allowed, &input, None)
                } else {
                    iptv::iptv_load_file_gated(&conn, &writes::WriteGate::Allowed, &input, None)
                };
                let bak = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                Ok::<_, String>((res, bak))
            });
            let outcome = work.await;
            let _ = this.update(cx, |view, cx| {
                match outcome {
                    Ok((Ok(r), bak)) => {
                        view.iptv_tab_note = Some(format!(
                            "IPTV list added: “{}” — {} channels (source #{}). hub.db updated (pre-write backup {bak}).",
                            r.name, r.channel_count, r.source_id
                        ));
                        view.load();
                        view.iptv_sel = Some(r.source_id);
                        view.iptv_active_group = None;
                        view.iptv_view = IptvView::Channels;
                        view.iptv_tab_reload(cx);
                    }
                    Ok((Err(e), _)) => {
                        view.iptv_tab_note = Some(format!("IPTV list: nothing written — {e}"));
                        cx.notify();
                    }
                    Err(e) => {
                        view.iptv_tab_note = Some(format!("IPTV list: nothing written — {e}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// IPTV tab: resolve a channel to its stream URL + mpv header fields and play
    /// it (the reference `iptv_play`, minus the mpv hand-off which is here).
    fn iptv_play_channel(&mut self, channel_id: i64, cx: &mut Context<Self>) {
        let play = paths::default_db_path()
            .and_then(|p| db::open_read_only(&p).map_err(|e| e.to_string()))
            .and_then(|conn| iptv::iptv_play(&conn, channel_id));
        match play {
            Ok(p) => {
                let headers = p.header_fields();
                let hdr = if headers.trim().is_empty() { None } else { Some(headers) };
                self.iptv_tab_note = Some(format!("IPTV: playing “{}”…", p.name));
                self.play_path_with_headers(p.play_url, hdr, Some(p.name), cx);
            }
            Err(e) => {
                self.iptv_tab_note = Some(format!("IPTV play: nothing played — {e}"));
                cx.notify();
            }
        }
    }

    /// IPTV tab: star / unstar a channel (gated; reloads the tab).
    fn iptv_toggle_channel_fav(&mut self, channel_id: i64, name: String, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.iptv_tab_note = Some(sources_ui::IPTV_ADD_READONLY_NOTE.into());
            cx.notify();
            return;
        }
        let backed = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match backed {
            Ok((conn, backup)) => {
                let res = iptv::iptv_toggle_fav_channel_gated(&conn, &writes::WriteGate::Allowed, channel_id);
                let bak = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                match res {
                    Ok(t) => {
                        self.iptv_tab_note = Some(format!(
                            "IPTV favourite: “{name}” {} (pre-write backup {bak}).",
                            if t.favorited { "starred" } else { "unstarred" }
                        ));
                        self.iptv_tab_reload(cx);
                    }
                    Err(e) => {
                        self.iptv_tab_note = Some(format!("IPTV favourite: nothing written — {e}"));
                        cx.notify();
                    }
                }
            }
            Err(e) => {
                self.iptv_tab_note = Some(format!("IPTV favourite: nothing written — {e}"));
                cx.notify();
            }
        }
    }

    /// IPTV tab: star / unstar a category for a source (gated; reloads the tab).
    fn iptv_toggle_group_fav(&mut self, source_id: i64, group: String, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.iptv_tab_note = Some(sources_ui::IPTV_ADD_READONLY_NOTE.into());
            cx.notify();
            return;
        }
        let backed = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match backed {
            Ok((conn, backup)) => {
                let res =
                    iptv::iptv_toggle_fav_group_gated(&conn, &writes::WriteGate::Allowed, source_id, &group);
                let bak = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                match res {
                    Ok(t) => {
                        self.iptv_tab_note = Some(format!(
                            "IPTV category: “{group}” {} (pre-write backup {bak}).",
                            if t.favorited { "starred" } else { "unstarred" }
                        ));
                        self.iptv_tab_reload(cx);
                    }
                    Err(e) => {
                        self.iptv_tab_note = Some(format!("IPTV category: nothing written — {e}"));
                        cx.notify();
                    }
                }
            }
            Err(e) => {
                self.iptv_tab_note = Some(format!("IPTV category: nothing written — {e}"));
                cx.notify();
            }
        }
    }

    /// IPTV tab: remove a source and all its channels (gated; reloads).
    fn iptv_remove_source_tab(&mut self, source_id: i64, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.iptv_tab_note = Some(sources_ui::IPTV_ADD_READONLY_NOTE.into());
            cx.notify();
            return;
        }
        let backed = paths::default_db_path().and_then(|p| {
            writes::open_write_session(&p, writes::WriteGate::Allowed, writes::now_unix())
                .map_err(|e| e.to_string())
        });
        match backed {
            Ok((conn, backup)) => {
                let res = iptv::iptv_remove_source_gated(&conn, &writes::WriteGate::Allowed, source_id);
                let bak = backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                match res {
                    Ok(()) => {
                        self.iptv_tab_note = Some(format!("IPTV source removed (pre-write backup {bak})."));
                        if self.iptv_sel == Some(source_id) {
                            self.iptv_sel = None;
                        }
                        self.load();
                        if self.iptv_sel.is_none() {
                            if let Ok(srcs) = &self.iptv_sources {
                                self.iptv_sel = srcs.first().map(|s| s.id);
                            }
                        }
                        self.iptv_active_group = None;
                        self.iptv_tab_reload(cx);
                    }
                    Err(e) => {
                        self.iptv_tab_note = Some(format!("IPTV remove: nothing written — {e}"));
                        cx.notify();
                    }
                }
            }
            Err(e) => {
                self.iptv_tab_note = Some(format!("IPTV remove: nothing written — {e}"));
                cx.notify();
            }
        }
    }

    /// Discover (Movies) → IPTV tab body. Reference `Iptv.tsx`: a playlist
    /// loader, a source chip row, a category sidebar (with the pinned Favorites
    /// entry and the rare-category fold), and a searchable channel grid. Every
    /// Play resolves the channel to a stream URL + mpv header fields
    /// (`iptv_play`). Honest loading / empty / error states; no invented rows.
    fn render_iptv_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let sources: Vec<iptv::IptvSource> = self.iptv_sources.as_ref().map(|v| v.clone()).unwrap_or_default();
        let active_name = self
            .iptv_sel
            .and_then(|id| sources.iter().find(|s| s.id == id).map(|s| s.name.clone()));
        let fav_total = iptv_ui::fav_total(self.iptv_fav_groups.len(), self.iptv_fav_channel_count);
        let view = self.iptv_view;
        let active_group = self.iptv_active_group.clone();
        let has_sources = !sources.is_empty();
        let gate_open = writes::WriteGate::from_env().is_allowed();
        let search_ph = iptv_ui::search_placeholder(view);
        let count_label = match view {
            IptvView::Favorites => iptv_ui::favorites_label(fav_total),
            IptvView::Channels => iptv_ui::channels_label(self.iptv_total, active_name.as_deref()),
        };

        let head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.))
            .child(div().text_size(px(17.)).font_weight(FontWeight::BOLD).text_color(t.text).child("IPTV"))
            .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).child(count_label));

        // ── Playlist loader ──
        let loader = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .text_size(px(theme::TEXT_UI))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .child("Load a playlist"),
            )
            .child(div().text_size(px(11.5)).text_color(t.text_dim).child(
                "Paste an M3U/M3U8 URL, or load a local playlist file. The free public iptv-org catalogue works out of the box.",
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(self.source_field(
                        SourceField::IptvUrlTab,
                        &self.iptv_add_url,
                        "https://example.com/playlist.m3u",
                        window,
                        cx,
                    ))
                    .child(self.src_button(("iptv-load-url", 0), "Load URL".into(), cx, |this, cx| {
                        let u = this.iptv_add_url.clone();
                        this.iptv_load_playlist(true, u, cx);
                    }))
                    .child(self.src_button(("iptv-sample", 0), "Sample (iptv-org)".into(), cx, |this, cx| {
                        this.iptv_load_playlist(true, iptv_ui::DEFAULT_PLAYLIST.to_string(), cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(self.source_field(
                        SourceField::IptvFileTab,
                        &self.iptv_add_file,
                        "path to a local .m3u file",
                        window,
                        cx,
                    ))
                    .child(self.src_button(("iptv-load-file", 0), "Load file…".into(), cx, |this, cx| {
                        let f = this.iptv_add_file.clone();
                        this.iptv_load_playlist(false, f, cx);
                    })),
            )
            .child(div().text_size(px(10.)).text_color(t.text_faint).child(if gate_open {
                "Adding downloads the list and writes iptv_sources / iptv_channels through the write gate (pre-write backup of hub.db)."
            } else {
                "Adding needs GALAHUB_ALLOW_WRITES=1 and a restart — this build holds hub.db read-only."
            }));

        // ── Source chips ──
        let mut chips = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (i, s) in sources.iter().enumerate() {
            let id = s.id;
            let active = self.iptv_sel == Some(id) && view == IptvView::Channels;
            let name = s.name.clone();
            let cnt = s.channel_count;
            chips = chips.child(
                div()
                    .id(("iptv-chip", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .when(active, |d| {
                        d.bg(t.accent_soft).border_1().border_color(t.accent).text_color(t.accent)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.iptv_select_source(id, cx)))
                    .child(div().text_size(px(theme::TEXT_UI)).child(name))
                    .child(
                        div()
                            .px(px(7.))
                            .py(px(1.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.bg3)
                            .text_size(px(10.5))
                            .text_color(t.text_dim)
                            .child(format!("{cnt}")),
                    )
                    .child(
                        div()
                            .id(("iptv-chip-x", i))
                            .text_size(px(11.))
                            .text_color(t.text_faint)
                            .cursor_pointer()
                            .hover(|s| s.text_color(t.danger))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.iptv_remove_source_tab(id, cx);
                            }))
                            .child("✕"),
                    ),
            );
        }

        // ── Category sidebar ──
        let mut side = div()
            .id("iptv-sidebar")
            .flex()
            .flex_col()
            .gap(px(2.))
            .w(px(200.))
            .flex_none()
            .min_h(px(0.))
            .overflow_y_scroll();
        side = side.child(
            div()
                .id("iptv-fav-entry")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(11.))
                .py(px(8.))
                .rounded(px(10.))
                .when(view == IptvView::Favorites, |d| d.bg(t.accent_soft).text_color(t.accent))
                .when(view != IptvView::Favorites, |d| {
                    d.text_color(t.text_dim).hover(|s| s.bg(t.bg3).text_color(t.text))
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.iptv_set_view(IptvView::Favorites, cx)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(div().text_color(t.accent).child("★"))
                        .child("Favorites"),
                )
                .child(div().text_size(px(11.)).text_color(t.text_faint).child(format!("{fav_total}"))),
        );

        if view == IptvView::Favorites {
            side = side.child(
                div()
                    .px(px(10.))
                    .pt(px(10.))
                    .pb(px(4.))
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_faint)
                    .child("STARRED CATEGORIES"),
            );
            if self.iptv_fav_groups.is_empty() {
                side = side.child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .text_color(t.text_dim)
                        .child("No starred categories"),
                );
            } else {
                for (i, fg) in self.iptv_fav_groups.clone().into_iter().enumerate() {
                    let sid = fg.source_id;
                    let gname_click = fg.name.clone();
                    let gname_star = fg.name.clone();
                    let cnt = fg.count;
                    side = side.child(
                        div()
                            .id(("iptv-fav-group", i))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .px(px(11.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .text_color(t.text_dim)
                            .hover(|s| s.bg(t.bg3).text_color(t.text))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.iptv_select_group(Some(gname_click.clone()), cx)
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .text_size(px(12.5))
                                    .child(fg.name.clone()),
                            )
                            .child(div().text_size(px(11.)).text_color(t.text_faint).child(format!("{cnt}")))
                            .child(
                                div()
                                    .id(("iptv-fav-group-star", i))
                                    .text_color(t.accent)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.iptv_toggle_group_fav(sid, gname_star.clone(), cx);
                                    }))
                                    .child("★"),
                            ),
                    );
                }
            }
        } else {
            side = side.child(
                div().child(self.source_field(
                    SourceField::IptvGroupSearch,
                    &self.iptv_group_search,
                    "Filter categories…",
                    window,
                    cx,
                )),
            );
            let all_active = active_group.is_none();
            side = side.child(
                div()
                    .id("iptv-all-cats")
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(11.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .when(all_active, |d| d.bg(t.accent_soft).text_color(t.accent))
                    .when(!all_active, |d| d.text_color(t.text_dim).hover(|s| s.bg(t.bg3).text_color(t.text)))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.iptv_select_group(None, cx)))
                    .child(div().flex_1().min_w(px(0.)).child("All categories"))
                    .child(div().text_size(px(11.)).text_color(t.text_faint).child(format!("{}", self.iptv_groups.len()))),
            );

            let sorted = iptv_ui::sort_groups(&self.iptv_groups);
            let searched = iptv_ui::filter_groups(&sorted, &self.iptv_group_search);
            let searching = !self.iptv_group_search.trim().is_empty();
            let (main, rare) = iptv_ui::split_groups(&searched, searching);
            for (i, g) in main.iter().enumerate() {
                side = side.child(self.iptv_group_row(i, g, &active_group, cx));
            }
            if !rare.is_empty() && !self.iptv_show_rare {
                side = side.child(
                    div()
                        .id("iptv-more-groups")
                        .px(px(11.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .text_size(px(12.))
                        .text_color(t.accent)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg3))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.iptv_show_rare = true;
                            cx.notify();
                        }))
                        .child(iptv_ui::show_more_label(rare.len())),
                );
            }
            if self.iptv_show_rare {
                let base = main.len();
                for (i, g) in rare.iter().enumerate() {
                    side = side.child(self.iptv_group_row(base + i, g, &active_group, cx));
                }
                if !rare.is_empty() {
                    side = side.child(
                        div()
                            .id("iptv-fewer-groups")
                            .px(px(11.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .text_size(px(12.))
                            .text_color(t.accent)
                            .cursor_pointer()
                            .hover(|s| s.bg(t.bg3))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.iptv_show_rare = false;
                                cx.notify();
                            }))
                            .child("Show fewer"),
                    );
                }
            }
        }

        // ── Channel list ──
        let mut grid = div()
            .id("iptv-grid")
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(12.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        match view {
            IptvView::Favorites => {
                if self.iptv_fav_channels.is_empty() {
                    grid = grid.child(self.src_empty(iptv_ui::empty_fav_label(fav_total)));
                } else {
                    for (i, c) in self.iptv_fav_channels.clone().into_iter().enumerate() {
                        grid = grid.child(self.iptv_channel_card(i, &c, cx));
                    }
                }
            }
            IptvView::Channels => {
                if self.iptv_channels.is_empty() {
                    grid = grid.child(self.src_empty(iptv_ui::empty_channels_label(has_sources)));
                } else {
                    for (i, c) in self.iptv_channels.clone().into_iter().enumerate() {
                        grid = grid.child(self.iptv_channel_card(i, &c, cx));
                    }
                }
            }
        }

        let shown = match view {
            IptvView::Channels => self.iptv_channels.len(),
            IptvView::Favorites => self.iptv_fav_channels.len(),
        };
        let total = match view {
            IptvView::Channels => self.iptv_total,
            IptvView::Favorites => self.iptv_fav_channel_count,
        };
        let mut main = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .child(self.source_field(
                SourceField::IptvSearch,
                &self.iptv_search,
                search_ph,
                window,
                cx,
            ))
            .child(grid);
        if (shown as i64) < total {
            let label = if self.iptv_loading_more {
                "Loading more…".to_string()
            } else {
                iptv_ui::load_more_label(shown, total)
            };
            main = main.child(
                div().py(px(8.)).flex().justify_center().child(self.src_button(
                    ("iptv-load-more", 0),
                    label,
                    cx,
                    |this, cx| this.iptv_load_more(cx),
                )),
            );
        }

        let body = div()
            .flex()
            .flex_row()
            .gap(px(20.))
            .flex_1()
            .min_h(px(0.))
            .child(side)
            .child(main);

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .child(head)
            .child(loader);
        if let Some(note) = self.iptv_tab_note.clone() {
            col = col.child(self.source_note_bar(&note));
        }
        if has_sources {
            col = col.child(chips);
        }
        col = col.child(body);
        col.into_any_element()
    }

    /// One category row in the IPTV sidebar (name + count + star toggle).
    fn iptv_group_row(
        &self,
        i: usize,
        g: &iptv::IptvGroup,
        active_group: &Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let active = active_group.as_deref() == Some(g.name.as_str());
        let fav = g.favorited;
        let cnt = g.count;
        let source_id = self.iptv_sel;
        let name = g.name.clone();
        let name_click = name.clone();
        let name_star = name.clone();
        div()
            .id(("iptv-group", i))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .px(px(11.))
            .py(px(8.))
            .rounded(px(10.))
            .when(active, |d| d.bg(t.accent_soft).text_color(t.accent).font_weight(FontWeight::SEMIBOLD))
            .when(!active, |d| d.text_color(t.text_dim).hover(|s| s.bg(t.bg3).text_color(t.text)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.iptv_select_group(Some(name_click.clone()), cx)
            }))
            .child(div().flex_1().min_w(px(0.)).overflow_hidden().text_size(px(12.5)).child(name))
            .child(div().text_size(px(11.)).text_color(t.text_faint).child(format!("{cnt}")))
            .child(
                div()
                    .id(("iptv-group-star", i))
                    .text_size(px(13.))
                    .text_color(if fav { t.accent } else { t.text_faint })
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(sid) = source_id {
                            this.iptv_toggle_group_fav(sid, name_star.clone(), cx);
                        }
                    }))
                    .child(if fav { "★" } else { "☆" }),
            )
            .into_any_element()
    }

    /// The 40px logo tile for a channel: the cached real logo when downloaded,
    /// else the honest 📺 placeholder.
    fn iptv_logo_box(&self, ch: &iptv::IptvChannel) -> gpui_kit::Div {
        let t = self.theme.clone();
        let base = div()
            .flex_none()
            .w(px(40.))
            .h(px(40.))
            .rounded(px(9.))
            .bg(t.bg3)
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden();
        match ch.logo.as_deref().and_then(|u| iptv_ui::logo_file(&self.art_root, u)) {
            Some(file) => base.child(
                img(file)
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Contain)
                    .image_cache(&self.art_cache),
            ),
            None => base.child(div().text_size(px(18.)).text_color(t.text_dim).child("📺")),
        }
    }

    /// One channel card in the IPTV grid: logo + name + group, a star toggle,
    /// and click-to-play.
    fn iptv_channel_card(
        &self,
        i: usize,
        ch: &iptv::IptvChannel,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let id = ch.id;
        let fav = ch.favorited;
        let sub = iptv_ui::channel_sub(ch);
        let name = ch.name.clone();
        let name_star = ch.name.clone();
        div()
            .id(("iptv-card", i))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .w(px(230.))
            .p(px(10.))
            .rounded(px(14.))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .cursor_pointer()
            .hover(|s| s.border_color(t.border_strong).bg(t.bg3))
            .on_click(cx.listener(move |this, _, _, cx| this.iptv_play_channel(id, cx)))
            .child(self.iptv_logo_box(ch))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .flex_1()
                    .min_w(px(0.))
                    .child(div().text_size(px(12.5)).text_color(t.text).overflow_hidden().child(name))
                    .when(!sub.is_empty(), |d| {
                        d.child(div().text_size(px(11.)).text_color(t.text_faint).overflow_hidden().child(sub))
                    }),
            )
            .child(
                div()
                    .id(("iptv-card-star", i))
                    .flex_none()
                    .text_size(px(13.))
                    .text_color(if fav { t.accent } else { t.text_faint })
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.iptv_toggle_channel_fav(id, name_star.clone(), cx);
                    }))
                    .child(if fav { "★" } else { "☆" }),
            )
            .into_any_element()
    }

    /// Discover / Movies (owner wave 2b): the NEPU catalog **hub**. There are no
    /// library rows and no SOURCES pane — the live NEPU catalog is the whole
    /// page. Five tabs (Movies / Series / Cartoons / 4K / 3D) drive a filtered
    /// browse; Sort / Quality / Genre cycle as pills plus a Clear-filters pill,
    /// and an honest "Catalog sources" row names NEPU (active) and the
    /// not-yet-wired Movy / Cinejoy / TMDB-popular entries.
    // ── Discover HUB tab render ──

    /// The Hub tab body: a STATS / RELEASES sub-tab strip + the selected pane,
    /// plus any honest Hub action note (heart toggle / NEPU check).
    fn render_hub(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        // Sub-tab strip.
        let mut strip = div().flex().flex_row().items_center().gap(px(8.));
        for (i, st) in HubTab::ALL.into_iter().enumerate() {
            let active = st == self.hub_tab;
            let p = div()
                .id(("hub-subtab", i))
                .px(px(14.))
                .py(px(6.))
                .rounded(px(theme::RADIUS_PILL))
                .text_size(px(theme::TEXT_UI))
                .cursor_pointer()
                .when(active, |d| {
                    d.bg(t.accent)
                        .text_color(t.on_accent)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |d| {
                    d.bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .text_color(t.text_dim)
                        .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.hub_tab != st {
                        this.hub_tab = st;
                        this.hub_note = None;
                        if st == HubTab::Releases {
                            this.ensure_hub_media(cx);
                        }
                        let _ = window;
                        cx.notify();
                    }
                }))
                .child(st.label());
            strip = strip.child(p);
        }

        let body: AnyElement = match self.hub_tab {
            HubTab::Stats => self.render_hub_stats(cx),
            HubTab::Releases => self.render_hub_releases(window, cx),
        };

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(strip);
        if let Some(note) = self.hub_note.clone() {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .line_clamp(3)
                    .child(note),
            );
        }
        col.child(body).into_any_element()
    }

    /// The Hub → STATS pane: real watch-history aggregates (or the honest empty
    /// state), mirroring `WatchStats.tsx`.
    fn render_hub_stats(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let mut col = div()
            .id("hub-stats-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(14.))
            .overflow_y_scroll()
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .child("Your watch stats"),
            );

        match &self.hub_stats {
            Err(e) => {
                col = col.child(hub_panel(&t, &format!("Watch stats unavailable — {e}")));
            }
            Ok(s) if !s.has_data => {
                col = col.child(
                    div()
                        .p(px(24.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(30.))
                                .text_color(t.text_faint)
                                .child("◔"),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(t.text_dim)
                                .child("Watch something to build your stats"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(t.text_faint)
                                .child("Your hours, top titles and streak will appear here once you start watching."),
                        ),
                );
            }
            Ok(s) => {
                // Hero: total hours watched.
                col = col.child(
                    div()
                        .p(px(20.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(linear_gradient(
                            120.,
                            linear_color_stop(t.bg3, 0.),
                            linear_color_stop(t.bg2, 1.),
                        ))
                        .border_1()
                        .border_color(t.accent)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(40.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.accent)
                                .child(watch_stats::fmt_hours(s.total_hours_watched)),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(t.text_dim)
                                .child("hours watched"),
                        ),
                );
                // Grid: items watched · hours this week · day streak.
                let item_label = if s.items_watched_count == 1 {
                    "item watched"
                } else {
                    "items watched"
                };
                let mut grid = div().flex().flex_row().flex_wrap().gap(px(10.));
                for (value, label) in [
                    (s.items_watched_count.to_string(), item_label.to_string()),
                    (watch_stats::fmt_hours(s.this_week_hours), "hours this week".to_string()),
                    (s.streak_days.to_string(), "day streak".to_string()),
                ] {
                    grid = grid.child(
                        div()
                            .flex_1()
                            .min_w(px(120.))
                            .p(px(14.))
                            .rounded(px(theme::RADIUS_CARD))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(22.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.text)
                                    .child(value),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(t.text_faint)
                                    .child(label),
                            ),
                    );
                }
                col = col.child(grid);
                // Top titles.
                col = col.child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text_dim)
                        .child("Top titles"),
                );
                if s.top_titles.is_empty() {
                    col = col.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(t.text_faint)
                            .child("No library titles matched your history yet."),
                    );
                } else {
                    for (i, tt) in s.top_titles.iter().enumerate() {
                        col = col.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(12.))
                                .px(px(12.))
                                .py(px(8.))
                                .rounded(px(10.))
                                .bg(t.bg2)
                                .child(
                                    div()
                                        .w(px(20.))
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(t.accent)
                                        .child(format!("{}", i + 1)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(12.5))
                                        .text_color(t.text)
                                        .line_clamp(1)
                                        .text_ellipsis()
                                        .child(tt.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(t.text_dim)
                                        .child(watch_stats::fmt_duration(tt.seconds)),
                                ),
                        );
                    }
                }
            }
        }
        let _ = cx;
        col.into_any_element()
    }

    /// The Hub → RELEASES pane: the hearted-release NEPU check bar, the Upcoming
    /// Movies / On TV toggle, and the real TMDB grid grouped into Recently
    /// released / Upcoming / TBA (reference `ReleaseWatcher.tsx`).
    fn render_hub_releases(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let _ = window;
        // ── Check bar: run the hearted → NEPU check now.
        let hearted = self
            .watchlist
            .as_ref()
            .map(|rows| rows.iter().filter(|w| w.watched).count())
            .unwrap_or(0);
        let running = self.hub_check_running;
        let label = if running { "Checking NEPU…" } else { "Run now — check hearted releases" };
        let mut btn = div()
            .id("hub-check-hearted")
            .px(px(12.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .child(label);
        btn = if running {
            btn.bg(t.bg2).border_1().border_color(t.border).text_color(t.text_faint)
        } else {
            btn.bg(t.bg2)
                .border_1()
                .border_color(t.border_strong)
                .text_color(t.text)
                .cursor_pointer()
                .hover(|s| s.bg(t.accent_soft).text_color(t.text))
                .on_click(cx.listener(|this, _, window, cx| this.run_release_check(window, cx)))
        };
        let checkbar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(btn)
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_faint)
                    .child(if hearted > 0 {
                        format!("{hearted} hearted release(s) on your watchlist")
                    } else {
                        "No hearted releases yet — heart a title below.".to_string()
                    }),
            );

        // ── Kind toggle (Upcoming Movies / On TV) + Refresh.
        let mut kind_row = div().flex().flex_row().items_center().gap(px(8.));
        for (i, (kind, klabel)) in [(ReleaseKind::Movie, "Upcoming Movies"), (ReleaseKind::Tv, "On TV")]
            .into_iter()
            .enumerate()
        {
            let active = self.hub_release_kind == kind;
            kind_row = kind_row.child(
                div()
                    .id(("hub-kind", i))
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_TAG))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| this.hub_set_kind(kind, cx)))
                    .child(klabel),
            );
        }
        let loading = self.hub_media_loading;
        kind_row = kind_row.child(
            div()
                .id("hub-refresh")
                .px(px(12.))
                .py(px(5.))
                .rounded(px(theme::RADIUS_PILL))
                .bg(t.bg2)
                .border_1()
                .border_color(t.border)
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_dim)
                .cursor_pointer()
                .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.hub_media = None;
                    this.ensure_hub_media(cx);
                }))
                .child(if loading { "Loading…" } else { "↻ Refresh" }),
        );

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(checkbar)
            .child(kind_row);

        // ── Body: honest loading / not-connected / error / empty / grid.
        match &self.hub_media {
            None if loading => {
                col = col.child(hub_panel(&t, "Loading releases…"));
            }
            Some(Err(e)) if e == settings::TMDB_KEY_MISSING_NOTE => {
                col = col.child(
                    div()
                        .p(px(20.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(div().text_size(px(24.)).child("🎬"))
                        .child(div().text_size(px(13.)).text_color(t.text).child("Not connected — add a TMDB API key in Settings"))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(t.text_faint)
                                .child("Upcoming movies and TV shows come from The Movie Database. Add a v3 API key in Settings to see what's releasing. No rows are invented."),
                        ),
                );
            }
            Some(Err(e)) => {
                col = col.child(hub_panel(&t, &format!("Could not load releases — {e}")));
            }
            Some(Ok(items)) => {
                let now = writes::now_unix();
                let (y, m, d) = releases::ymd_from_unix(now);
                let today = format!("{y:04}-{m:02}-{d:02}");
                let today_days = releases::days_from_civil(y, m, d);
                let (cy, cm, cd) = releases::civil_from_days(today_days - RELEASE_RECENT_WINDOW_DAYS);
                let cutoff = format!("{cy:04}-{cm:02}-{cd:02}");
                let groups = group_release_media(items.clone(), &today, &cutoff);
                if groups.released.is_empty() && groups.upcoming.is_empty() && groups.tba.is_empty() {
                    col = col.child(hub_panel(
                        &t,
                        &format!(
                            "No upcoming {} found on TMDB — an honest empty result.",
                            if self.hub_release_kind == ReleaseKind::Movie { "movies" } else { "shows" }
                        ),
                    ));
                } else {
                    for (title, rows) in [
                        ("Recently released", &groups.released),
                        ("Upcoming", &groups.upcoming),
                        ("Release date TBA", &groups.tba),
                    ] {
                        if rows.is_empty() {
                            continue;
                        }
                        col = col.child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text_dim)
                                .child(title.to_string()),
                        );
                        let mut wall = div().flex().flex_row().flex_wrap().gap(px(10.));
                        for it in rows.iter() {
                            wall = wall.child(self.render_release_card(it, cx));
                        }
                        col = col.child(wall);
                    }
                }
            }
            None => {
                col = col.child(hub_panel(&t, "Loading releases…"));
            }
        }
        col.into_any_element()
    }

    /// One RELEASES grid card: the real poster (or the honest gradient tile), a
    /// ♡/♥ heart button (gated `releases_watchlist` toggle), the title + date.
    fn render_release_card(&self, item: &UpcomingItem, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let tracked = self.is_release_tracked(&item.kind, item.tmdb_id);
        let poster_url = releases::upcoming_poster_url(item.poster_path.as_deref());
        let art = poster_url
            .as_deref()
            .and_then(|u| art::poster_for_url(&self.art_root, u));
        let poster: AnyElement = match art {
            Some(path) => img(path)
                .w(relative(1.))
                .h(px(210.))
                .object_fit(ObjectFit::Cover)
                .rounded_t(px(theme::RADIUS_CARD))
                .into_any_element(),
            None => div()
                .w(relative(1.))
                .h(px(210.))
                .rounded_t(px(theme::RADIUS_CARD))
                .bg(linear_gradient(
                    160.,
                    linear_color_stop(t.bg3, 0.),
                    linear_color_stop(t.bg2, 1.),
                ))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .text_color(t.text_faint)
                .child(if item.poster_path.is_some() { "Loading poster…" } else { "No poster" })
                .into_any_element(),
        };
        let heart = div()
            .id(("release-heart", item.tmdb_id as usize))
            .absolute()
            .top(px(6.))
            .right(px(6.))
            .w(px(26.))
            .h(px(26.))
            .rounded(px(13.))
            .bg(t.bg)
            .border_1()
            .border_color(if tracked { t.accent } else { t.border })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(13.))
            .text_color(if tracked { t.accent } else { t.text_dim })
            .cursor_pointer()
            .child(if tracked { "♥" } else { "♡" })
            .on_click(cx.listener({
                let item = item.clone();
                move |this, _, _window, cx| this.toggle_release_heart(&item, cx)
            }));
        let date = if item.release_date.trim().is_empty() {
            "Release date TBA".to_string()
        } else {
            item.release_date.clone()
        };
        div()
            .w(px(150.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(div().relative().child(poster).child(heart))
            .child(
                div()
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(t.text)
                            .line_clamp(2)
                            .child(item.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(t.text_faint)
                            .child(date),
                    ),
            )
            .into_any_element()
    }

    /// The Discover catalog wall (or an honest empty/loading/error panel),
    /// reusing the shared catalog card renderer + PLAY path.

    fn render_discover_nepu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        // Nepu.tsx parity: an open title detail replaces the whole catalog view.
        if let Some(page) = self.catalog_detail.clone() {
            return self.render_catalog_detail(&page, cx);
        }
        self.ensure_discover_catalog(window, cx);
        let state = self.slot_state(CatSlot::Discover).clone();

        // ── Catalog sources row (honest placeholders, no fake rows) ──
        let mut sources = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_faint)
                    .child("CATALOG SOURCES"),
            );
        for (name, ok) in [
            ("NEPU", true),
            ("Movy", false),
            ("Cinejoy", false),
            ("TMDB popular", false),
        ] {
            let label = if ok {
                format!("{name} · active")
            } else {
                format!("{name} · no catalog API")
            };
            sources = sources.child(
                div()
                    .px(px(10.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_TAG))
                    .when(ok, |d| {
                        d.bg(t.accent_soft)
                            .text_color(t.accent)
                            .border_1()
                            .border_color(t.accent)
                    })
                    .when(!ok, |d| {
                        d.bg(t.bg2)
                            .text_color(t.text_faint)
                            .border_1()
                            .border_color(t.border)
                    })
                    .child(label),
            );
        }

        // ── Tab pills (Movies / Series / Cartoons / 4K / 3D) ──
        let mut tabs = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (i, pill) in catalog_filters::tab_pills().into_iter().enumerate() {
            let active = pill.id == self.discover_sel.tab_id;
            let supported = pill.supported;
            let tab_id = pill.id.clone();
            let mut p = div()
                .id(("disc-tab", i))
                .px(px(14.))
                .py(px(6.))
                .rounded(px(theme::RADIUS_PILL))
                .text_size(px(theme::TEXT_UI))
                .when(active, |d| {
                    d.bg(t.accent)
                        .text_color(t.on_accent)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active && supported, |d| {
                    d.bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .text_color(t.text_dim)
                        .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                })
                .when(!supported, |d| d.bg(t.bg).text_color(t.text_faint));
            if supported {
                p = p.cursor_pointer().on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.catalog_search = CatalogState::Idle;
                        this.catalog_search_term.clear();
                        if this.discover_sel.set_tab(&tab_id) {
                            this.discover_reload(window, cx);
                        }
                        cx.notify();
                    },
                ));
            }
            tabs = tabs.child(p.child(pill.label));
        }

        // ── Filter pills (Sort / Quality / Genre) + Clear + Reload ──
        let mut filters = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (i, ctrl) in catalog_filters::filter_controls().into_iter().enumerate() {
            let key = ctrl.key.clone();
            let value = self.discover_sel.value_label(&key);
            let active = !self.discover_sel.get(&key).is_empty();
            let label = format!("{}: {value} ▾", ctrl.label);
            filters = filters.child(
                div()
                    .id(("disc-filter", i))
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_TAG))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent_soft)
                            .text_color(t.accent)
                            .border_1()
                            .border_color(t.accent)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.catalog_search = CatalogState::Idle;
                        this.catalog_search_term.clear();
                        this.discover_sel.cycle(&key);
                        this.discover_reload(window, cx);
                    }))
                    .child(label),
            );
        }
        if self.discover_sel.is_filtered() {
            filters = filters.child(
                div()
                    .id("disc-clear")
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.accent).text_color(t.accent))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.discover_sel.clear_filters();
                        this.discover_reload(window, cx);
                    }))
                    .child("✕ Clear filters"),
            );
        }
        filters = filters.child(
            div()
                .id("disc-reload")
                .px(px(12.))
                .py(px(5.))
                .rounded(px(theme::RADIUS_PILL))
                .bg(t.bg2)
                .border_1()
                .border_color(t.border)
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_dim)
                .cursor_pointer()
                .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.catalog_search = CatalogState::Idle;
                    this.catalog_search_term.clear();
                    this.discover_reload(window, cx);
                }))
                .child("↻ Reload catalog"),
        );

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(tabs)
            .child(filters);
        if let Some(note) = &self.discover_catalog_note {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }
        if matches!(self.catalog_search, CatalogState::Idle) {
            col = col.child(self.render_discover_body(&state, cx));
        } else {
            col = col.child(self.render_search_body(cx));
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))

            .child(sources)
            .child(self.render_catalog_search_box(window, cx))
            .child(col)
            .into_any_element()
    }

    /// The Discover catalog wall (or an honest empty/loading/error panel),
    /// reusing the shared catalog card renderer + PLAY path.
    fn render_discover_body(
        &mut self,
        state: &CatalogState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let mut wall = div()
            .id("discover-scroll")
            .flex()
            .flex_col()
            .gap(px(10.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        match state {
            CatalogState::Idle | CatalogState::Loading { .. } => {
                wall = wall.child(self.catalog_panel(&format!("Loading NEPU catalog ({})…", catalog::short_source(&self.discover_sel.tab_id))));
            }
            CatalogState::Error(e) => {
                wall = wall.child(self.catalog_panel(&format!(
                    "NEPU catalog failed — {e}. It may be a Cloudflare challenge or a timeout; press ↻ Reload catalog to retry."
                )));
            }
            CatalogState::Loaded(page) if page.cards.is_empty() => {
                wall = wall.child(self.catalog_panel(
                    "NEPU returned no rows for this tab + filters — an honest empty result, not an error.",
                ));
            }
            CatalogState::Loaded(page) => {
                for (ri, chunk) in page.cards.chunks(browse::MOVIE_COLS).enumerate() {
                    let mut r = div().flex().flex_row().items_start().gap(px(10.)).w(relative(1.));
                    for (ci, c) in chunk.iter().enumerate() {
                        r = r.child(self.render_catalog_card(c, ri * browse::MOVIE_COLS + ci, cx));
                    }
                    wall = wall.child(r);
                }
                if catalog::has_more(page) {
                    let appending = page.appending;
                    let label = if appending { "Loading more…" } else { "Load more ▾" };
                    let mut btn = div()
                        .id("disc-load-more")
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(relative(1.))
                        .py(px(10.))
                        .rounded(px(theme::RADIUS_PILL))
                        .text_size(px(theme::TEXT_UI))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label);
                    if appending {
                        btn = btn.bg(t.bg2).border_1().border_color(t.border).text_color(t.text_faint);
                    } else {
                        btn = btn
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border_strong)
                            .text_color(t.text)
                            .cursor_pointer()
                            .hover(|s| s.bg(t.accent_soft).text_color(t.text))
                            .on_click(cx.listener(|this, _, window, cx| this.discover_load_more(window, cx)));
                    }
                    wall = wall.child(btn);
                } else if !page.cards.is_empty() {
                    wall = wall.child(
                        div()
                            .py(px(6.))
                            .text_size(px(11.))
                            .text_color(t.text_faint)
                            .child("End of NEPU listing — no further pages."),
                    );
                }
            }
        }
        wall.into_any_element()
    }


    /// The Anime tab (owner wave 2b): a FEATURE hero — the biggest / most
    /// popular of the loaded NEPU `/anime` catalog rows, rotating between the
    /// top few — above the live NEPU anime catalog grid (the shared card
    /// renderer, Load more, per-card PLAY). No library rows; the catalog loads
    /// on open.
    fn render_anime(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        self.ensure_anime_catalog(window, cx);
        let state = self.catalog_state(CatalogTab::Anime).clone();
        let sub = catalog::status_line(&state, CatalogTab::Anime);

        let slides = self.anime_feature_slides();
        let n = slides.len();
        if n >= 2 {
            self.ensure_anime_hero_timer(cx);
        }
        let idx = catalog::feature_slide(n, self.anime_hero_tick);
        self.anime_hero = idx;
        // The feature hero only renders once there is a real row to feature: a
        // 300 px empty box while loading looked broken (and the body panel
        // already carries the honest loading/error text).
        let hero: Option<AnyElement> = match slides.get(idx) {
            Some(card) => Some(self.render_anime_hero(card, n, idx, cx)),
            None if matches!(state, CatalogState::Error(_)) => Some(
                div()
                    .w(relative(1.))
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_UI))
                    .text_color(t.text_dim)
                    .child(match &state {
                        CatalogState::Error(e) => format!("NEPU anime catalog unavailable — {e}"),
                        _ => String::new(),
                    })
                    .into_any_element(),
            ),
            None => None,
        };

        let body = self.render_catalog_body(CatalogTab::Anime, &state, cx);

        // Content chips (Series / Movies map to NEPU's anime categories) plus
        // the SUB / DUB audio toggle (concept I2).
        let mut chips_row = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (ci, chip) in browse::ANIME_CHIPS.into_iter().enumerate() {
            let active = self.anime_chip == chip;
            chips_row = chips_row.child(
                div()
                    .id(("anime-chip", ci))
                    .px(px(14.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent)
                            .text_color(t.on_accent)
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|st| st.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.anime_chip != chip {
                            this.anime_chip = chip;
                            if chip.category_changes_catalog() {
                                this.reload_anime(window, cx);
                            } else {
                                cx.notify();
                            }
                        }
                    }))
                    .child(chip.label()),
            );
        }
        chips_row = chips_row.child(div().w(px(1.)).h(px(20.)).bg(t.border));
        for (ai, audio) in [AnimeAudio::Sub, AnimeAudio::Dub].into_iter().enumerate() {
            let active = self.anime_audio == audio;
            chips_row = chips_row.child(
                div()
                    .id(("anime-audio", ai))
                    .px(px(14.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent).text_color(t.on_accent))
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|st| st.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.anime_audio != audio {
                            this.anime_audio = audio;
                            this.reload_anime(window, cx);
                        }
                    }))
                    .child(audio.label()),
            );
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(12.))
            .child(self.page_heading("Anime", Some(sub)))
            .child(chips_row)
            .when_some(hero, |d, h| d.child(h))
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_faint)
                    .child("Anime catalog source: NEPU (/anime). Other sources list no public anime catalog yet."),
            )
            .child(body)
            .into_any_element()
    }

    /// The Anime feature hero: real poster art (or the honest gradient tile),
    /// title + meta + a ▶ PLAY that resolves the card, plus slide dots.
    fn render_anime_hero(
        &self,
        card: &catalog::CatalogCard,
        n: usize,
        idx: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme.clone();
        let mut banner = div()
            .relative()
            .flex()
            .flex_col()
            .justify_end()
            .h(px(300.))
            .w(relative(1.))
            .rounded(px(theme::RADIUS_CARD))
            .overflow_hidden()
            .bg(linear_gradient(
                160.,
                linear_color_stop(t.bg3, 0.),
                linear_color_stop(t.bg2, 1.),
            ));
        if let Some(file) = art::poster_for_url(&self.art_root, &card.poster_url) {
            banner = banner.child(
                img(file)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(relative(1.))
                    .h(relative(1.))
                    .object_fit(ObjectFit::Cover)
                    .image_cache(&self.art_cache),
            );
        }
        // A dark scrim so the title/meta read on any poster (themes vary).
        banner = banner.child(
            div()
                .absolute()
                .left(px(0.))
                .right(px(0.))
                .bottom(px(0.))
                .h(px(180.))
                .bg(linear_gradient(
                    0.,
                    linear_color_stop(rgba(0x00000000), 0.),
                    linear_color_stop(rgba(0x000000d9), 1.),
                )),
        );
        let meta = if card.year.is_empty() {
            "NEPU · Anime".to_string()
        } else {
            format!("{} · NEPU · Anime", card.year)
        };
        let pill = catalog::card_pill(card);
        let card_for_click = card.clone();
        let mut dots = div().flex().flex_row().items_center().gap(px(6.));
        for k in 0..n {
            let active = k == idx;
            dots = dots.child(
                div()
                    .w(px(if active { 10. } else { 7. }))
                    .h(px(if active { 10. } else { 7. }))
                    .rounded(px(5.))
                    .bg(if active { t.accent } else { rgba(0xffffff66) }),
            );
        }
        banner = banner.child(
            div()
                .absolute()
                .left(px(24.))
                .right(px(24.))
                .bottom(px(20.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child("FEATURED ANIME"),
                )
                .child(
                    div()
                        .text_size(px(28.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0xffffff))
                        .line_clamp(1)
                        .text_ellipsis()
                        .child(card.title.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_UI))
                                .text_color(rgb(0xd6dbe6))
                                .child(meta),
                        )
                        .when(!pill.is_empty(), |d| {
                            d.child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(theme::RADIUS_PILL))
                                    .bg(rgba(0x00000099))
                                    .border_1()
                                    .border_color(rgba(0xffffff33))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .child(pill),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            div()
                                .id("anime-hero-play")
                                .px(px(18.))
                                .py(px(8.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent)
                                .text_color(t.on_accent)
                                .text_size(px(13.))
                                .font_weight(FontWeight::BOLD)
                                .cursor_pointer()
                                .hover(|s| s.bg(t.accent_hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.catalog_play(card_for_click.clone(), window, cx);
                                }))
                                .child("▶ PLAY"),
                        )
                        .child(dots),
                ),
        );
        banner.into_any_element()
    }

    /// Calendar page (I6): left month panel + right release list grouped by
    /// day, both from the real `releases_watchlist` rows (read-only; Track
    /// toggles write in U7).
    fn render_calendar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        // Whether a TMDB key is configured decides how the release grid is fed:
        // with one, the month's TMDB releases; without one, the real `nepu-release`
        // picks stored by HUB > RELEASES (the honest "On NEPU now" list).
        let tmdb_configured = self
            .settings_map
            .as_ref()
            .ok()
            .and_then(|m| m.get("tmdb_api_key"))
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let rows: Vec<WatchItem> = match &self.watchlist {
            Ok(v) => v.clone(),
            Err(msg) => {
                return div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .child(div().text_color(t.danger).font_weight(FontWeight::SEMIBOLD).child("Could not read releases_watchlist"))
                    .child(div().text_size(px(12.)).text_color(t.text_dim).child(msg.clone()))
                    .child(div().text_size(px(12.)).text_color(t.text_faint).child(format!("Path: {}", self.db_path)))
                    .into_any_element();
            }
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let today = releases::ymd_from_unix(now_secs);
        let (my, mm) = releases::shift_month(today.0, today.1, self.cal_month_offset);
        // Item C3: include ALL releases for the shown month — the user's tracked
        // watchlist PLUS every TMDB release (movie/TV) for that month, the
        // latter fetched off the UI thread and cached per month. `tracked` rows
        // carry the ✓ badge; untracked rows offer a real "+ Track".
        self.ensure_upcoming(my, mm, cx);
        let upcoming: Vec<UpcomingItem> = match self.cal_upcoming.get(&(my, mm)) {
            Some(Ok(v)) => v.clone(),
            _ => Vec::new(),
        };
        let merged = releases::merge_upcoming(&rows, &upcoming);
        let merged_items: Vec<WatchItem> = merged.iter().map(|r| r.as_watch_item()).collect();
        let total = merged_items.len();
        let tracked = merged_items.iter().filter(|w| w.watched).count();
        // L5: the list must match the header's selected month. A search spans the
        // whole merged list; otherwise filter the chip result to `(my, mm)` and
        // keep the rest as an honest count.
        let searching = !self.search.trim().is_empty();
        let search_text = self.search.trim().to_string();
        let all_shown = releases::filter(&merged_items, self.cal_chip, &self.search);
        let shown: Vec<WatchItem> = if searching {
            all_shown.clone()
        } else {
            all_shown
                .iter()
                .filter(|w| date_in_month(&w.release_date, my, mm))
                .cloned()
                .collect()
        };
        let outside = if searching { 0 } else { all_shown.len() - shown.len() };
        let cells = releases::month_cells(my, mm, &merged_items, today);

        // Chips row: All, Movies, TV, Anime, Tracked + month pill on the right.
        let mut chip_row = div().flex().flex_row().items_center().flex_wrap().gap(px(8.));
        for (i, chip) in releases::CAL_CHIPS.iter().enumerate() {
            let chip = *chip;
            let active = self.cal_chip == chip;
            chip_row = chip_row.child(
                div()
                    .id(("calchip", i))
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD))
                    .when(!active, |d| {
                        // L6: unselected chips are recessed (page bg + hairline),
                        // never a gold fill/outline — only the selected chip is
                        // gold-filled, so the state is unmistakable.
                        d.bg(t.bg)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cal_chip = chip;
                        this.discover_note = None;
                        cx.notify();
                    }))
                    .child(chip.label()),
            );
        }
        let month_pill = releases::month_label(my, mm);
        let rss_btn = div()
            .id("cal-rss")
            .px(px(12.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.accent_soft)
            .border_1()
            .border_color(t.accent)
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.accent)
            .cursor_pointer()
            .hover(|s| s.bg(t.accent).text_color(t.on_accent))
            .on_click(cx.listener(|this, _, _, cx| this.goto_page("rss", cx)))
            .child("⌁ Watchlist RSS");
        let chips = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(chip_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(rss_btn)
                    .child(
                        div()
                            .id("cal-month-pill")
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(theme::RADIUS_PILL))
                            .bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_dim)
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cal_month_offset = 0;
                                cx.notify();
                            }))
                            // A1-08: no "▾" — there is no month dropdown. The ‹ › nav in
                            // the panel shifts the month; this pill jumps back to the
                            // current month.
                            .child(month_pill.clone()),
                    ),
            );

        // Left: the (now larger) month panel.
        let mut grid = div().flex().flex_col().gap(px(4.));
        let mut wk = div().flex().flex_row().gap(px(2.));
        for d in ["M", "T", "W", "T", "F", "S", "S"] {
            wk = wk.child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .text_size(px(12.))
                    .text_color(t.text_faint)
                    .child(d),
            );
        }
        grid = grid.child(wk);
        for week in cells.chunks(7) {
            let mut r = div().flex().flex_row().gap(px(2.));
            for c in week {
                let mut cell = div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(2.))
                    .flex_1()
                    .h(px(44.))
                    .rounded(px(8.));
                if let Some(d) = c.day {
                    cell = cell
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(if c.is_today { t.accent } else { t.text })
                                .font_weight(if c.is_today { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                .child(d.to_string()),
                        )
                        .when(c.is_today, |e| {
                            e.bg(t.accent_soft).border_1().border_color(t.accent)
                        });
                    if c.has_release {
                        cell = cell.child(div().w(px(4.)).h(px(4.)).rounded(px(2.)).bg(t.accent));
                    }
                }
                r = r.child(cell);
            }
            grid = grid.child(r);
        }
        // Month nav lives in the panel header; ‹ › shift the shown month.
        let nav = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .id("cal-prev")
                    .w(px(32.))
                    .h(px(32.))
                    .rounded(px(16.))
                    .bg(t.bg)
                    .border_1()
                    .border_color(t.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(15.))
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cal_month_offset -= 1;
                        cx.notify();
                    }))
                    .child("‹"),
            )
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .child(month_pill.clone()),
            )
            .child(
                div()
                    .id("cal-next")
                    .w(px(32.))
                    .h(px(32.))
                    .rounded(px(16.))
                    .bg(t.bg)
                    .border_1()
                    .border_color(t.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(15.))
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cal_month_offset += 1;
                        cx.notify();
                    }))
                    .child("›"),
            );
        let panel = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(420.))
            .gap(px(12.))
            .p(px(18.))
            .rounded(px(theme::RADIUS_PANEL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(nav)
            .child(grid)
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_dim)
                            .child(format!("{total} releases · {tracked} on the watchlist")),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_faint)
                            .child("Gold dot = a release on that day · gold ring = today (UTC). Track/untrack writes to hub.db only with GALAHUB_ALLOW_WRITES=1 (backup first); otherwise the file is untouched."),
                    ),
            );

        // Right: release list grouped by day.
        let mut right_col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(chips);
        if let Some(note) = &self.discover_note {
            right_col = right_col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }
        // Item C3: honest status for the all-releases fetch (loading / error).
        if let Some(note) = &self.cal_upcoming_note {
            right_col = right_col.child(
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(10.))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child(note.clone()),
            );
        }
        // L5: honest scope note — this list is filtered to the shown month.
        if outside > 0 {
            right_col = right_col.child(
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(10.))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(10.5))
                    .text_color(t.text_faint)
                    .child(format!(
                        "{outside} more {} outside {month_pill} — use ‹ › to step months.",
                        if outside == 1 { "row is" } else { "rows are" }
                    )),
            );
        }
        // No TMDB key: the all-releases calendar cannot be fetched, so surface the
        // REAL `nepu-release` picks the HUB > RELEASES watcher stored — an honest
        // "On NEPU now" list. Nothing is fabricated: an empty list simply leaves
        // the note above (which points at HUB > RELEASES Run now).
        if !tmdb_configured && !self.cal_nepu_releases.is_empty() {
            let art_root = self.art_root.clone();
            let nepu_rows = self.cal_nepu_releases.clone();
            let mut sec = div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(12.))
                .rounded(px(theme::RADIUS_CARD))
                .bg(t.bg2)
                .border_1()
                .border_color(t.border)
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child(format!("ON NEPU NOW — {} release(s)", nepu_rows.len())),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(t.text_faint)
                        .child("The full all-releases calendar needs a TMDB API key in Settings. These are the real new-on-NEPU picks stored by HUB > RELEASES."),
                );
            for (i, r) in nepu_rows.into_iter().take(12).enumerate() {
                let play_url = r.play_url.clone().unwrap_or_default();
                let title = r.title.clone();
                let click_title = title.clone();
                let reason = r.reason.clone();
                let poster_file = r
                    .poster
                    .as_deref()
                    .and_then(|u| art::poster_for_url(&art_root, u));
                let thumb = match poster_file {
                    Some(file) => div()
                        .flex_none()
                        .w(px(26.))
                        .h(px(40.))
                        .rounded(px(5.))
                        .overflow_hidden()
                        .child(
                            img(file)
                                .w(relative(1.))
                                .h(relative(1.))
                                .object_fit(ObjectFit::Cover)
                                .image_cache(&self.art_cache),
                        ),
                    None => div()
                        .flex_none()
                        .w(px(26.))
                        .h(px(40.))
                        .rounded(px(5.))
                        .bg(linear_gradient(
                            160.,
                            linear_color_stop(t.bg3, 0.),
                            linear_color_stop(t.bg2, 1.),
                        )),
                };
                sec = sec.child(
                    div()
                        .id(("cal-nepu", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .p(px(7.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(t.bg)
                        .border_1()
                        .border_color(t.border)
                        .cursor_pointer()
                        .hover(|s| s.border_color(t.accent))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.play_target(window, &play_url, &click_title, cx)
                        }))
                        .child(thumb)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .flex_1()
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.text)
                                        .overflow_hidden()
                                        .child(title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(t.text_dim)
                                        .overflow_hidden()
                                        .child(reason),
                                ),
                        ),
                );
            }
            right_col = right_col.child(sec);
        }
        let mut list = div()
            .id("cal-scroll")
            .flex()
            .flex_col()
            .gap(px(12.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.cal_scroll)
            // Item C2: the release list drives the month — scrolling past the
            // bottom advances to the next month, back past the top to the
            // previous (stopping when nothing more is left, i.e. just clamps).
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _w, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Pixels(p) => p.y.as_f32(),
                    ScrollDelta::Lines(p) => p.y,
                };
                let off = this.cal_scroll.offset().y.as_f32();
                let max = this.cal_scroll.max_offset().y.as_f32();
                // GPUI reports a wheel-down as a NEGATIVE delta and uses a
                // negative scroll offset as you move down (0 at the top,
                // -max_offset at the bottom).
                let at_bottom = max <= 1.0 || off <= -(max) + 2.0;
                let at_top = off >= -2.0;
                // Wheel-down at the bottom advances to the next month; wheel-up
                // at the top steps back.
                if dy < 0.0 && at_bottom {
                    this.cal_month_offset += 1;
                    cx.notify();
                } else if dy > 0.0 && at_top {
                    this.cal_month_offset -= 1;
                    cx.notify();
                }
            }));
        let groups = releases::group(&shown);
        if groups.is_empty() {
            let msg = if searching {
                format!("No releases match “{search_text}”.")
            } else if total == 0 {
                "No releases yet — this month's TMDB releases need a key in Settings, and Track adds a row to your watchlist.".to_string()
            } else if outside > 0 {
                format!(
                    "No {} rows in {month_pill} — {outside} more outside this month.",
                    self.cal_chip.label()
                )
            } else {
                format!("No {} rows in your watchlist.", self.cal_chip.label())
            };
            list = list.child(
                div()
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .text_color(t.text_dim)
                    .child(msg),
            );
        }
        for g in groups {
            let mut gcol = div().flex().flex_col().gap(px(5.)).child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.accent)
                    .child(g.header.clone()),
            );
            for w in &g.rows {
                let id = w.id;
                let title = w.title.clone();
                let kind = releases::kind_label(&w.kind);
                let block = if g.tba {
                    "TBA".to_string()
                } else {
                    releases::parse_ymd(&g.date)
                        .map(|(y, m, d)| releases::date_block(y, m, d))
                        .unwrap_or_else(|| "TBA".to_string())
                };
                let tracked_row = w.watched;
                // Real poster art for the release when the on-disk store holds
                // it (the row's TMDB `poster_path` is prefetched at startup);
                // otherwise the honest gradient tile stands in — no fake image.
                let poster_file = w
                    .poster_path
                    .as_deref()
                    .and_then(releases::release_poster_url)
                    .and_then(|u| art::poster_for_url(&self.art_root, &u));
                let w_row = w.clone();
                let track = div()
                    .id(("cal-track", id as usize))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .when(tracked_row, |d| {
                        d.bg(t.accent_soft).border_1().border_color(t.accent).text_color(t.accent)
                    })
                    .when(!tracked_row, |d| {
                        d.bg(t.bg)
                            .border_1()
                            .border_color(t.border_strong)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.accent).text_color(t.accent))
                    })
                    .text_size(px(10.))
                    .cursor_pointer()
                    .child(if tracked_row { "✓ Tracked" } else { "+ Track" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_watch(&w_row, cx);
                    }));
                gcol = gcol.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .p(px(7.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .flex_none()
                                .w(px(32.))
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.accent)
                                .child(block),
                        )
                        .child(
                            match poster_file {
                                Some(file) => div()
                                    .flex_none()
                                    .w(px(26.))
                                    .h(px(40.))
                                    .rounded(px(5.))
                                    .overflow_hidden()
                                    .bg(linear_gradient(
                                        160.,
                                        linear_color_stop(t.bg3, 0.),
                                        linear_color_stop(t.bg2, 1.),
                                    ))
                                    .child(
                                        img(file)
                                            .w(relative(1.))
                                            .h(relative(1.))
                                            .object_fit(ObjectFit::Cover)
                                            .image_cache(&self.art_cache),
                                    ),
                                None => div()
                                    .flex_none()
                                    .w(px(26.))
                                    .h(px(40.))
                                    .rounded(px(5.))
                                    .bg(linear_gradient(
                                        160.,
                                        linear_color_stop(t.bg3, 0.),
                                        linear_color_stop(t.bg2, 1.),
                                    )),
                            },
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .flex_1()
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.text)
                                        .overflow_hidden()
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(theme::RADIUS_PILL))
                                                .bg(t.bg)
                                                .border_1()
                                                .border_color(t.border)
                                                .text_size(px(9.5))
                                                .text_color(t.text_dim)
                                                .child(kind),
                                        ),
                                ),
                        )
                        .child(track),
                );
            }
            list = list.child(gcol);
        }
        right_col = right_col.child(list);
        let sub = format!("{total} releases · {} shown · {} filter", shown.len(), self.cal_chip.label());
        div()
            .flex()
            .flex_row()
            .gap(px(14.))
            .flex_1()
            .min_h(px(0.))
            .child(panel)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .gap(px(10.))
                    .child(self.page_heading("Calendar", Some(sub)))
                    .child(right_col),
            )
            .into_any_element()
    }


    /// Toggle `library_items.favourite` through the U7 write gate (U7c):
    /// closed gate -> honest note, file untouched; open -> backup + UPDATE,
    /// then reload from hub.db (no optimistic UI).
    fn toggle_favourite(&mut self, path: String, title: String, current: bool, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.discover_note = Some(format!("Favourite: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let dbp = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.discover_note = Some(format!("Favourite: nothing written — {e}"));
                cx.notify();
                return;
            }
        };
        let want = !current;
        let note = match writes::favourite_set(&dbp, writes::WriteGate::Allowed, &path, want, writes::now_unix()) {
            Ok(r) => {
                let n = favourite_note(&title, want, &r);
                if r.changed {
                    self.load();
                }
                n
            }
            Err(e) => format!("Favourite: nothing written — {e}"),
        };
        self.discover_note = Some(note);
        cx.notify();
    }

    /// Calendar Track/untrack through the U7 write gate (U7c): flips
    /// `releases_watchlist.watched` via `writes::watchlist_toggle`, then
    /// reloads the real rows from hub.db.
    fn toggle_watch(&mut self, item: &db::WatchItem, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.discover_note = Some(format!("Track: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let dbp = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.discover_note = Some(format!("Track: nothing written — {e}"));
                cx.notify();
                return;
            }
        };
        let input = writes::WatchItemInput {
            kind: &item.kind,
            id: item.id,
            title: &item.title,
            poster_path: item.poster_path.as_deref(),
            release_date: &item.release_date,
        };
        let note = match writes::watchlist_toggle(&dbp, writes::WriteGate::Allowed, &input, writes::now_unix()) {
            Ok(r) => {
                let n = watchlist_note(&item.title, &r);
                if r.changed {
                    self.load();
                }
                n
            }
            Err(e) => format!("Track: nothing written — {e}"),
        };
        self.discover_note = Some(note);
        cx.notify();
    }

    /// Real poster-cache index numbers, read without creating the cache file
    /// (absent index -> None -> honest "no poster cache on disk yet").
    fn read_art_stats(&self) -> Option<poster_store::ArtStats> {
        if self.art_root.as_os_str().is_empty() {
            return None;
        }
        let db = poster_store::index_db_path(&self.art_root);
        let root = poster_store::posters_root(&self.art_root);
        poster_store::ArtIndex::open_existing(&db, &root)
            .ok()
            .flatten()
            .and_then(|idx| idx.stats().ok())
    }

    /// Effective posters_max_gb from hub.db (documented default 4 when unset).
    fn effective_cap_gb(&self) -> u32 {
        self.settings_map
            .as_ref()
            .ok()
            .map(|m| settings::arbitration(m).posters_max_gb)
            .unwrap_or(settings::DEFAULT_POSTERS_MAX_GB)
    }

    /// Whether hub.db has a TMDB API key (only used for honest prefetch copy:
    /// the image URLs themselves are fetched without it).
    fn tmdb_key_set(&self) -> bool {
        self.settings_map
            .as_ref()
            .ok()
            .and_then(|m| m.get("tmdb_api_key"))
            .map(|v| !v.trim().is_empty() && v.trim() != posters::NOT_CONNECTED)
            .unwrap_or(false)
    }

    /// One-shot startup poster fill: download the on-disk art the cards need so
    /// Library / Continue-Watching tiles and the Home picks show real posters
    /// instead of the gradient placeholder. Seeds from the real hub.db
    /// `poster_cache` rows (read-only) plus every recommendation's explicit TMDB
    /// `poster` URL, downloads into `posters/w342/<stem>.jpg` (U8a store), then
    /// reloads so the tiles pick up the files. **hub.db is opened read-only and
    /// never written** — the poster-URL mapping for the picks comes from the
    /// recommendation row itself, not a hub.db `poster_cache` insert. A title
    /// with no TMDB poster keeps its honest placeholder (no invented art).
    fn ensure_posters(&mut self, cx: &mut Context<Self>) {
        if self.posters_started {
            return;
        }
        self.posters_started = true;
        let dir = match paths::default_db_path() {
            Ok(p) => match p.parent() {
                Some(d) => d.to_path_buf(),
                None => return,
            },
            Err(_) => return,
        };
        let hub = dir.join(paths::DB_FILE);
        let mut items: Vec<poster_store::PrefetchItem> = Vec::new();
        let mut seen: std::collections::HashSet<(poster_store::ArtKind, String)> =
            std::collections::HashSet::new();
        if let Ok(conn) = db::open_read_only(&hub) {
            if let Ok(seed) = poster_store::seed_from_hub(&conn) {
                for it in seed {
                    if seen.insert((it.kind, it.key.clone())) {
                        items.push(it);
                    }
                }
            }
            if let Ok(recs) = db::recommendations(&conn) {
                for r in recs {
                    if let Some(url) = r.poster.as_deref() {
                        if let Some(key) = poster_store::key_from_url(url) {
                            let kind = poster_store::ArtKind::Poster;
                            if seen.insert((kind, key.clone())) {
                                items.push(poster_store::PrefetchItem {
                                    key,
                                    kind,
                                    url: url.to_string(),
                                });
                            }
                        }
                    }
                }
            }
        }
        if items.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let idx = poster_store::ArtIndex::open(
                    &poster_store::index_db_path(&dir),
                    &poster_store::posters_root(&dir),
                )?;
                poster_store::prefetch(
                    &idx,
                    &items,
                    poster_store::DEFAULT_WORKERS,
                    poster_store::now(),
                )
                .map(|_| ())
            });
            let _ = work.await;
            let _ = this.update(cx, |view, cx| {
                view.load();
                cx.notify();
            });
        })
        .detach();
    }

    /// Seed + prefetch poster art for the Calendar's `releases_watchlist` rows.
    /// Each row carries a TMDB `poster_path`; this maps it to the on-disk art
    /// store (by image stem — **no hub.db write**, so a read-only shell still
    /// renders real posters). Honest: a row with no poster keeps the gradient
    /// tile. Runs off the UI thread and repaints when done.
    fn ensure_release_posters(&mut self, cx: &mut Context<Self>) {
        let dir = match paths::default_db_path().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
            Some(d) => d,
            None => return,
        };
        let mut items: Vec<poster_store::PrefetchItem> = Vec::new();
        let mut seen: std::collections::HashSet<(poster_store::ArtKind, String)> =
            std::collections::HashSet::new();
        if let Ok(rows) = &self.watchlist {
            for w in rows {
                if let Some(url) = w.poster_path.as_deref().and_then(releases::release_poster_url) {
                    if let Some(key) = poster_store::key_from_url(&url) {
                        let kind = poster_store::ArtKind::Poster;
                        if seen.insert((kind, key.clone())) {
                            items.push(poster_store::PrefetchItem { key, kind, url });
                        }
                    }
                }
            }
        }
        if items.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let idx = poster_store::ArtIndex::open(
                    &poster_store::index_db_path(&dir),
                    &poster_store::posters_root(&dir),
                )?;
                poster_store::prefetch(&idx, &items, poster_store::DEFAULT_WORKERS, poster_store::now())
                    .map(|_| ())
            });
            let _ = work.await;
            let _ = this.update(cx, |_view, cx| cx.notify());
        })
        .detach();
    }

    /// Item C3: fetch the month's TMDB releases (movies + TV) off the UI thread,
    /// cached per `(year, month)`. Reads the `tmdb_api_key` from hub.db
    /// (read-only). Honest states: no key -> a note saying so; a fetch error ->
    /// the real error; success -> `cal_upcoming_note` cleared.
    fn ensure_upcoming(&mut self, year: i32, month: u32, cx: &mut Context<Self>) {
        let key = (year, month);
        if self.cal_upcoming.contains_key(&key) || self.cal_upcoming_loading == Some(key) {
            return;
        }
        let tmdb = self
            .settings_map
            .as_ref()
            .ok()
            .and_then(|m| m.get("tmdb_api_key"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if tmdb.is_empty() {
            self.cal_upcoming.insert(
                key,
                Err("no TMDB API key in hub.db settings ('tmdb_api_key')".to_string()),
            );
            self.cal_upcoming_note = Some(
                "The full all-releases calendar needs a TMDB API key in Settings ('tmdb_api_key'). Meanwhile HUB > RELEASES “Run now” checks your hearted titles on NEPU and lists the real new-on-NEPU picks here."
                    .into(),
            );
            return;
        }
        self.cal_upcoming_loading = Some(key);
        self.cal_upcoming_note = Some("Loading releases…".into());
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                // Owner steering: the POPULAR feed only (top titles by TMDB
                // popularity, minimum votes), never the full discover dump.
                galahub_core::releases::upcoming_popular_for_month(
                    &tmdb,
                    year,
                    month,
                    galahub_core::releases::POPULAR_MIN_VOTES_MOVIE,
                    galahub_core::releases::POPULAR_MOVIE_LIMIT,
                    galahub_core::releases::POPULAR_TV_LIMIT,
                )
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| {
                if view.cal_upcoming_loading == Some(key) {
                    view.cal_upcoming_loading = None;
                }
                view.cal_upcoming_note = match &res {
                    Ok(_) => None,
                    Err(e) => Some(format!(
                        "Could not load releases for {year}-{month:02} — {e}"
                    )),
                };
                view.cal_upcoming.insert(key, res);
                cx.notify();
            });
        })
        .detach();
    }

    /// Settings "Prefetch library posters" (U8c): seed the queue from the
    /// real hub.db cache rows (read-only), run the U8a prefetch queue on a
    /// background executor with live progress, then enforce the posters_max_gb
    /// cap with the library keys as the keep-set. Only the poster cache is
    /// written — hub.db is never modified (no write gate involved).
    fn start_prefetch(&mut self, cx: &mut Context<Self>) {
        if self.prefetch.is_some() {
            self.prefetch_note = Some(settings::PREFETCH_BUSY_NOTE.into());
            cx.notify();
            return;
        }
        let dir = match paths::default_db_path() {
            Ok(p) => match p.parent() {
                Some(d) => d.to_path_buf(),
                None => {
                    self.prefetch_note = Some("Prefetch: hub.db has no parent directory — nothing started.".into());
                    cx.notify();
                    return;
                }
            },
            Err(e) => {
                self.prefetch_note = Some(format!("Prefetch: nothing started — {e}"));
                cx.notify();
                return;
            }
        };
        let hub = dir.join(paths::DB_FILE);
        let items = match db::open_read_only(&hub)
            .map_err(|e| e.to_string())
            .and_then(|conn| poster_store::seed_from_hub(&conn))
        {
            Ok(v) => v,
            Err(e) => {
                self.prefetch_note = Some(format!("Prefetch: could not read hub.db cache rows — {e}"));
                cx.notify();
                return;
            }
        };
        if items.is_empty() {
            self.prefetch_note = Some(settings::PREFETCH_EMPTY_NOTE.into());
            cx.notify();
            return;
        }
        let cap_gb = self.effective_cap_gb();
        let mut keep: Vec<String> = self.art_keys.posters.values().cloned().collect();
        keep.extend(self.art_keys.backdrops.values().cloned());
        keep.sort();
        keep.dedup();
        let total = items.len();
        self.prefetch = Some((0, total));
        self.prefetch_note = None;
        cx.notify();

        let progress = Arc::new(AtomicUsize::new(0));
        let p_work = progress.clone();
        let work_dir = dir;
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let idx = poster_store::ArtIndex::open(
                    &poster_store::index_db_path(&work_dir),
                    &poster_store::posters_root(&work_dir),
                );
                match idx {
                    Err(e) => Err(e),
                    Ok(idx) => {
                        let on_progress = |n: usize| {
                            p_work.store(n, Ordering::SeqCst);
                        };
                        poster_store::prefetch_with_progress(
                            &idx,
                            &items,
                            poster_store::DEFAULT_WORKERS,
                            poster_store::now(),
                            &poster_store::HttpFetcher::new(),
                            &on_progress,
                        )
                        .and_then(|report| {
                            let evicted = idx.evict_lru(&keep, poster_store::cap_bytes_for_gb(cap_gb))?;
                            let stats = idx.stats().ok();
                            Ok((report, evicted, stats))
                        })
                    }
                }
            });
            loop {
                let n = progress.load(Ordering::SeqCst);
                let _ = this.update(cx, |view, cx| {
                    if let Some(pf) = view.prefetch.as_mut() {
                        pf.0 = n;
                    }
                    cx.notify();
                });
                if work.is_ready() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(200)).await;
            }
            let result = work.await;
            let _ = this.update(cx, |view, cx| view.finish_prefetch(result, cx));
        })
        .detach();
    }

    /// Apply a finished prefetch run: honest result note from the real report
    /// + eviction numbers, then reload (new files now render, stats refresh).
    fn finish_prefetch(
        &mut self,
        result: Result<
            (
                poster_store::PrefetchReport,
                poster_store::EvictReport,
                Option<poster_store::ArtStats>,
            ),
            String,
        >,
        cx: &mut Context<Self>,
    ) {
        self.prefetch = None;
        match result {
            Ok((report, evicted, stats)) => {
                let cap_gb = self.effective_cap_gb();
                let key_set = self.tmdb_key_set();
                if let Some(s) = stats {
                    self.art_stats = Some(s);
                }
                self.prefetch_note = Some(settings::prefetch_note(&report, &evicted, cap_gb, key_set));
                self.load();
            }
            Err(e) => {
                self.prefetch_note = Some(format!("Prefetch failed — {e}"));
            }
        }
        cx.notify();
    }

    /// Settings "Extract local cover art" (U8d): one ffmpeg frame per local
    /// library video that has no TMDB poster, stored at
    /// `posters/local/<sha1[0..12]>.jpg` with a `local_art` index row. Reads
    /// hub.db read-only; only the poster cache is written.
    fn start_local_art(&mut self, cx: &mut Context<Self>) {
        if self.local_art.is_some() {
            self.local_art_note = Some(settings::LOCAL_ART_BUSY_NOTE.into());
            cx.notify();
            return;
        }
        let dir = match paths::default_db_path() {
            Ok(p) => match p.parent() {
                Some(d) => d.to_path_buf(),
                None => {
                    self.local_art_note = Some(
                        "Local cover art: hub.db has no parent directory — nothing started.".into(),
                    );
                    cx.notify();
                    return;
                }
            },
            Err(e) => {
                self.local_art_note = Some(format!("Local cover art: nothing started — {e}"));
                cx.notify();
                return;
            }
        };
        let mut list: Vec<String> = match &self.library {
            Ok(items) => items
                .iter()
                .filter(|i| !i.path.contains("://") && !self.art_keys.posters.contains_key(&i.path))
                .map(|i| i.path.clone())
                .collect(),
            Err(_) => Vec::new(),
        };
        list.sort();
        list.dedup();
        if list.is_empty() {
            self.local_art_note = Some(settings::LOCAL_ART_EMPTY_NOTE.into());
            cx.notify();
            return;
        }
        let ffmpeg = poster_store::ffmpeg_bin();
        let total = list.len();
        self.local_art = Some((0, total));
        self.local_art_note = None;
        cx.notify();

        let progress = Arc::new(AtomicUsize::new(0));
        let p_work = progress.clone();
        let work_dir = dir;
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let idx = poster_store::ArtIndex::open(
                    &poster_store::index_db_path(&work_dir),
                    &poster_store::posters_root(&work_dir),
                )?;
                let on_progress = |n: usize| {
                    p_work.store(n, Ordering::SeqCst);
                };
                Ok::<_, String>((
                    poster_store::extract_local_art(
                        &idx,
                        &ffmpeg,
                        &list,
                        poster_store::now(),
                        &on_progress,
                    ),
                    ffmpeg,
                ))
            });
            loop {
                let n = progress.load(Ordering::SeqCst);
                let _ = this.update(cx, |view, cx| {
                    if let Some(la) = view.local_art.as_mut() {
                        la.0 = n;
                    }
                    cx.notify();
                });
                if work.is_ready() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(200)).await;
            }
            let result = work.await;
            let _ = this.update(cx, |view, cx| view.finish_local_art(result, cx));
        })
        .detach();
    }

    /// Apply a finished local-art run: honest result note from the real
    /// report (no DB reload needed — tiles re-check the files on disk).
    fn finish_local_art(
        &mut self,
        result: Result<(poster_store::LocalArtReport, String), String>,
        cx: &mut Context<Self>,
    ) {
        self.local_art = None;
        match result {
            Ok((report, ffmpeg)) => {
                self.local_art_note = Some(settings::local_art_note(&report, &ffmpeg));
            }
            Err(e) => {
                self.local_art_note = Some(format!("Local cover art failed — {e}"));
            }
        }
        cx.notify();
    }

    // ── Auto-download (autodl): the `auto_downloads` journal + `autodl_*` config ──
    //
    // Writes go through `galahub_core::autodl`'s gate + backup (the same
    // `writes::WriteGate` the Settings page uses). A closed gate = an honest
    // note and hub.db is untouched. The journal is a separate store from the
    // manual Downloads queue (docs/PARITY.md).

    /// Enable/disable the feature (gated). Reloads the journal from hub.db.
    fn autodl_toggle(&mut self, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.autodl_note = Some(format!("Auto-download: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let want = !self.autodl.is_enabled();
        let cap = self
            .autodl
            .config
            .as_ref()
            .map(|c| c.cap_gb)
            .unwrap_or(autodl::DEFAULT_CAP_GB);
        let note = match autodl::open() {
            Ok(conn) => match autodl::set_config(&conn, &writes::WriteGate::Allowed, want, cap) {
                Ok(cfg) => format!(
                    "Auto-download {} · storage cap {} GB",
                    if cfg.enabled { "enabled" } else { "disabled" },
                    cfg.cap_gb
                ),
                Err(e) => format!("nothing saved — {e}"),
            },
            Err(e) => format!("nothing saved — {e}"),
        };
        self.autodl_note = Some(note);
        self.load();
        cx.notify();
    }

    /// Set the storage cap (GB) through the gate. Reloads the journal.
    fn autodl_set_cap(&mut self, gb: u32, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.autodl_note = Some(format!("Auto-download: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let enabled = self.autodl.is_enabled();
        let note = match autodl::open() {
            Ok(conn) => match autodl::set_config(&conn, &writes::WriteGate::Allowed, enabled, gb) {
                Ok(cfg) => format!("Storage cap set to {} GB.", cfg.cap_gb),
                Err(e) => format!("nothing saved — {e}"),
            },
            Err(e) => format!("nothing saved — {e}"),
        };
        self.autodl_note = Some(note);
        self.load();
        cx.notify();
    }

    /// Delete one journal row (and its file when it lives inside the downloads
    /// dir — `is_deletable_path` guards every `remove_file`).
    fn autodl_delete(&mut self, id: i64, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.autodl_note = Some(format!("Auto-download: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let dir = match autodl::app_downloads_dir() {
            Ok(d) => d,
            Err(e) => {
                self.autodl_note = Some(format!("nothing deleted — {e}"));
                cx.notify();
                return;
            }
        };
        let note = match autodl::open() {
            Ok(conn) => {
                match autodl::delete_item(&conn, &writes::WriteGate::Allowed, id, true, &dir) {
                    Ok(()) => format!("Deleted auto-download #{id} (its file too when it was inside the downloads dir)."),
                    Err(e) => format!("nothing deleted — {e}"),
                }
            }
            Err(e) => format!("nothing deleted — {e}"),
        };
        self.autodl_note = Some(note);
        self.load();
        cx.notify();
    }

    /// One sweep: delete-on-finish (>= 95% watched) then cap enforcement.
    fn autodl_cleanup(&mut self, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.autodl_note = Some(format!("Auto-download: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let dir = match autodl::app_downloads_dir() {
            Ok(d) => d,
            Err(e) => {
                self.autodl_note = Some(format!("cleanup skipped — {e}"));
                cx.notify();
                return;
            }
        };
        let note = match autodl::open() {
            Ok(conn) => match autodl::sweep_core(&conn, &writes::WriteGate::Allowed, &dir) {
                Ok(rep) => {
                    let mut parts = Vec::new();
                    if rep.freed_bytes > 0 {
                        parts.push(format!("freed {}", autodl::human_bytes(rep.freed_bytes)));
                    } else {
                        parts.push("nothing needed cleaning up".to_string());
                    }
                    for t in &rep.deleted_watched {
                        parts.push(format!("removed watched file: {t}"));
                    }
                    for t in &rep.evicted {
                        parts.push(format!("evicted (over cap): {t}"));
                    }
                    parts.join(" · ")
                }
                Err(e) => format!("cleanup skipped — {e}"),
            },
            Err(e) => format!("cleanup skipped — {e}"),
        };
        self.autodl_note = Some(note);
        self.load();
        cx.notify();
    }

    /// "Download top 5 picks now": enqueue the stored picks that already carry a
    /// direct downloadable URL through the manual queue and journal each as a
    /// `movie-pick`. A pick that still needs the live NEPU resolver (its stored
    /// URL is a page, not a media stream) is reported honestly — the resolver
    /// download path is not wired in this build, so nothing is invented for it.
    fn autodl_top_picks(&mut self, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.autodl_note = Some(format!("Auto-download: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        if !self.autodl.is_enabled() {
            self.autodl_note = Some("Auto-download is off — enable it first.".to_string());
            cx.notify();
            return;
        }
        self.ensure_downloads(cx);
        let picks: Vec<Recommendation> = match &self.recs {
            Ok(v) => v.clone(),
            Err(_) => Vec::new(),
        };
        // De-duplicate by canonical title, keep the newest 5 (reference cap).
        let mut seen: HashSet<String> = HashSet::new();
        let mut top: Vec<Recommendation> = Vec::new();
        for p in picks {
            let key = autodl::canon_title(&p.title);
            let key = if key.is_empty() { p.title.trim().to_lowercase() } else { key };
            if !seen.insert(key) {
                continue;
            }
            top.push(p);
            if top.len() >= autodl::MAX_MOVIE_PICKS {
                break;
            }
        }
        let dir = autodl::app_downloads_dir().ok();
        let conn = match autodl::open() {
            Ok(c) => c,
            Err(e) => {
                self.autodl_note = Some(format!("nothing queued — {e}"));
                cx.notify();
                return;
            }
        };
        let mut queued: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for p in &top {
            match downloads_ui::download_action(p.play_url.as_deref()) {
                DownloadAction::NeedsResolver => skipped.push(format!(
                    "{}: needs the live NEPU resolver (resolver download path not wired yet)",
                    p.title
                )),
                DownloadAction::Queue => {
                    let url = p.play_url.clone().unwrap_or_default();
                    let stream_id = p.play_stream_id.clone().unwrap_or_default();
                    match &self.downloads {
                        DownloadsState::Ready(svc) => {
                            let mut job = ResolvedJob::url(url.clone());
                            job.title = Some(p.title.clone());
                            job.quality = Some("1080p".to_string());
                            match svc.enqueue_resolved(job) {
                                Ok(job_id) => match autodl::insert_journal(
                                    &conn,
                                    &writes::WriteGate::Allowed,
                                    &p.title,
                                    "movie-pick",
                                    &stream_id,
                                    &url,
                                    job_id,
                                ) {
                                    Ok(_) => queued.push(p.title.clone()),
                                    Err(e) => skipped.push(format!("{}: journal failed: {e}", p.title)),
                                },
                                Err(e) => skipped.push(format!("{}: enqueue failed: {e}", p.title)),
                            }
                        }
                        DownloadsState::Unavailable(e) => {
                            skipped.push(format!("{}: {e}", p.title))
                        }
                        DownloadsState::Idle => {
                            skipped.push(format!("{}: downloads are not available right now", p.title))
                        }
                    }
                }
            }
        }
        // Keep at most MAX_MOVIE_PICKS auto-downloaded movie picks.
        if let Some(dir) = &dir {
            if let Ok(removed) =
                autodl::enforce_movie_pick_cap(&conn, &writes::WriteGate::Allowed, dir)
            {
                for t in removed {
                    skipped.push(format!("{t}: over the 5-pick limit (removed)"));
                }
            }
        }
        let mut note = if queued.is_empty() {
            "No picks were queued.".to_string()
        } else {
            format!("Queued {} download(s): {}", queued.len(), queued.join(", "))
        };
        for s in &skipped {
            note.push_str(&format!(" · Skipped: {s}"));
        }
        if top.is_empty() {
            note = "No stored picks to download (run the recommender first).".to_string();
        }
        self.autodl_note = Some(note);
        self.load();
        self.refresh_downloads();
        cx.notify();
    }

    /// Apply a Settings edit through the U7 write gate: env check -> backup ->
    /// set/unset -> reload from hub.db. Every outcome is an honest note.
    fn settings_apply(&mut self, key: &'static str, value: Option<&str>, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.settings_note = Some(format!("{key}: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let path = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.settings_note = Some(format!("{key}: nothing saved — {e}"));
                cx.notify();
                return;
            }
        };
        let gate = writes::WriteGate::Allowed;
        let now = writes::now_unix();
        let res = match value {
            Some(v) => writes::settings_set(&path, gate, key, v, now),
            None => writes::settings_unset(&path, gate, key, now),
        };
        match res {
            Ok(r) if r.changed => {
                let backup = r
                    .backup
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "hub.db.bak".into());
                self.settings_note = Some(match value {
                    Some(v) => format!("Saved {key} = “{v}” · pre-write backup {backup}"),
                    None => format!("{key} reset to the default (row removed) · pre-write backup {backup}"),
                });
                self.load();
            }
            Ok(_) => {
                self.settings_note = Some(format!("{key} already had that value — nothing was written."));
            }
            Err(e) => {
                self.settings_note = Some(format!("{key}: nothing saved — {e}"));
            }
        }
        cx.notify();
    }

    /// Restore a hub.db backup through the U7 write gate (U7b). Closed gate ->
    /// honest note, file untouched. Open -> `writes::restore_backup` saves the
    /// current file as hub.db.pre-rollback-<ts> first, then reloads from hub.db.
    fn settings_restore(&mut self, backup: std::path::PathBuf, cx: &mut Context<Self>) {
        if !writes::WriteGate::from_env().is_allowed() {
            self.settings_note = Some(format!("Restore: {}", settings::WRITES_DISABLED_NOTE));
            cx.notify();
            return;
        }
        let name = backup
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let path = match paths::default_db_path() {
            Ok(p) => p,
            Err(e) => {
                self.settings_note = Some(format!("Restore: nothing restored — {e}"));
                cx.notify();
                return;
            }
        };
        let now = writes::now_unix();
        match writes::restore_backup(&path, &backup, now) {
            Ok(r) => {
                let pre = r
                    .pre_rollback
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string());
                self.settings_note = Some(match pre {
                    Some(p) => format!("Restored hub.db from {name} · previous file saved as {p}. Restart the Tauri app if it is open so it re-reads the file."),
                    None => format!("Restored hub.db from {name} (no previous hub.db existed)."),
                });
                self.load();
            }
            Err(e) => self.settings_note = Some(format!("Restore: nothing restored — {e}")),
        }
        cx.notify();
    }

    /// `↺ default` chip shown next to a stored arbitration/concurrency value:
    /// deletes the row so the documented default applies again (gated).
    fn reset_chip(&self, key: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        div()
            .id(key)
            .px(px(8.))
            .py(px(2.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg3)
            .border_1()
            .border_color(t.border)
            .text_size(px(10.5))
            .text_color(t.text_dim)
            .cursor_pointer()
            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
            .on_click(cx.listener(move |this, _, _, cx| this.settings_apply(key, None, cx)))
            .child("↺ default")
            .into_any_element()
    }

    /// Settings page (U6, concept I5) — real `settings` rows from hub.db with
    /// credentials masked, Appearance (navy is the only ported theme) and the
    /// Downloads / source-arbitration panel (documented defaults until the
    /// owner stores a choice). Writes are gated by `GALAHUB_ALLOW_WRITES=1`
    /// (U7): gate closed -> every click says nothing changed; gate open -> a
    /// backup is taken first, the row is written and the page reloads from
    /// hub.db (no optimistic UI).
    // ── RSS Watch (galahub_core::rss_watch + rss_ui) ────────────────────

    /// Reload the RSS read model off the UI thread (network never on the UI
    /// thread; a plain hub.db read is cheap but goes to the worker anyway so the
    /// negative path is uniform).
    fn rss_reload(&mut self, cx: &mut Context<Self>) {
        let Ok(dbp) = paths::default_db_path() else {
            self.rss = Err("hub.db path could not be resolved".into());
            cx.notify();
            return;
        };
        let sel = self.rss_selected;
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                rss_watch::load(&dbp, sel, rss_watch::DEFAULT_ITEM_LIMIT)
            });
            let res = work.await;
            let _ = this.update(cx, |view, cx| {
                view.rss = res;
                cx.notify();
            });
        })
        .detach();
    }

    /// Select the feed whose items to show (or `None` for all recorded items).
    fn rss_select(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        self.rss_selected = id;
        self.rss_reload(cx);
    }

    /// Subscribe to the feed typed in the add row, then do a first poll (which
    /// records the baseline — nothing is auto-grabbed). Gate-closed and every
    /// failure surface an honest note; nothing is written when the gate is shut.
    fn rss_add(&mut self, cx: &mut Context<Self>) {
        let url = self.rss_url.trim().to_string();
        if !rss_ui::is_submittable(&url) {
            self.rss_note = Some("Feed URL must start with http:// or https://".into());
            cx.notify();
            return;
        }
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            self.rss_note = Some(format!(
                "Writes are disabled — set {}=1 and restart to subscribe.",
                writes::ALLOW_ENV
            ));
            cx.notify();
            return;
        }
        let Ok(dbp) = paths::default_db_path() else {
            self.rss_note = Some("hub.db path could not be resolved".into());
            cx.notify();
            return;
        };
        let name = self.rss_name.trim().to_string();
        let auto = self.rss_auto;
        self.rss_busy = true;
        self.rss_note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let now = writes::now_unix();
                let added = rss_watch::add_feed(&dbp, gate, &url, Some(&name), auto, now);
                match added {
                    Ok(id) => {
                        // First poll records the baseline (no auto-grab).
                        let poll = rss_watch::check_now(&dbp, gate, now);
                        let snap = rss_watch::load(&dbp, Some(id), rss_watch::DEFAULT_ITEM_LIMIT);
                        let (count, last_err) = match &snap {
                            Ok(s) => match s.feeds.iter().find(|f| f.id == id) {
                                Some(f) => (f.item_count, f.last_error.clone()),
                                None => (0, None),
                            },
                            Err(_) => (0, None),
                        };
                        let mut note = rss_ui::add_result_line(count, last_err.as_deref());
                        if let Ok(p) = &poll {
                            if !p.errors.is_empty() {
                                note.push_str(&format!(" ({} poll error(s))", p.errors.len()));
                            }
                        }
                        (snap, note, Some(id))
                    }
                    Err(e) => (
                        rss_watch::load(&dbp, None, rss_watch::DEFAULT_ITEM_LIMIT),
                        format!("Add failed: {e}"),
                        None,
                    ),
                }
            });
            let (snap, note, sel) = work.await;
            let _ = this.update(cx, |view, cx| {
                view.rss = snap;
                if sel.is_some() {
                    view.rss_selected = sel;
                }
                view.rss_note = Some(note);
                view.rss_busy = false;
                view.rss_url.clear();
                view.rss_name.clear();
                cx.notify();
            });
        })
        .detach();
    }

    /// Force a poll of every enabled feed (gated) and reload. The fetch runs on
    /// the worker thread.
    fn rss_poll_now(&mut self, cx: &mut Context<Self>) {
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            self.rss_note = Some(format!(
                "Writes are disabled — set {}=1 and restart to record polled items.",
                writes::ALLOW_ENV
            ));
            cx.notify();
            return;
        }
        let Ok(dbp) = paths::default_db_path() else {
            self.rss_note = Some("hub.db path could not be resolved".into());
            cx.notify();
            return;
        };
        let sel = self.rss_selected;
        self.rss_busy = true;
        self.rss_note = Some("Polling feeds…".into());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let now = writes::now_unix();
                let summary = rss_watch::check_now(&dbp, gate, now);
                let snap = rss_watch::load(&dbp, sel, rss_watch::DEFAULT_ITEM_LIMIT);
                (summary, snap)
            });
            let (summary, snap) = work.await;
            let note = match summary {
                Ok(s) => rss_ui::poll_summary_line(&s),
                Err(e) => format!("Poll failed: {e}"),
            };
            let _ = this.update(cx, |view, cx| {
                view.rss = snap;
                view.rss_note = Some(note);
                view.rss_busy = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Enable/disable a feed (gated), then reload.
    fn rss_set_enabled(&mut self, id: i64, enabled: bool, cx: &mut Context<Self>) {
        self.rss_write_then_reload(cx, move |dbp, gate, now| {
            let r = rss_watch::set_enabled(&dbp, gate, id, enabled, now);
            r.map(|_| format!("Feed #{} {}", id, if enabled { "enabled" } else { "disabled" }))
        });
    }

    /// Toggle a feed's auto-download flag (gated), then reload.
    fn rss_set_auto(&mut self, id: i64, auto: bool, cx: &mut Context<Self>) {
        self.rss_write_then_reload(cx, move |dbp, gate, now| {
            let r = rss_watch::set_auto_download(&dbp, gate, id, auto, now);
            r.map(|_| format!("Feed #{} auto-download {}", id, if auto { "on" } else { "off" }))
        });
    }

    /// Remove a feed and its items (gated), then reload.
    fn rss_remove(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.rss_selected == Some(id) {
            self.rss_selected = None;
        }
        self.rss_write_then_reload(cx, move |dbp, gate, now| {
            let r = rss_watch::remove_feed(&dbp, gate, id, now);
            r.map(|_| format!("Feed #{id} removed"))
        });
    }

    /// Run a gated feed mutation off the UI thread and reload afterwards. The
    /// closure gets the resolved db path, the gate and `now`, and returns the
    /// honest note (or a `WriteError` to show).
    fn rss_write_then_reload<F>(&mut self, cx: &mut Context<Self>, job: F)
    where
        F: FnOnce(std::path::PathBuf, writes::WriteGate, i64) -> Result<String, writes::WriteError>
            + Send
            + 'static,
    {
        let gate = writes::WriteGate::from_env();
        if !gate.is_allowed() {
            self.rss_note = Some(format!(
                "Writes are disabled — set {}=1 and restart to change feeds.",
                writes::ALLOW_ENV
            ));
            cx.notify();
            return;
        }
        let Ok(dbp) = paths::default_db_path() else {
            self.rss_note = Some("hub.db path could not be resolved".into());
            cx.notify();
            return;
        };
        let sel = self.rss_selected;
        self.rss_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn(async move {
                let now = writes::now_unix();
                let note = match job(dbp.clone(), gate, now) {
                    Ok(n) => n,
                    Err(e) => format!("Nothing changed: {e}"),
                };
                (
                    note,
                    rss_watch::load(&dbp, sel, rss_watch::DEFAULT_ITEM_LIMIT),
                )
            });
            let (note, snap) = work.await;
            let _ = this.update(cx, |view, cx| {
                view.rss = snap;
                view.rss_note = Some(note);
                view.rss_busy = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Play a recorded entry's link in mpv (an http(s) link; torrent links have
    /// no client wired here). Honest note either way.
    fn rss_play_item(&mut self, item: rss_watch::RssItem, cx: &mut Context<Self>) {
        let note = rss_ui::item_action_note(&item);
        self.rss_note = Some(note);
        let link = item.link.clone().unwrap_or_default();
        let torrent = link.starts_with("magnet:") || link.to_ascii_lowercase().contains(".torrent");
        if !link.is_empty() && !torrent && (link.starts_with("http://") || link.starts_with("https://")) {
            self.player_return_page = "rss";
            self.play_path(link, cx);
        } else {
            cx.notify();
        }
    }

    /// The Watchlist RSS page (rss_watch port of the reference `RssWatch.tsx`):
    /// the feeds list, an add-feed row, Force poll, and the recorded/matched
    /// items with play actions. Reached from the Calendar page; the rail keeps
    /// its locked 7 destinations.
    fn render_rss(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let now = writes::now_unix();

        let back = div()
            .id("rss-back")
            .flex()
            .flex_row()
            .items_center()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .text_size(px(theme::TEXT_TAG))
            .text_color(t.text_dim)
            .cursor_pointer()
            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
            .on_click(cx.listener(|this, _, _, cx| this.goto_page("calendar", cx)))
            .child("◀ CALENDAR");

        let (feeds, items, status, read_err) = match &self.rss {
            Ok(s) => (s.feeds.clone(), s.items.clone(), Some(s.status.clone()), None),
            Err(e) => (Vec::new(), Vec::new(), None, Some(e.clone())),
        };

        // Header: title + status count + Force poll.
        let sub = Some(
            "Subscribe to RSS/Atom feeds — new entries are matched against your tracked releases and recorded honestly. The first poll of a feed records a baseline (nothing is auto-grabbed)."
                .to_string(),
        );
        let mut header_actions = div().flex().flex_row().items_center().gap(px(12.));
        if let Some(st) = &status {
            header_actions = header_actions.child(
                div()
                    .text_size(px(11.5))
                    .text_color(t.text_faint)
                    .child(rss_ui::status_line(st, now)),
            );
        }
        let poll_btn = div()
            .id("rss-poll")
            .px(px(14.))
            .py(px(7.))
            .rounded(px(theme::RADIUS_PILL))
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .when(self.rss_busy, |d| d.bg(t.bg3).text_color(t.text_dim))
            .when(!self.rss_busy, |d| {
                d.bg(t.accent)
                    .text_color(t.on_accent)
                    .cursor_pointer()
                    .hover(|s| s.bg(t.accent_hover))
                    .on_click(cx.listener(|this, _, _, cx| this.rss_poll_now(cx)))
            })
            .child(if self.rss_busy { "Working…" } else { "⟳ Force poll" });
        header_actions = header_actions.child(poll_btn);

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(back);
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_end()
                .justify_between()
                .gap(px(12.))
                .child(self.page_heading("Watchlist RSS", sub))
                .child(header_actions),
        );

        if let Some(err) = read_err {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.danger)
                    .child(div().text_color(t.danger).font_weight(FontWeight::SEMIBOLD).child("RSS backend unavailable"))
                    .child(div().text_size(px(12.)).text_color(t.text_dim).child(err)),
            );
        }

        // Add-feed row.
        let url_focused = self.rss_url_focus.is_focused(window);
        let name_focused = self.rss_name_focus.is_focused(window);
        let url_empty = self.rss_url.is_empty();
        let name_empty = self.rss_name.is_empty();
        let url_shown = if url_empty {
            "https://nyaa.si/?page=rss&q=show+name&c=1_2&f=0".to_string()
        } else {
            self.rss_url.clone()
        };
        let name_shown = if name_empty { "name (optional)".to_string() } else { self.rss_name.clone() };
        let url_input = div()
            .id("rss-url-input")
            .track_focus(&self.rss_url_focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(360.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if url_focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(if url_empty { t.text_faint } else { t.text })
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.rss_url_focus, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "enter" {
                    this.rss_add(cx);
                    return;
                }
                if edit_line(&mut this.rss_url, ev) {
                    cx.notify();
                }
            }))
            .child(url_shown)
            .when(url_focused && !url_empty, |d| d.child(div().text_color(t.accent).child("▏")));
        let name_input = div()
            .id("rss-name-input")
            .track_focus(&self.rss_name_focus)
            .flex()
            .flex_row()
            .items_center()
            .w(px(180.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if name_focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(if name_empty { t.text_faint } else { t.text })
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.rss_name_focus, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if edit_line(&mut this.rss_name, ev) {
                    cx.notify();
                }
            }))
            .child(name_shown)
            .when(name_focused && !name_empty, |d| d.child(div().text_color(t.accent).child("▏")));
        let auto_on = self.rss_auto;
        let auto_toggle = div()
            .id("rss-auto")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .rounded(px(theme::RADIUS_PILL))
            .border_1()
            .border_color(if auto_on { t.accent } else { t.border })
            .bg(if auto_on { t.accent_soft } else { t.bg3 })
            .text_size(px(theme::TEXT_TAG))
            .text_color(if auto_on { t.accent } else { t.text_dim })
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                this.rss_auto = !this.rss_auto;
                cx.notify();
            }))
            .child(format!("{} Auto-match", if auto_on { "☑" } else { "☐" }));
        let can_submit = rss_ui::is_submittable(&self.rss_url) && !self.rss_busy;
        let subscribe = div()
            .id("rss-subscribe")
            .px(px(15.))
            .py(px(7.))
            .rounded(px(theme::RADIUS_PILL))
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .when(can_submit, |d| {
                d.bg(t.accent)
                    .text_color(t.on_accent)
                    .cursor_pointer()
                    .hover(|s| s.bg(t.accent_hover))
                    .on_click(cx.listener(|this, _, _, cx| this.rss_add(cx)))
            })
            .when(!can_submit, |d| d.bg(t.bg3).text_color(t.text_faint))
            .child(if self.rss_busy { "Adding…" } else { "Subscribe" });
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .child(url_input)
                .child(name_input)
                .child(auto_toggle)
                .child(subscribe),
        );

        if let Some(note) = self.rss_note.clone() {
            col = col.child(self.source_note_bar(&note));
        }

        // Two-pane body: feeds | items.
        let mut feeds_col = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(px(340.))
            .flex_none()
            .min_h(px(0.));
        feeds_col = feeds_col.child(
            div()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text_faint)
                .child(format!("FEEDS ({})", feeds.len())),
        );
        if feeds.is_empty() {
            feeds_col = feeds_col.child(
                div().text_size(px(12.5)).text_color(t.text_faint).child("No feeds yet — add one above."),
            );
        }
        for f in &feeds {
            let id = f.id;
            let active = self.rss_selected == Some(id);
            let offline = f.last_error.is_some();
            let enabled = f.enabled;
            let auto = f.auto_download;
            let mut card = div()
                .id(("rss-feed", id as usize))
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(11.))
                .rounded(px(14.))
                .bg(t.bg2)
                .border_1()
                .border_color(if offline {
                    t.danger
                } else if active {
                    t.accent
                } else {
                    t.border
                })
                .cursor_pointer()
                .hover(|s| s.bg(t.bg3))
                .on_click(cx.listener(move |this, _, _, cx| this.rss_select(Some(id), cx)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text)
                                .child(rss_ui::feed_title(&f.name, &f.url)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(8.))
                                .h(px(8.))
                                .rounded(px(4.))
                                .bg(if enabled { t.ok } else { t.text_faint }),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_faint)
                        .overflow_hidden()
                        .child(f.url.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_faint)
                        .child(format!(
                            "{} item(s) · checked {}",
                            f.item_count,
                            rss_ui::fmt_when(f.last_check, now)
                        )),
                );
            if let Some(err) = &f.last_error {
                card = card.child(
                    div().text_size(px(11.)).text_color(t.danger).child(format!("● not connected — {err}")),
                );
            }
            // Action buttons.
            let mut acts = div().flex().flex_row().gap(px(6.)).flex_wrap();
            let mk_mini = |label: String, mid: (&'static str, usize)| {
                let tt = t.clone();
                div()
                    .id(mid)
                    .px(px(9.))
                    .py(px(3.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(tt.border)
                    .bg(tt.bg3)
                    .text_size(px(11.))
                    .text_color(tt.text)
                    .cursor_pointer()
                    .hover(move |s| s.border_color(tt.accent))
                    .child(label)
            };
            let en = mk_mini(if enabled { "Disable".into() } else { "Enable".into() }, ("rss-en", id as usize));
            let en = en.on_click(cx.listener(move |this, _, _, cx| this.rss_set_enabled(id, !enabled, cx)));
            acts = acts.child(en);
            let au = mk_mini(if auto { "Auto-match on".into() } else { "Auto-match off".into() }, ("rss-au", id as usize));
            let au = au.on_click(cx.listener(move |this, _, _, cx| this.rss_set_auto(id, !auto, cx)));
            acts = acts.child(au);
            let rm = mk_mini("Remove".into(), ("rss-rm", id as usize));
            let rm = rm.on_click(cx.listener(move |this, _, _, cx| this.rss_remove(id, cx)));
            acts = acts.child(rm);
            card = card.child(acts);
            feeds_col = feeds_col.child(card);
        }

        let mut items_col = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.));
        let sel_label = self
            .rss_selected
            .and_then(|id| feeds.iter().find(|f| f.id == id))
            .map(|f| rss_ui::feed_title(&f.name, &f.url))
            .unwrap_or_else(|| "All feeds".to_string());
        items_col = items_col.child(
            div()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text_faint)
                .child(format!("ITEMS — {} ({})", sel_label, items.len())),
        );
        if items.is_empty() {
            items_col = items_col.child(
                div()
                    .text_size(px(12.5))
                    .text_color(t.text_faint)
                    .child(if self.rss_selected.is_some() {
                        "No items recorded for this feed yet."
                    } else {
                        "No items recorded yet — add a feed and press Force poll."
                    }),
            );
        }
        for (idx, it) in items.iter().enumerate() {
            let action = it.action.clone();
            let active = rss_ui::action_is_active(&action);
            let it_for_click = it.clone();
            let mut row = div()
                .id(("rss-item", idx))
                .flex()
                .flex_row()
                .items_start()
                .gap(px(10.))
                .p(px(10.))
                .rounded(px(12.))
                .bg(t.bg2)
                .border_1()
                .border_color(t.border)
                .hover(|s| s.border_color(t.border_strong).bg(t.bg3))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text)
                                .overflow_hidden()
                                .child(if it.title.is_empty() { "(untitled)".to_string() } else { it.title.clone() }),
                        )
                        .child(div().text_size(px(11.)).text_color(t.text_faint).child(format!(
                            "{}{}",
                            it.pub_date.as_deref().map(|p| format!("{p} · ")).unwrap_or_default(),
                            rss_ui::fmt_when(Some(it.seen_at), now)
                        )))
                        .when_some(it.action_detail.clone(), |d, det| {
                            d.child(div().text_size(px(11.)).text_color(t.text_dim).child(det))
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .flex_none()
                        .child(
                            div()
                                .px(px(9.))
                                .py(px(3.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg3)
                                .border_1()
                                .border_color(if active { t.accent } else { t.border })
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { t.accent } else { t.text_faint })
                                .child(rss_ui::action_label(&action)),
                        ),
                );
            // Play button for a non-torrent http(s) link.
            let link = it.link.clone().unwrap_or_default();
            let is_torrent = link.starts_with("magnet:") || link.to_ascii_lowercase().contains(".torrent");
            if !link.is_empty() && !is_torrent && (link.starts_with("http://") || link.starts_with("https://")) {
                let play = div()
                    .id(("rss-play", idx))
                    .px(px(9.))
                    .py(px(3.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(t.border)
                    .bg(t.bg3)
                    .text_size(px(11.))
                    .text_color(t.text)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.accent).text_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.rss_play_item(it_for_click.clone(), cx)))
                    .child("▶ Play");
                row = row.child(play);
            }
            items_col = items_col.child(row);
        }

        let feeds_scroll = div()
            .id("rss-feeds-scroll")
            .overflow_y_scroll()
            .flex_1()
            .min_h(px(0.))
            .child(feeds_col);
        let items_scroll = div()
            .id("rss-items-scroll")
            .overflow_y_scroll()
            .flex_1()
            .min_h(px(0.))
            .child(items_col);
        col = col.child(
            div()
                .flex()
                .flex_row()
                .gap(px(16.))
                .flex_1()
                .min_h(px(0.))
                .child(feeds_scroll)
                .child(items_scroll),
        );
        col.into_any_element()
    }

    fn render_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let map = match &self.settings_map {
            Ok(m) => m.clone(),
            Err(msg) => {
                return div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .p(px(14.))
                    .rounded(px(theme::RADIUS_CARD))
                    .bg(t.bg2)
                    .border_1()
                    .border_color(t.border)
                    .child(div().text_color(t.danger).font_weight(FontWeight::SEMIBOLD).child("Could not read settings"))
                    .child(div().text_size(px(12.)).text_color(t.text_dim).child(msg.clone()))
                    .child(div().text_size(px(12.)).text_color(t.text_faint).child(format!("Path: {}", self.db_path)))
                    .into_any_element();
            }
        };
        let rows = settings::entries(&map);
        let arb = settings::arbitration(&map);
        let jobs = settings::concurrent_jobs(&map);
        let frags = settings::concurrent_fragments(&map);
        let secrets = settings::secret_count(&rows);
        let gate_open = writes::WriteGate::from_env().is_allowed();
        let sub = format!(
            "{} · {} settings read from hub.db, {} credential{} masked.",
            if gate_open { settings::GATE_ON_LINE } else { settings::GATE_OFF_LINE },
            rows.len(),
            secrets,
            if secrets == 1 { "" } else { "s" }
        );

        // NOTE: the scroll container's child must NOT be `flex_1`/`min_h(0)` —
        // that shrank the column to the viewport height, the scroller saw no
        // overflow and the mouse wheel did nothing. `flex_none` + full width
        // lets the column take its natural (tall) height so the page scrolls.
        let mut col = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(relative(1.))
            .min_w(px(0.))
            .gap(px(10.))
            .child(self.page_heading("Settings", Some(sub)));

        if let Some(note) = &self.settings_note {
            col = col.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }

        // ── Appearance: theme picker (all 11 ThemeId palettes) ─────────
        let active_theme = theme::active();
        let mut app_body = div().flex().flex_col().gap(px(8.));
        app_body = app_body.child(
            div()
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_faint)
                .child("Click a palette to apply it everywhere — saved to gpui-prefs.json and restored on the next launch."),
        );
        let mut theme_grid = div().flex().flex_row().flex_wrap().gap(px(8.));
        for (i, id) in theme::ThemeId::all().iter().enumerate() {
            let id = *id;
            let sw = id.swatch();
            let is_active = id == active_theme;
            let name = id.name();
            let desc = id.description();
            theme_grid = theme_grid.child(
                div()
                    .id(("set-theme", i))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w(px(210.))
                    .p(px(10.))
                    .rounded(px(12.))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(if is_active { t.accent } else { t.border })
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.border_strong))
                    .on_click(cx.listener(move |this, _, _, cx| this.apply_theme(id, cx)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(4.))
                            .child(div().w(px(30.)).h(px(20.)).rounded(px(5.)).bg(sw.bg))
                            .child(div().w(px(30.)).h(px(20.)).rounded(px(5.)).bg(sw.bg2))
                            .child(div().w(px(30.)).h(px(20.)).rounded(px(5.)).bg(sw.accent)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_UI))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text)
                                    .child(name),
                            )
                            .when(is_active, |d| {
                                d.child(
                                    div()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(px(theme::RADIUS_PILL))
                                        .bg(t.accent_soft)
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.accent)
                                        .child("✓ Active"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_TAG))
                            .text_color(t.text_faint)
                            .line_clamp(2)
                            .child(desc),
                    ),
            );
        }
        app_body = app_body.child(theme_grid);
        if let Some(v) = map.get("ui_theme").map(|v| v.as_str()).filter(|v| !v.is_empty()) {
            app_body = app_body.child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .child(format!("hub.db ui_theme = “{v}” (the Tauri picker's value — the GPUI picker above is authoritative).")),
            );
        }
        col = col.child(self.settings_card("APPEARANCE", app_body.into_any_element()));

        // ── Downloads & source arbitration ────────────────────────────
        let mut dl = div().flex().flex_col().gap(px(10.));

        dl = dl.child(
            div()
                .text_size(px(theme::TEXT_TAG))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text_dim)
                .child("SOURCE PRIORITY"),
        );
        // Owner wave 2b: the source priority is a GPUI-owned preference saved to
        // gpui-prefs.json (never the hub.db write path), so a click selects
        // immediately and persists across restarts.
        let (prio_sel, prio_stored) = settings::source_priority_pref(&self.prefs);
        let mut prio_row = div().flex().flex_row().flex_wrap().items_center().gap(px(8.));
        for (i, p) in settings::PRIORITIES.iter().enumerate() {
            let p = *p;
            let active = prio_sel == p;
            prio_row = prio_row.child(
                div()
                    .id(("set-prio", i))
                    .px(px(12.)).py(px(6.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD))
                    .when(!active, |d| {
                        d.bg(t.bg2)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.text_dim)
                            .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apply_source_priority(p, cx);
                    }))
                    .child(p.label()),
            );
        }
        dl = dl.child(prio_row);
        let prio_state = if prio_stored {
            "stored in gpui-prefs.json"
        } else {
            "documented default — pick one to save it"
        };
        let prio_line = div()
            .flex().flex_row().items_center().gap(px(6.))
            .text_size(px(theme::TEXT_TAG))
            .text_color(t.text_faint)
            .child(format!("{} · {}", prio_sel.note(), prio_state));
        dl = dl.child(prio_line);

        // Season rule (owner decision 2): sequential episodes, no choice stored.
        dl = dl.child(
            div()
                .flex().flex_row().items_center().gap(px(10.))
                .p(px(10.))
                .rounded(px(12.))
                .bg(t.bg3)
                .child(
                    div()
                        .px(px(8.)).py(px(2.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg4)
                        .text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_dim)
                        .child("SEQUENTIAL"),
                )
                .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).flex_1().min_w(px(0.)).child(settings::SEASON_NOTE)),
        );

        // Slow-lane warning toggle (design default: on).
        let slow_on = arb.slow_lane_warning;
        let slow_state = if arb.slow_lane_stored { "stored in hub.db" } else { "documented default" };
        let mut slow_row = div()
                .flex().flex_row().items_center().gap(px(10.))
                .child(
                    div()
                        .flex().flex_col().gap(px(2.)).flex_1().min_w(px(0.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Slow-lane warning"))
                        .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(settings::SLOW_LANE_NOTE)),
                )
                .child(
                    div()
                        .id("set-slow-lane")
                        .px(px(12.)).py(px(5.))
                        .rounded(px(theme::RADIUS_PILL))
                        .text_size(px(theme::TEXT_TAG))
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .when(slow_on, |d| d.bg(t.accent_soft).text_color(t.accent).border_1().border_color(t.accent))
                        .when(!slow_on, |d| d.bg(t.bg2).text_color(t.text_dim).border_1().border_color(t.border))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.settings_apply(
                                settings::KEY_SLOW_LANE_WARNING,
                                Some(if slow_on { "0" } else { "1" }),
                                cx,
                            );
                        }))
                        .child(format!("{} · {}", if slow_on { "On" } else { "Off" }, slow_state)),
                );
        if arb.slow_lane_stored {
            slow_row = slow_row.child(self.reset_chip(settings::KEY_SLOW_LANE_WARNING, cx));
        }
        dl = dl.child(slow_row);

        // Poster cache cap (POSTER-STORAGE.md; stored key posters_max_gb).
        let cap_now = arb.posters_max_gb;
        let cap_state = if arb.posters_stored { "stored in hub.db" } else { "default · not stored yet" };
        let mut cap_row = div()
                .flex().flex_row().items_center().gap(px(10.))
                .child(
                    div()
                        .flex().flex_col().gap(px(2.)).flex_1().min_w(px(0.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Poster cache cap"))
                        .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child("posters_max_gb — enforced after each poster prefetch; library art is never evicted, only non-library art is LRU-pruned oldest-first.")),
                )
                .child(
                    div()
                        .id("set-poster-cap")
                        .px(px(12.)).py(px(5.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .text_size(px(theme::TEXT_TAG))
                        .text_color(t.text_dim)
                        .cursor_pointer()
                        .hover(|s| s.border_color(t.border_strong).text_color(t.text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = settings::next_poster_cap(cap_now).to_string();
                            this.settings_apply(settings::KEY_POSTERS_MAX_GB, Some(&next), cx);
                        }))
                        .child(format!("{} GB · {}", arb.posters_max_gb, cap_state)),
                );
        if arb.posters_stored {
            cap_row = cap_row.child(self.reset_chip(settings::KEY_POSTERS_MAX_GB, cx));
        }
        dl = dl.child(cap_row);

        // Downloads at once (reference range 1..=4, default 2) + fragments.
        let mut jobs_row = div().flex().flex_row().items_center().gap(px(8.));
        for n in settings::MIN_CONCURRENT_JOBS..=settings::MAX_CONCURRENT_JOBS {
            let active = jobs.effective == n;
            jobs_row = jobs_row.child(
                div()
                    .id(("set-jobs", n as usize))
                    .w(px(30.)).h(px(28.))
                    .flex().items_center().justify_center()
                    .rounded(px(9.))
                    .text_size(px(theme::TEXT_UI))
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent).text_color(t.on_accent).font_weight(FontWeight::SEMIBOLD))
                    .when(!active, |d| d.bg(t.bg2).border_1().border_color(t.border).text_color(t.text_dim).hover(|s| s.border_color(t.border_strong).text_color(t.text)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let v = n.to_string();
                        this.settings_apply(settings::KEY_CONCURRENT_JOBS, Some(&v), cx);
                    }))
                    .child(n.to_string()),
            );
        }
        let mut jobs_desc = div()
                .flex().flex_col().gap(px(2.)).flex_1().min_w(px(0.))
                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Downloads at once"))
                .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(jobs.line(settings::DEFAULT_CONCURRENT_JOBS, settings::MAX_CONCURRENT_JOBS)));
        if matches!(jobs.status, settings::ConcStatus::Stored) {
            jobs_desc = jobs_desc.child(self.reset_chip(settings::KEY_CONCURRENT_JOBS, cx));
        }
        dl = dl.child(
            div()
                .flex().flex_row().items_center().gap(px(12.))
                .child(jobs_desc)
                .child(jobs_row),
        );
        dl = dl.child(
            div()
                .flex().flex_col().gap(px(2.))
                .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Fragments per download"))
                .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint).child(format!("yt-dlp -N · {}", frags.line(settings::DEFAULT_CONCURRENT_FRAGMENTS, settings::MAX_CONCURRENT_FRAGMENTS)))),
        );

        // Every stored download-related row, raw (secrets masked).
        let dl_rows = settings::rows_in(&rows, settings::Section::Downloads);
        if !dl_rows.is_empty() {
            let mut stored = div()
                .flex().flex_col().gap(px(2.))
                .pt(px(8.))
                .border_t_1()
                .border_color(t.border)
                .child(div().text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_faint).child("STORED IN hub.db"));
            for r in &dl_rows {
                stored = stored.child(self.settings_kv(r));
            }
            dl = dl.child(stored);
        }
        col = col.child(self.settings_card("DOWNLOADS & SOURCE ARBITRATION", dl.into_any_element()));

        // Auto-download: the real `auto_downloads` journal + gated controls.
        col = col.child(self.render_autodl_card(cx));

        // Remaining stored sections (only when they have rows).
        for (sec, title) in settings::SECTIONS {
            if matches!(sec, settings::Section::Appearance | settings::Section::Downloads) {
                continue;
            }
            let sec_rows = settings::rows_in(&rows, sec);
            if sec_rows.is_empty() {
                continue;
            }
            let mut body = div().flex().flex_col().gap(px(2.));
            for r in &sec_rows {
                body = body.child(self.settings_kv(r));
            }
            col = col.child(self.settings_card(title, body.into_any_element()));
        }
        if rows.is_empty() {
            col = col.child(self.settings_card(
                "STORED SETTINGS",
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .child("The settings table is empty — nothing stored yet.")
                    .into_any_element(),
            ));
        }

        // ── Backups & rollback (U7b) ──────────────────────────────────
        let backups: Vec<std::path::PathBuf> = paths::default_db_path()
            .map(|p| {
                let mut b = writes::list_backups(&p);
                b.reverse();
                b
            })
            .unwrap_or_default();
        let mut bk = div().flex().flex_col().gap(px(6.));
        if backups.is_empty() {
            bk = bk.child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .child("No backups yet — the first gated write copies hub.db to hub.db.bak-<timestamp> next to it."),
            );
        } else {
            for b in backups {
                let name = b.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let target = b.clone();
                bk = bk.child(
                    div()
                        .flex().flex_row().items_center().gap(px(10.))
                        .py(px(3.))
                        .child(div().flex_1().min_w(px(0.)).text_size(px(theme::TEXT_UI)).text_color(t.text).child(name))
                        .child(
                            div()
                                .id(format!("restore-{}", target.display()))
                                .px(px(9.)).py(px(3.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg3)
                                .border_1()
                                .border_color(t.border)
                                .text_size(px(10.5))
                                .text_color(if gate_open { t.text } else { t.text_dim })
                                .cursor_pointer()
                                .hover(|s| s.border_color(t.border_strong))
                                .on_click(cx.listener(move |this, _, _, cx| this.settings_restore(target.clone(), cx)))
                                .child("Restore"),
                        ),
                );
            }
            bk = bk.child(
                div()
                    .text_size(px(10.))
                    .text_color(t.text_faint)
                    .child("Restore copies the backup over hub.db and saves the current file as hub.db.pre-rollback-<timestamp> first. Restart the Tauri app if it is open so it re-reads the file."),
            );
        }
        col = col.child(self.settings_card("BACKUPS & ROLLBACK", bk.into_any_element()));

        // ── Poster cache (U8c) ────────────────────────────────────────
        let (held, held_bytes) = {
            let cache = self.art_cache.read(cx);
            (cache.held(), cache.held_bytes())
        };
        let stats_line = settings::cache_stats_line(self.art_stats.as_ref(), held, held_bytes);
        let button_label = match self.prefetch {
            Some((p, n)) => format!("Fetching… {p} / {n}"),
            None => "Prefetch library posters".to_string(),
        };
        let mut pc = div().flex().flex_col().gap(px(8.));
        pc = pc.child(
            div()
                .flex().flex_row().items_center().gap(px(12.))
                .child(
                    div()
                        .flex().flex_col().gap(px(2.)).flex_1().min_w(px(0.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Library poster prefetch"))
                        .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint)
                            .child("Downloads the ok TMDB poster (w342) and backdrop (w780) URLs from hub.db into <data dir>/posters, then applies the posters_max_gb cap (library art is never evicted). Cache only — hub.db is not modified.")),
                )
                .child(
                    div()
                        .id("prefetch-posters")
                        .px(px(12.)).py(px(6.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.accent).text_color(t.on_accent)
                        .text_size(px(theme::TEXT_TAG)).font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.start_prefetch(cx)))
                        .child(button_label),
                ),
        );
        pc = pc.child(
            div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).child(stats_line),
        );
        if let Some(note) = &self.prefetch_note {
            pc = pc.child(
                div().px(px(12.)).py(px(8.)).rounded(px(10.))
                    .bg(t.accent_soft).border_1().border_color(t.accent)
                    .text_size(px(11.5)).text_color(t.text)
                    .child(note.clone()),
            );
        }
        let la_label = match self.local_art {
            Some((p, n)) => format!("Extracting… {p} / {n}"),
            None => "Extract local cover art".to_string(),
        };
        pc = pc.child(
            div()
                .flex().flex_row().items_center().gap(px(12.))
                .child(
                    div()
                        .flex().flex_col().gap(px(2.)).flex_1().min_w(px(0.))
                        .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child("Local cover art"))
                        .child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_faint)
                            .child("Extracts one frame with ffmpeg for each local library video that has no TMDB poster and stores it at <data dir>/posters/local/<sha1[0..12]>.jpg with a local_art index row. A missing ffmpeg or a failed decode is reported; no placeholder image is written. Cache only — hub.db is not modified.")),
                )
                .child(
                    div()
                        .id("local-cover-art")
                        .px(px(12.)).py(px(6.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.accent).text_color(t.on_accent)
                        .text_size(px(theme::TEXT_TAG)).font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.start_local_art(cx)))
                        .child(la_label),
                ),
        );
        if let Some(note) = &self.local_art_note {
            pc = pc.child(
                div().px(px(12.)).py(px(8.)).rounded(px(10.))
                    .bg(t.accent_soft).border_1().border_color(t.accent)
                    .text_size(px(11.5)).text_color(t.text)
                    .child(note.clone()),
            );
        }
        col = col.child(self.settings_card("POSTER CACHE", pc.into_any_element()));

        // ── Sources (owner wave 2b: the old Sources tab, folded into Settings) ──
        let mut src_body = div().flex().flex_col().gap(px(10.));
        src_body = src_body.child(
            div()
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_faint)
                .child("Every source the old Sources tab listed. NEPU / Movy / Cinejoy take a domain override (saved to gpui-prefs.json; the resolver still targets the build's configured host until a core change) and can autofetch their live domain via OpenRouter (one cheap flash call per click — never automatic)."),
        );
        let mut src_grid = div().flex().flex_row().flex_wrap().gap(px(10.));
        for (i, spec) in sources_ui::CARDS.iter().enumerate() {
            let spec = *spec;
            let id = spec.id;
            let status = self.source_status_line(id);
            let page = spec.page;
            let autofetchable = matches!(id, "nepu" | "movy" | "cinejoy");
            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .w(px(330.))
                .p(px(12.))
                .rounded(px(theme::RADIUS_CARD))
                .bg(t.bg3)
                .border_1()
                .border_color(t.border)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(div().text_size(px(18.)).text_color(t.accent).child(spec.glyph))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text)
                                .child(spec.name),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .id(("src-open", i))
                                .px(px(9.))
                                .py(px(3.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg2)
                                .border_1()
                                .border_color(t.border)
                                .text_size(px(10.5))
                                .text_color(t.text_dim)
                                .cursor_pointer()
                                .hover(|s| s.border_color(t.accent).text_color(t.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.page = page;
                                    this.source_note = None;
                                    cx.notify();
                                }))
                                .child("Open →"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_TAG))
                        .text_color(t.text_dim)
                        .line_clamp(2)
                        .child(status),
                );
            if autofetchable {
                let fh = self.domain_focus.get(id).cloned();
                let buf = self.domain_edit.get(id).cloned().unwrap_or_default();
                let empty = buf.is_empty();
                let shown = if empty {
                    "domain override (blank = build default)".to_string()
                } else {
                    buf.clone()
                };
                let focused = self
                    .domain_focus
                    .get(id)
                    .map(|f| f.is_focused(window))
                    .unwrap_or(false);
                let text_color = if empty { t.text_faint } else { t.text };
                let mut input = div()
                    .id(("src-domain", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .w(relative(1.))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.input_bg)
                    .border_1()
                    .border_color(if focused { t.accent } else { t.input_border })
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(text_color)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(f) = this.domain_focus.get(id) {
                            window.focus(f, cx);
                        }
                        cx.notify();
                    }))
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        if ev.keystroke.key == "enter" {
                            this.save_domain_override(id, cx);
                            return;
                        }
                        let buf = this.domain_edit.entry(id.to_string()).or_default();
                        if edit_line(buf, ev) {
                            cx.notify();
                        }
                    }));
                if let Some(f) = fh {
                    input = input.track_focus(&f);
                }
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(input.child(shown))
                        .child(
                            div()
                                .id(("src-domain-save", i))
                                .px(px(9.))
                                .py(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg2)
                                .border_1()
                                .border_color(t.border)
                                .text_size(px(10.5))
                                .text_color(t.text_dim)
                                .cursor_pointer()
                                .hover(|s| s.border_color(t.accent).text_color(t.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.save_domain_override(id, cx);
                                }))
                                .child("Save"),
                        ),
                );
                let (auto_label, tone) = match self.source_autofetch.get(id) {
                    Some(AutofetchState::Loading) => ("Checking domains…".to_string(), 0),
                    Some(AutofetchState::Done(Ok(ds))) if !ds.is_empty() => {
                        (format!("✓ {}", ds.join(", ")), 1)
                    }
                    Some(AutofetchState::Done(Ok(_))) => ("no working domain found".to_string(), 0),
                    Some(AutofetchState::Done(Err(e))) => (format!("✕ {e}"), 2),
                    None => ("⟳ Autofetch domains".to_string(), -1),
                };
                let default_domain = source_default_domain(id);
                let name = spec.name;
                let mut af = div()
                    .id(("src-autofetch", i))
                    .self_start()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(theme::RADIUS_PILL))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(tone == -1, |d| {
                        d.bg(t.accent_soft)
                            .text_color(t.accent)
                            .border_1()
                            .border_color(t.accent)
                            .cursor_pointer()
                            .hover(|s| s.bg(t.accent).text_color(t.on_accent))
                    })
                    .when(tone == 0, |d| d.bg(t.bg2).text_color(t.text_dim).border_1().border_color(t.border))
                    .when(tone == 1, |d| d.bg(t.bg2).text_color(t.ok).border_1().border_color(t.border))
                    .when(tone == 2, |d| d.bg(t.bg2).text_color(t.danger).border_1().border_color(t.border))
                    .child(auto_label);
                if tone == -1 {
                    af = af.on_click(cx.listener(move |this, _, _, cx| {
                        this.autofetch_domains(id, name, default_domain, cx);
                    }));
                }
                card = card.child(af);
            }
            src_grid = src_grid.child(card);
        }
        src_body = src_body.child(src_grid);
        col = col.child(self.settings_card("SOURCES", src_body.into_any_element()));

        col = col.child(
            div()
                .text_size(px(theme::TEXT_TAG))
                .text_color(t.text_faint)
                .child(format!(
                    "{} rows · {} credential{} masked · {} · {}",
                    rows.len(),
                    secrets,
                    if secrets == 1 { "" } else { "s" },
                    if gate_open { "writes enabled" } else { "read-only (GALAHUB_ALLOW_WRITES unset)" },
                    self.db_path
                )),
        );

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .child(
                div()
                    .id("settings-scroll")
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(col),
            )
            .into_any_element()
    }

    /// One settings section card: uppercase tag heading + body.
    fn settings_card(&self, title: &'static str, body: AnyElement) -> AnyElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_faint)
                    .child(title),
            )
            .child(body)
            .into_any_element()
    }

    /// One stored setting: friendly label (or raw key) + display value, with
    /// a MASKED tag for credentials.
    fn settings_kv(&self, r: &settings::SettingRow) -> AnyElement {
        let t = self.theme.clone();
        let raw_key = r.key != r.label;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .py(px(3.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .flex_1()
                    .min_w(px(0.))
                    .child(div().text_size(px(theme::TEXT_UI)).text_color(t.text).child(r.label.clone()))
                    .when(raw_key, |d| {
                        d.child(div().text_size(px(10.)).text_color(t.text_faint).child(r.key.clone()))
                    }),
            )
            .when(r.secret, |d| {
                d.child(
                    div()
                        .px(px(7.)).py(px(2.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg4)
                        .text_size(px(10.))
                        .text_color(t.text_dim)
                        .child("MASKED"),
                )
            })
            .child(
                div()
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(if r.secret { t.text_dim } else { t.text })
                    .child(r.value.clone()),
            )
            .into_any_element()
    }

    // ══════════════════════════════════════════════════════════════════════════
    // W2-C: the Downloads tab — real jobs via downloads_service + downloads_ui.
    // ══════════════════════════════════════════════════════════════════════════

    /// Build the download service the first time the tab is shown. Idempotent;
    /// on the honest `yt-dlp not found` (or unreadable hub.db) error it stores
    /// the reason and never fakes a job.
    fn ensure_downloads(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.downloads, DownloadsState::Idle) {
            return;
        }
        let cfg = match paths::default_db_path() {
            Ok(p) => ServiceConfig::from_db_path(&p),
            Err(e) => Err(e),
        };
        self.downloads = match cfg {
            Ok(c) => match DownloadsService::spawn(c) {
                Ok(svc) => DownloadsState::Ready(svc),
                Err(e) => DownloadsState::Unavailable(e),
            },
            Err(e) => DownloadsState::Unavailable(e),
        };
        if self.refresh_downloads() {
            cx.notify();
        }
    }

    /// Pull a fresh `snapshot()` from the service; true when it changed.
    fn refresh_downloads(&mut self) -> bool {
        if let DownloadsState::Ready(svc) = &self.downloads {
            let view = svc.snapshot();
            if view != self.downloads_queue {
                self.downloads_queue = view;
                return true;
            }
        }
        false
    }

    /// Start the ~500 ms snapshot poll once. The loop ends itself when the page
    /// is left or no service is running, and re-arms on the next visit.
    fn ensure_downloads_tick(&mut self, cx: &mut Context<Self>) {
        if self.downloads_tick_started {
            return;
        }
        self.downloads_tick_started = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let keep = this
                    .update(cx, |view, cx| view.downloads_poll_once(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn downloads_poll_once(&mut self, cx: &mut Context<Self>) -> bool {
        if self.page != "downloads" || !matches!(self.downloads, DownloadsState::Ready(_)) {
            self.downloads_tick_started = false;
            return false;
        }
        if self.refresh_downloads() {
            cx.notify();
        }
        true
    }

    /// Pause a running job or resume a paused one, by id.
    fn dl_pause_toggle(&mut self, id: u64, cx: &mut Context<Self>) {
        if let DownloadsState::Ready(svc) = &self.downloads {
            if let Some(job) = svc.queue().job(id) {
                if job.status == STATUS_PAUSED {
                    svc.resume(id);
                } else {
                    svc.pause(id);
                }
            }
        }
        self.refresh_downloads();
        cx.notify();
    }

    fn dl_cancel(&mut self, id: u64, cx: &mut Context<Self>) {
        if let DownloadsState::Ready(svc) = &self.downloads {
            svc.cancel(id);
        }
        self.refresh_downloads();
        cx.notify();
    }

    fn dl_retry(&mut self, id: u64, cx: &mut Context<Self>) {
        if let DownloadsState::Ready(svc) = &self.downloads {
            svc.retry(id);
        }
        self.refresh_downloads();
        cx.notify();
    }

    fn dl_prioritize(&mut self, id: u64, cx: &mut Context<Self>) {
        if let DownloadsState::Ready(svc) = &self.downloads {
            svc.prioritize(id);
        }
        self.refresh_downloads();
        cx.notify();
    }

    fn dl_toggle_pause_all(&mut self, cx: &mut Context<Self>) {
        if let DownloadsState::Ready(svc) = &self.downloads {
            let now = !svc.paused_all();
            svc.set_paused_all(now);
        }
        cx.notify();
    }

    /// The Discover/Library ⇩ action: enqueue a real job for a direct URL, or
    /// set an honest note when resolution still needs the wry resolver host.
    /// `quality` is a yt-dlp quality token ([`downloads::QUALITIES`]); `None`
    /// lets the queue default to `best`.
    fn download_item(
        &mut self,
        url: String,
        title: String,
        poster_key: Option<String>,
        quality: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match download_action(Some(url.as_str())) {
            DownloadAction::NeedsResolver => {
                self.discover_note = Some(format!(
                    "“{title}”: no direct URL — play it from its source page to resolve via \
                     Cinejoy → Movy → NEPU; queuing a resolved stream is not wired yet, so nothing was queued."
                ));
            }
            DownloadAction::Queue => {
                self.ensure_downloads(cx);
                let note = match &self.downloads {
                    DownloadsState::Ready(svc) => {
                        let mut job = ResolvedJob::url(url);
                        job.title = Some(title.clone());
                        job.meta.poster_key = poster_key;
                        job.quality = quality;
                        match svc.enqueue_resolved(job) {
                            Ok(_) => format!("queued · {title}"),
                            Err(e) => format!("“{title}”: {e}"),
                        }
                    }
                    DownloadsState::Unavailable(e) => format!("“{title}”: {e}"),
                    DownloadsState::Idle => {
                        format!("“{title}”: downloads are not available right now.")
                    }
                };
                self.discover_note = Some(note);
            }
        }
        cx.notify();
    }

    /// The manual Downloads entry: a URL text field + a quality pill + Start.
    /// The field's focus/typing mirrors `resolver_input`; the quality pill cycles
    /// through [`downloads_ui::QUALITY_OPTIONS`]; Start runs through
    /// [`Self::start_url_download`], which refuses an empty/non-http(s) URL with
    /// an honest hint and clears the field only on a real enqueue.
    fn downloads_url_input(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let focused = self.downloads_url_focus.is_focused(window);
        let empty = self.downloads_url.is_empty();
        let shown = if empty {
            "Paste a video URL (http/https)".to_string()
        } else {
            self.downloads_url.clone()
        };
        let text_color = if empty { t.text_faint } else { t.text };
        div()
            .id("dl-url-input")
            .track_focus(&self.downloads_url_focus)
            .flex()
            .flex_row()
            .items_center()
            .flex_1()
            .min_w(px(0.))
            .h(px(30.))
            .px(px(10.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.input_bg)
            .border_1()
            .border_color(if focused { t.accent } else { t.input_border })
            .text_size(px(theme::TEXT_UI))
            .text_color(text_color)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.downloads_url_focus, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                if ev.keystroke.key == "enter" {
                    this.start_url_download(cx);
                    return;
                }
                if edit_line(&mut this.downloads_url, ev) {
                    cx.notify();
                }
            }))
            .child(shown)
            .into_any_element()
    }

    fn downloads_quality_pill(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let label = downloads_ui::quality_label(self.downloads_quality_idx);
        div()
            .id(("dl-quality", 0usize))
            .flex_none()
            .h(px(30.))
            .px(px(12.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(t.bg3)
            .border_1()
            .border_color(t.border)
            .flex()
            .items_center()
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.text_dim)
            .cursor_pointer()
            .hover(|s| s.border_color(t.accent).text_color(t.accent))
            .on_click(cx.listener(|this, _, _, cx| {
                this.downloads_quality_idx =
                    downloads_ui::next_quality_index(this.downloads_quality_idx);
                cx.notify();
            }))
            .child(format!("Quality: {label}"))
            .into_any_element()
    }

    fn downloads_start_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let ok = downloads_ui::is_acceptable_download_url(&self.downloads_url);
        div()
            .id(("dl-start", 0usize))
            .flex_none()
            .h(px(30.))
            .px(px(14.))
            .rounded(px(theme::RADIUS_PILL))
            .bg(if ok { t.accent } else { t.bg3 })
            .border_1()
            .border_color(if ok { t.accent } else { t.border })
            .flex()
            .items_center()
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::BOLD)
            .text_color(if ok { t.on_accent } else { t.text_faint })
            .cursor_pointer()
            .when(ok, |d| d.hover(|s| s.bg(t.accent_hover)))
            .on_click(cx.listener(|this, _, _, cx| this.start_url_download(cx)))
            .child("⤓ Start")
            .into_any_element()
    }

    /// The URL + quality + Start row shown at the top of the Downloads tab.
    fn downloads_entry_row(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .w(relative(1.))
            .child(self.downloads_url_input(window, cx))
            .child(self.downloads_quality_pill(cx))
            .child(self.downloads_start_button(cx))
            .into_any_element()
    }

    /// Enqueue the URL in the Downloads entry field through the real service,
    /// using the chosen quality token and a title derived from the URL. Honest
    /// gating: an empty/non-http(s) value sets a hint and queues nothing. The
    /// field clears only after a real enqueue attempt (success or a service
    /// error — the field is consumed either way).
    fn start_url_download(&mut self, cx: &mut Context<Self>) {
        let raw = self.downloads_url.trim().to_string();
        if !downloads_ui::is_acceptable_download_url(&raw) {
            self.discover_note = Some(if raw.is_empty() {
                "Enter a http(s) video URL first — nothing was queued.".to_string()
            } else {
                format!("“{raw}” is not a http(s) URL — nothing was queued.")
            });
            cx.notify();
            return;
        }
        let quality = downloads_ui::quality_token(self.downloads_quality_idx).to_string();
        let title = downloads::label_from_url(&raw);
        self.download_item(raw, title, None, Some(quality), cx);
        self.downloads_url.clear();
        cx.notify();
    }

    fn dl_chip(&self, label: &str, count: usize, gold: bool) -> AnyElement {
        let t = self.theme.clone();
        div()
            .px(px(10.))
            .py(px(3.))
            .rounded(px(theme::RADIUS_PILL))
            .when(gold, |d| d.bg(t.accent).text_color(t.on_accent))
            .when(!gold, |d| {
                d.bg(t.bg3).border_1().border_color(t.border).text_color(t.text_dim)
            })
            .text_size(px(theme::TEXT_TAG))
            .font_weight(FontWeight::SEMIBOLD)
            .child(format!("{label} {count}"))
            .into_any_element()
    }

    /// A small pill: gold = source/fastest, amber = slow/failover, else grey.
    fn dl_pill(&self, label: String, gold: bool, amber: bool) -> AnyElement {
        let t = self.theme.clone();
        div()
            .px(px(8.))
            .py(px(2.))
            .rounded(px(theme::RADIUS_PILL))
            .when(gold || amber, |d| d.bg(t.accent_soft).text_color(t.accent))
            .when(!gold && !amber, |d| d.bg(t.bg4).text_color(t.text_dim))
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(label)
            .into_any_element()
    }

    /// A round icon button with a real handler bound by the caller.
    fn dl_button(&self, id: (&'static str, usize), glyph: &str) -> gpui_kit::Stateful<gpui_kit::Div> {
        let t = self.theme.clone();
        div()
            .id(id)
            .flex_none()
            .w(px(26.))
            .h(px(26.))
            .rounded(px(13.))
            .bg(t.bg3)
            .border_1()
            .border_color(t.border)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.))
            .text_color(t.text)
            .cursor_pointer()
            .hover(|s| s.bg(t.bg4).text_color(t.accent))
            .child(glyph.to_string())
    }

    fn dl_section_header(&self, label: &'static str) -> AnyElement {
        let t = self.theme.clone();
        div()
            .pt(px(6.))
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.text_faint)
            .child(label)
            .into_any_element()
    }

    /// An honest muted poster slot (poster files are not fetched yet). The
    /// glyph differs when the job carries a poster key.
    fn dl_poster(&self, card: &JobCard) -> AnyElement {
        let t = self.theme.clone();
        let glyph = if card.poster_key.is_some() { "◧" } else { "▤" };
        div()
            .flex_none()
            .w(px(44.))
            .h(px(64.))
            .rounded(px(8.))
            .bg(t.bg3)
            .border_1()
            .border_color(t.border)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(18.))
            .text_color(t.text_faint)
            .child(glyph)
            .into_any_element()
    }

    fn render_active_card(&self, card: &JobCard, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let id = card.id;
        let paused = card.paused;
        let border = if card.failover_note.is_some() { t.accent } else { t.border };

        let mut pills = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(self.dl_pill(card.source_pill.clone(), false, false));
        if card.fastest {
            pills = pills.child(self.dl_pill("⚡ fastest".into(), true, false));
        }
        if card.slow_lane {
            let label = card.slow_lane_label.clone().unwrap_or_else(|| "slow".into());
            pills = pills.child(self.dl_pill(label, false, true));
        }
        if paused {
            pills = pills.child(self.dl_pill("Paused".into(), false, false));
        }

        let mut info = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .overflow_hidden()
                    .child(card.title.clone()),
            )
            .child(pills);
        if let Some(note) = &card.failover_note {
            info = info.child(div().text_size(px(10.5)).text_color(t.accent).child(note.clone()));
        }
        info = info.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .h(px(5.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg4)
                        .child(
                            div()
                                .w(relative((card.percent / 100.0) as f32))
                                .h(px(5.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_TAG))
                        .text_color(t.text_dim)
                        .child(card.status_line.clone()),
                ),
        );
        if let Some(sp) = &card.season {
            let mut season = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(div().text_size(px(10.5)).text_color(t.text_dim).child(sp.label()))
                .child(
                    div()
                        .w(px(120.))
                        .h(px(4.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg4)
                        .child(
                            div()
                                .w(relative((sp.inner_percent / 100.0) as f32))
                                .h(px(4.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.accent),
                        ),
                );
            let ticks = finished_ticks(&sp.finished);
            if !ticks.is_empty() {
                season = season.child(div().text_size(px(10.)).text_color(t.ok).child(ticks));
            }
            info = info.child(season);
        }

        let pause_glyph = if paused { "▶" } else { "▮▮" };
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.))
            .p(px(12.))
            .rounded(px(16.))
            .bg(t.bg2)
            .border_1()
            .border_color(border)
            .child(self.dl_poster(card))
            .child(info)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        self.dl_button(("dl-pause", id as usize), pause_glyph)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dl_pause_toggle(id, cx)
                            })),
                    )
                    .child(
                        self.dl_button(("dl-cancel", id as usize), "✕")
                            .on_click(cx.listener(move |this, _, _, cx| this.dl_cancel(id, cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_queued_card(&self, card: &JobCard, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let id = card.id;
        let mut info = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_dim)
                    .overflow_hidden()
                    .child(card.title.clone()),
            )
            .child(self.dl_pill(card.source_pill.clone(), false, false));
        if let Some(note) = &card.queued_note {
            info = info.child(div().text_size(px(10.5)).text_color(t.text_faint).child(note.clone()));
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.))
            .p(px(12.))
            .rounded(px(16.))
            .bg(t.bg)
            .border_1()
            .border_color(t.border)
            .child(self.dl_poster(card))
            .child(info)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        self.dl_button(("dl-prio", id as usize), "↑").on_click(
                            cx.listener(move |this, _, _, cx| this.dl_prioritize(id, cx)),
                        ),
                    )
                    .child(
                        self.dl_button(("dl-qcancel", id as usize), "✕").on_click(
                            cx.listener(move |this, _, _, cx| this.dl_cancel(id, cx)),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn render_completed_row(&self, card: &JobCard) -> AnyElement {
        let t = self.theme.clone();
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(12.))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(div().text_color(t.ok).child("✓"))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_color(t.text)
                    .overflow_hidden()
                    .child(card.title.clone()),
            )
            .child(self.dl_pill(card.source_pill.clone(), false, false));
        if let Some(d) = &card.duration_label {
            row = row.child(div().text_size(px(theme::TEXT_TAG)).text_color(t.text_dim).child(d.clone()));
        }
        row.into_any_element()
    }

    fn render_failed_row(&self, card: &JobCard, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let id = card.id;
        let err = card.error.clone().unwrap_or_else(|| card.status_line.clone());
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(12.))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border)
            .child(div().text_color(t.danger).child("✕"))
            .child(
                div()
                    .flex_none()
                    .max_w(px(220.))
                    .text_color(t.text)
                    .overflow_hidden()
                    .child(card.title.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .overflow_hidden()
                    .child(err),
            )
            .child(
                self.dl_button(("dl-retry", id as usize), "↻")
                    .on_click(cx.listener(move |this, _, _, cx| this.dl_retry(id, cx))),
            )
            .into_any_element()
    }

    /// The Downloads tab (concept `prompt-i4-downloads`): real header chips, the
    /// Auto pill, and the four sections built from the live queue. A service-less
    /// state shows the honest reason, never fake rows.
    /// The AUTO-DOWNLOAD card: the real `auto_downloads` journal rows + the
    /// gated enable / cap / cleanup / delete controls, plus the "Download top 5
    /// picks now" action. Shown on the Downloads page and in Settings. Nothing
    /// is invented — an empty journal, a disabled feature, or a read error is an
    /// explicit honest state.
    fn render_autodl_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let gate_open = writes::WriteGate::from_env().is_allowed();
        let enabled = self.autodl.is_enabled();
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(theme::RADIUS_CARD))
            .bg(t.bg2)
            .border_1()
            .border_color(t.border);

        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_TAG))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text_faint)
                        .child("AUTO-DOWNLOAD"),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .px(px(10.))
                        .py(px(3.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg3)
                        .border_1()
                        .border_color(t.border)
                        .text_size(px(10.))
                        .text_color(if gate_open { t.accent } else { t.text_dim })
                        .child(if gate_open {
                            "writes enabled"
                        } else {
                            "read-only (GALAHUB_ALLOW_WRITES unset)"
                        }),
                ),
        );
        card = card.child(
            div()
                .text_size(px(11.))
                .text_color(t.text_dim)
                .child(
                    "Picks can be downloaded automatically from NEPU, and the next \
                     episode of a series can be fetched. Only files this feature \
                     downloaded are ever deleted — your own library is never touched. \
                     This journal is separate from the manual Downloads queue.",
                ),
        );

        // Read error -> honest, no controls (nothing to act on).
        if let Some(e) = &self.autodl.error {
            card = card.child(self.src_empty(&format!("Auto-download unavailable — {e}")));
            return card.into_any_element();
        }

        // Enable toggle.
        card = card.child(
            div()
                .id(("autodl-enable", 0usize))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.autodl_toggle(cx)))
                .child(
                    div()
                        .px(px(8.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(if enabled { t.accent } else { t.border })
                        .bg(if enabled { t.accent } else { t.bg3 })
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if enabled { t.bg } else { t.text_dim })
                        .child(if enabled { "ON" } else { "OFF" }),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(t.text)
                        .child("Enable auto-download"),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(t.text_faint)
                        .child(if gate_open {
                            "click to toggle"
                        } else {
                            "enable writes to change"
                        }),
                ),
        );

        // Usage bar + line.
        let pct = self.autodl.usage_pct();
        let hot = self.autodl.usage_hot();
        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .w(relative(1.))
                        .h(px(6.))
                        .rounded(px(3.))
                        .bg(t.bg3)
                        .child(
                            div()
                                .h(px(6.))
                                .rounded(px(3.))
                                .w(relative(pct as f32 / 100.0))
                                .bg(if hot { t.danger } else { t.accent }),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_dim)
                        .child(self.autodl.usage_line()),
                ),
        );

        // Cap presets (the reference number input becomes pill presets in GPUI).
        let cur_cap = self.autodl.config.as_ref().map(|c| c.cap_gb).unwrap_or(0);
        let mut caps = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(t.text_faint)
                    .child("Storage cap:"),
            );
        for (i, gb) in [10u32, 25, 50, 100].iter().enumerate() {
            let gb = *gb;
            let active = gb == cur_cap;
            caps = caps.child(
                div()
                    .id(("autodl-cap", i))
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(if active { t.accent } else { t.bg3 })
                    .border_1()
                    .border_color(if active { t.accent } else { t.border })
                    .text_size(px(10.5))
                    .text_color(if active { t.bg } else { t.text_dim })
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.accent).text_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.autodl_set_cap(gb, cx)))
                    .child(format!("{gb} GB")),
            );
        }
        card = card.child(caps);

        // Actions.
        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap(px(6.))
                .child(
                    div()
                        .id(("autodl-top", 0usize))
                        .px(px(10.))
                        .py(px(3.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg3)
                        .border_1()
                        .border_color(t.border)
                        .text_size(px(10.5))
                        .text_color(t.text_dim)
                        .cursor_pointer()
                        .hover(|s| s.border_color(t.accent).text_color(t.accent))
                        .on_click(cx.listener(|this, _, _, cx| this.autodl_top_picks(cx)))
                        .child("Download top 5 picks now"),
                )
                .child(
                    div()
                        .id(("autodl-cleanup", 0usize))
                        .px(px(10.))
                        .py(px(3.))
                        .rounded(px(theme::RADIUS_PILL))
                        .bg(t.bg3)
                        .border_1()
                        .border_color(t.border)
                        .text_size(px(10.5))
                        .text_color(t.text_dim)
                        .cursor_pointer()
                        .hover(|s| s.border_color(t.accent).text_color(t.accent))
                        .on_click(cx.listener(|this, _, _, cx| this.autodl_cleanup(cx)))
                        .child("Clean up now"),
                ),
        );

        if let Some(note) = &self.autodl_note {
            card = card.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(10.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }

        // Journal rows (real, newest first).
        if self.autodl.items.is_empty() {
            card = card.child(self.src_empty(&self.autodl.empty_text()));
        } else {
            let mut list = div().flex().flex_col().gap(px(4.));
            for (i, it) in self.autodl.items.iter().enumerate() {
                let kind = autodl_ui::kind_label(&it.kind);
                let status = autodl_ui::status_label(&it.status);
                let size = if it.size_bytes > 0 {
                    autodl_ui::human_bytes(it.size_bytes as u64)
                } else {
                    "—".to_string()
                };
                let id = it.id;
                list = list.child(
                    div()
                        .id(("autodl-item", i))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(8.))
                        .bg(t.bg3)
                        .border_1()
                        .border_color(t.border)
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(t.bg2)
                                .text_size(px(9.5))
                                .text_color(t.text_dim)
                                .child(kind),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(11.5))
                                .text_color(t.text)
                                .child(it.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(t.text_faint)
                                .child(status),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(t.text_faint)
                                .child(size),
                        )
                        .child(
                            div()
                                .id(("autodl-del", i))
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg2)
                                .border_1()
                                .border_color(t.border)
                                .text_size(px(9.5))
                                .text_color(t.text_dim)
                                .cursor_pointer()
                                .hover(|s| s.border_color(t.danger).text_color(t.danger))
                                .on_click(cx.listener(move |this, _, _, cx| this.autodl_delete(id, cx)))
                                .child("Delete"),
                        ),
                );
            }
            card = card.child(list);
        }

        card.into_any_element()
    }

    fn render_downloads(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.ensure_downloads(cx);
        self.ensure_downloads_tick(cx);
        let t = self.theme.clone();

        if let DownloadsState::Unavailable(e) = &self.downloads {
            let e = e.clone();
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .gap(px(12.))
                .child(self.page_heading(
                    "Downloads",
                    Some("The download queue is not available on this machine".into()),
                ))
                .child(self.src_empty(&format!(
                    "{e} — place yt-dlp.exe under tools/ in the repo root (the same path the Tauri app uses). Nothing is queued or invented until it is present."
                )))
                .into_any_element();
        }

        let (frags, jobs) = match &self.downloads {
            DownloadsState::Ready(svc) => (svc.configured_fragments(), svc.concurrency()),
            _ => (0, 0),
        };
        let paused_all =
            matches!(&self.downloads, DownloadsState::Ready(svc) if svc.paused_all());
        let args_line = if self.downloads_args_open {
            match &self.downloads {
                DownloadsState::Ready(svc) => {
                    let dir = svc.downloads_dir().display().to_string();
                    svc.preview_args(None)
                        .map(|a| {
                            format!(
                                "yt-dlp: {} · output: {dir} · args: {}",
                                svc.ytdlp().display(),
                                a.join(" ")
                            )
                        })
                        .unwrap_or_else(|e| {
                            format!("yt-dlp: {} · args unavailable: {e}", svc.ytdlp().display())
                        })
                }
                _ => String::new(),
            }
        } else {
            String::new()
        };

        let counts = self.downloads_queue.counts;
        let sub = format!(
            "{} · {} frags · {} concurrent jobs",
            counts_line(&counts),
            frags,
            jobs
        );

        let chips = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(8.))
            .child(self.dl_chip("Active", counts.active, counts.active > 0))
            .child(self.dl_chip("Queued", counts.queued, false))
            .child(self.dl_chip("Completed", counts.completed, false))
            .child(self.dl_chip("Failed", counts.failed, false))
            .child(div().flex_1())
            .child(
                div()
                    .px(px(10.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.accent)
                    .child("⚡ Auto · fastest source"),
            )
            .child(
                div()
                    .id(("dl-pause-all", 0usize))
                    .px(px(10.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if paused_all { t.accent } else { t.text_dim })
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.accent).text_color(t.accent))
                    .on_click(cx.listener(|this, _, _, cx| this.dl_toggle_pause_all(cx)))
                    .child(if paused_all { "▶ resume all" } else { "▮▮ pause all" }),
            )
            .child(
                div()
                    .id(("dl-args", 0usize))
                    .px(px(10.))
                    .py(px(3.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.bg3)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(theme::TEXT_TAG))
                    .text_color(t.text_dim)
                    .cursor_pointer()
                    .hover(|s| s.border_color(t.accent).text_color(t.accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.downloads_args_open = !this.downloads_args_open;
                        cx.notify();
                    }))
                    .child("yt-dlp args"),
            );

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(10.))
            .child(self.page_heading("Downloads", Some(sub)))
            .child(chips);
        col = col.child(self.downloads_entry_row(window, cx));
        if !args_line.is_empty() {
            col = col.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .bg(t.bg)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(10.5))
                    .text_color(t.text_faint)
                    .child(args_line),
            );
        }

        let q = self.downloads_queue.clone();
        let mut body = div()
            .id("dl-scroll")
            .flex()
            .flex_col()
            .gap(px(10.))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        body = body.child(self.render_autodl_card(cx));
        if let Some(note) = &self.discover_note {
            body = body.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(t.accent_soft)
                    .border_1()
                    .border_color(t.accent)
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .child(note.clone()),
            );
        }
        if q.is_empty() {
            body = body.child(self.src_empty(
                "No downloads yet — downloads you start appear here.",
            ));
        } else {
            for (section, cards) in q.sections() {
                if cards.is_empty() {
                    continue;
                }
                let header = match section {
                    Section::Active => "ACTIVE",
                    Section::Queued => "QUEUED",
                    Section::Completed => "COMPLETED",
                    Section::Failed => "FAILED",
                };
                body = body.child(self.dl_section_header(header));
                for card in cards {
                    body = body.child(match section {
                        Section::Active => self.render_active_card(card, cx),
                        Section::Queued => self.render_queued_card(card, cx),
                        Section::Completed => self.render_completed_row(card),
                        Section::Failed => self.render_failed_row(card, cx),
                    });
                }
            }
            body = body.child(
                div()
                    .pt(px(6.))
                    .text_size(px(10.5))
                    .text_color(t.text_faint)
                    .child("Source order is measured, not fixed — NEPU is the last fallback."),
            );
        }
        col = col.child(body);
        col.into_any_element()
    }

    fn render_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme.clone();
        let page = self.page;
        let content: AnyElement = if page == "library" {
            self.render_library(window, cx)
        } else if page == "home" {
            self.render_home(window, cx)
        } else if page == "player" {
            self.render_player_page(cx)
        } else if page == "movies" {
            self.render_discover(window, cx)
        } else if page == "anime" {
            self.render_anime(window, cx)
        } else if page == "calendar" {
            self.render_calendar(cx)
        } else if page == "settings" {
            self.render_settings(window, cx)
        } else if page == "rss" {
            self.render_rss(window, cx)
        } else if page == "sources" {
            self.render_sources(window, cx)
        } else if page == "downloads" {
            self.render_downloads(window, cx)
        } else if let Some(sp) = sources_ui::SourcePage::from_page(page) {
            self.render_source_page(sp, window, cx)
        } else {
            let title = "GalaHub";
            let note = "Not ported yet.";
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(self.page_heading(title, None))
                .child(
                    div()
                        .p(px(14.))
                        .rounded(px(theme::RADIUS_CARD))
                        .bg(t.bg2)
                        .border_1()
                        .border_color(t.border)
                        .text_color(t.text_dim)
                        .child(note),
                )
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .h(relative(1.))
            .child(self.render_top_strip(window, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .p(px(if page == "player" { 0. } else { 22. }))
                    .child(content),
            )
            .into_any_element()
    }
}

impl Drop for AppView {
    /// Stop the download manager thread cleanly on app exit.
    fn drop(&mut self) {
        if let DownloadsState::Ready(svc) = &mut self.downloads {
            svc.shutdown();
        }
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_video_host(window, cx);
        // Pre-warm the resolver browser on the first frame so the first NEPU
        // catalog click does not pay Chromium's spawn cost.
        self.prewarm_resolver(window);
        // `galahub-gpui <file>`: start the requested file once mounted.
        if self.startup_play.is_some() {
            self.spawn_startup_play(cx);
        }
        let t = self.theme.clone();
        let rail = self.render_rail(cx);
        let main = self.render_main(window, cx);
        let pill = self.render_player_pill(cx);
        // Item 8: the honest player note is a TOP-CENTRE toast (over the top
        // strip) so it never covers the picture (the native mpv child draws
        // above GPUI in the content area).
        let note = self.player_note.clone();
        div()
            .relative()
            .flex()
            .flex_row()
            .w(relative(1.))
            .h(relative(1.))
            .bg(t.bg)
            .text_color(t.text)
            .text_size(px(theme::TEXT_UI))
            .child(rail)
            .child(main)
            .when_some(pill, |d, p| {
                d.child(div().absolute().bottom(px(18.)).left(px(0.)).right(px(0.)).flex().justify_center().child(p))
            })
            .when_some(note, |d, n| {
                d.child(
                    div()
                        .absolute()
                        .top(px(8.))
                        .left(px(0.))
                        .right(px(0.))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .max_w(px(560.))
                                .px(px(14.))
                                .py(px(6.))
                                .rounded(px(theme::RADIUS_PILL))
                                .bg(t.bg2)
                                .border_1()
                                .border_color(t.border_strong)
                                .text_size(px(theme::TEXT_TAG))
                                .text_color(t.text_dim)
                                .line_clamp(2)
                                .text_ellipsis()
                                .child(n),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::player_bar_visible;

    /// Live: the whole Linux resolver chain — three CDP WebviewHosts in a
    /// ResolverPump, a worker thread resolving a movie through Cinejoy → Movy →
    /// NEPU, the pump drained on this thread like the shell's 30 ms tick — must
    /// end in a playable stream URL (not a failure list). Ignored normally: it
    /// launches a real browser and hits the network.
    #[test]
    #[ignore = "live: launches the CDP resolver hosts and resolves a NEPU movie"]
    fn live_resolver_resolve_movie_over_cdp() {
        use crate::resolver_host::{HostId, IpcInbox, ResolveOutcome, ResolverPump, ResolverService};
        use crate::webview::{WebviewHost, WebviewOpts};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let mk = |init: &str| -> (std::rc::Rc<WebviewHost>, IpcInbox) {
            let inbox = IpcInbox::new();
            let opts = WebviewOpts {
                init_script: Some(init.to_string()),
                ipc: Some(Box::new(inbox.handler())),
                ..Default::default()
            };
            let host = WebviewHost::build_offscreen("about:blank", opts).expect("build_offscreen");
            (std::rc::Rc::new(host), inbox)
        };
        let (nepu_h, nepu_i) = mk(galahub_core::nepu::INIT_JS);
        let (anime_h, anime_i) = mk(galahub_core::nepu::INIT_JS);
        let (seed_h, seed_i) = mk(galahub_core::movy::INIT_JS);
        let (lane_h, lane_i) = mk(galahub_core::movy::INIT_JS);
        let pump = ResolverPump::new(nepu_h, anime_h, seed_h, lane_h, nepu_i, anime_i, seed_i, lane_i);
        let nepu = pump.bridge(HostId::Nepu);
        let movy_seed = pump.bridge(HostId::MovySeed);
        let movy_lane = pump.bridge(HostId::MovyLane);

        let done = Arc::new(AtomicBool::new(false));
        let result: Arc<Mutex<Option<ResolveOutcome>>> = Arc::new(Mutex::new(None));
        let (d, r) = (done.clone(), result.clone());
        std::thread::spawn(move || {
            let mut svc = ResolverService::default();
            svc.nepu_host = Some(Box::new(nepu));
            svc.movy_seed_host = Some(Box::new(movy_seed));
            svc.movy_lane_host = Some(Box::new(movy_lane));
            let out = svc.resolve_movie("Obsession", None);
            *r.lock().unwrap() = Some(out);
            d.store(true, Ordering::SeqCst);
        });

        let start = Instant::now();
        while !done.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(150) {
            pump.drain();
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = result
            .lock()
            .unwrap()
            .take()
            .expect("resolve did not finish within 150 s");
        eprintln!("[live-resolver] outcome: {out:?}");
        match out {
            ResolveOutcome::Playable { url, source, quality, resolved_from, .. } => {
                assert!(!url.is_empty(), "empty playable url");
                eprintln!("[live-resolver] PLAYABLE from={resolved_from} source={source:?} quality={quality:?} url={url}");
            }
            ResolveOutcome::Failed { attempts } => panic!("resolve failed: {attempts:?}"),
        }
    }

    /// Live: the Rust NEPU search parse over the Linux CDP host — navigate to the
    /// canonical `/search/<query>` URL, read the page HTML, parse the cards. The
    /// same host/pump the catalog uses. Ignored normally (launches a browser).
    #[test]
    #[ignore = "live: launches the CDP resolver host and searches NEPU"]
    fn live_nepu_search_over_cdp() {
        use crate::resolver_host::{HostId, IpcInbox, ResolverPump, ResolverService};
        use crate::webview::{WebviewHost, WebviewOpts};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let mk = |init: &str| -> (std::rc::Rc<WebviewHost>, IpcInbox) {
            let inbox = IpcInbox::new();
            let opts = WebviewOpts {
                init_script: Some(init.to_string()),
                ipc: Some(Box::new(inbox.handler())),
                ..Default::default()
            };
            let host = WebviewHost::build_offscreen("about:blank", opts).expect("build_offscreen");
            (std::rc::Rc::new(host), inbox)
        };
        let (nepu_h, nepu_i) = mk(galahub_core::nepu::INIT_JS);
        let (anime_h, anime_i) = mk(galahub_core::nepu::INIT_JS);
        let (seed_h, seed_i) = mk(galahub_core::movy::INIT_JS);
        let (lane_h, lane_i) = mk(galahub_core::movy::INIT_JS);
        let pump = ResolverPump::new(nepu_h, anime_h, seed_h, lane_h, nepu_i, anime_i, seed_i, lane_i);
        let nepu = pump.bridge(HostId::Nepu);

        let done = Arc::new(AtomicBool::new(false));
        let result: Arc<Mutex<Option<Result<galahub_core::nepu::NepuPage, String>>>> =
            Arc::new(Mutex::new(None));
        let (d, r) = (done.clone(), result.clone());
        std::thread::spawn(move || {
            let mut svc = ResolverService::default();
            svc.nepu_host = Some(Box::new(nepu));
            let out = svc.nepu_search("dune", galahub_core::nepu::DEFAULT_DOMAIN);
            *r.lock().unwrap() = Some(out);
            d.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        while !done.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(120) {
            pump.drain();
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = result
            .lock()
            .unwrap()
            .take()
            .expect("search did not finish within 120 s");
        match out {
            Ok(page) => {
                eprintln!(
                    "[live-search] ok: kind={} items={} title={:?}",
                    page.kind,
                    page.items.len(),
                    page.title
                );
                for it in page.items.iter().take(5) {
                    eprintln!(
                        "[live-search]   {:?} ({}) {} [{}]",
                        it.title, it.year, it.href, it.quality
                    );
                }
                assert!(!page.items.is_empty(), "search returned no items");
            }
            Err(e) => panic!("live search failed: {e}"),
        }
    }

    #[test]
    fn probe_flag_parses_seconds_and_defaults() {
        let v = |a: &[&str]| -> Option<u64> {
            probe_secs_from_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(v(&["galahub-gpui"]), None);
        assert_eq!(v(&["galahub-gpui", "--probe"]), Some(5));
        assert_eq!(v(&["galahub-gpui", "--probe", "2"]), Some(2));
        assert_eq!(v(&["galahub-gpui", "--probe=3"]), Some(3));
        assert_eq!(v(&["galahub-gpui", "--probe", "abc"]), Some(5));
        assert_eq!(v(&["galahub-gpui", "--probe", "0"]), Some(1));
        assert_eq!(v(&["galahub-gpui", "--probe", "9999"]), Some(600));
    }

    #[test]
    fn video_rect_constants_mirror_the_theme() {
        assert_eq!(mpv_window::RAIL_W, theme::RAIL_W);
        assert_eq!(mpv_window::TOP_STRIP_H, 54.0);
        assert_eq!(mpv_window::BAR_RESERVE_H, 72.0);
    }

    #[test]
    fn rail_matches_locked_destinations() {
        let ids: Vec<&str> = NAV.iter().map(|n| n.id).collect();
        assert_eq!(
            ids,
            ["home", "calendar", "library", "movies", "anime", "downloads", "settings"]
        );
        // Owner dropped the Live TV tab, the standalone TV tab and (wave 2b) the
        // standalone Sources tab (now folded under Settings).
        assert!(!ids.iter().any(|i| *i == "live" || *i == "livetv"));
        assert!(!ids.iter().any(|i| *i == "tv"));
        assert!(!ids.iter().any(|i| *i == "sources"));
        assert!(NAV.iter().all(|n| !n.icon.is_empty()));
        assert_eq!(NAV.len(), 7);
    }

    #[test]
    fn page_tag_is_upper_root_slash_tab() {
        assert_eq!(page_tag("home"), "GALA HUB / HOME");
        assert_eq!(page_tag("movies"), "GALA HUB / MOVIES");
        assert_eq!(page_tag("downloads"), "GALA HUB / DOWNLOADS");
        assert_eq!(page_tag("nope"), "GALA HUB");
    }

    #[test]
    fn idle_app_never_shows_player_pill() {
        // Default state: nothing playing -> hidden regardless of idle time.
        assert!(!player_bar_visible(false, 0.0));
        assert!(!player_bar_visible(false, 0.5));
    }

    #[test]
    fn discover_page_defaults_to_movie_chip_and_recently_added() {
        // H2: no "All" chip — the page opens on Movie, sorted newest first.
        assert_eq!(discover::CHIPS[0], DiscoverChip::Movie);
        assert_eq!(discover::SORTS[0], Sort::RecentlyAdded);
        assert_eq!(discover::SOURCES[0].0, "nepu");
        assert_eq!(discover::SOURCES_PANE_W, 240.0);
        assert_eq!(discover::WALL_COLS, 5);
    }

    #[test]
    fn library_page_starts_on_the_all_chip_with_empty_search() {
        // The page opens on Library, All chip, no search text: the state the
        // H3 concept shows before any filtering.
        assert_eq!(Chip::All.label(), "All");
        assert_eq!(CHIPS[0], Chip::All);
        assert_eq!(POSTER_COLS, 5);
    }

    #[test]
    fn library_poster_searchable_keeps_titles_and_drops_junk() {
        // A real title is worth a TMDB lookup; junk filenames/URLs are not (they
        // keep the honest "no poster yet" tile).
        assert!(library_poster_searchable("Solaris Drift (2023)"));
        assert!(library_poster_searchable("The Matrix"));
        assert!(!library_poster_searchable(""));
        assert!(!library_poster_searchable("   "));
        assert!(!library_poster_searchable("Master"));
        assert!(!library_poster_searchable(
            "https://cdn.example/x/master.m3u8"
        ));
        // A 32-hex stem resolves to "Untitled file" -> not searchable.
        assert!(!library_poster_searchable(
            "0123456789abcdef0123456789abcdef"
        ));
    }

    #[test]
    fn tv_anime_and_calendar_pages_open_on_their_first_chip() {
        // I1: TV opens on Series; I2: Anime opens on All; I6: Calendar on All.
        assert_eq!(browse::TV_CHIPS[0], TvChip::Series);
        assert_eq!(browse::ANIME_CHIPS[0], AnimeChip::All);
        assert_eq!(releases::CAL_CHIPS[0], CalendarChip::All);
        // Sort control is the honest Discover one (no fake "Popular"/"Trending").
        assert_eq!(discover::SORTS[0], Sort::RecentlyAdded);
        assert!(!discover::SORTS.iter().any(|s| s.label().contains("Popular")));
        assert!(!discover::SORTS.iter().any(|s| s.label().contains("Trending")));
    }

    #[test]
    fn settings_page_opens_on_quality_first_until_writes_land() {
        // I5: nothing stored yet -> documented defaults; writes are gated (U7).
        let a = settings::arbitration(&BTreeMap::new());
        assert_eq!(a.priority, settings::SourcePriority::QualityFirst);
        assert!(!a.priority_stored);
        assert!(settings::WRITES_DISABLED_NOTE.contains("GALAHUB_ALLOW_WRITES=1"));
        assert!(settings::GATE_OFF_LINE.contains("read-only"));
        assert!(NAV.iter().any(|n| n.id == "settings"));
    }

    #[test]
    fn favourite_note_is_honest_about_every_outcome() {
        use std::path::PathBuf;
        let ok = writes::ToggleReceipt {
            backup: Some(PathBuf::from("hub.db.bak-20261223-100000")),
            changed: true,
            found: true,
        };
        let n = favourite_note("Dune", true, &ok);
        assert!(n.contains("added to favourites"), "{n}");
        assert!(n.contains("hub.db.bak-20261223-100000"), "{n}");
        let n = favourite_note("Dune", false, &ok);
        assert!(n.contains("removed from favourites"), "{n}");
        let same = writes::ToggleReceipt { backup: None, changed: false, found: true };
        let n = favourite_note("Dune", true, &same);
        assert!(n.contains("already on") && n.contains("nothing was written"), "{n}");
        let missing = writes::ToggleReceipt { backup: None, changed: false, found: false };
        let n = favourite_note("Dune", true, &missing);
        assert!(n.contains("no matching library_items row"), "{n}");
    }

    #[test]
    fn watchlist_note_is_honest_about_every_outcome() {
        use std::path::PathBuf;
        let tracked = writes::WatchlistReceipt {
            backup: Some(PathBuf::from("hub.db.bak-20261223-100001")),
            changed: true,
            on_list: true,
        };
        let n = watchlist_note("Dune Part Two", &tracked);
        assert!(n.starts_with("Tracked “Dune Part Two”"), "{n}");
        assert!(n.contains("hub.db.bak-20261223-100001"), "{n}");
        let untracked = writes::WatchlistReceipt {
            backup: Some(PathBuf::from("hub.db.bak-20261223-100002")),
            changed: true,
            on_list: false,
        };
        let n = watchlist_note("Dune Part Two", &untracked);
        assert!(n.contains("Untracked") && n.contains("watched = 0"), "{n}");
        let same_on = writes::WatchlistReceipt { backup: None, changed: false, on_list: true };
        assert!(watchlist_note("X", &same_on).contains("already tracked"));
        let same_off = writes::WatchlistReceipt { backup: None, changed: false, on_list: false };
        assert!(watchlist_note("X", &same_off).contains("was not tracked"));
    }

    // ── W2-D: resolver note formatting + route mapping (pure) ───────────────

    #[test]
    fn resolving_note_names_query_and_the_three_sources() {
        let n = resolving_note("Dune");
        assert!(n.contains("Dune"), "{n}");
        assert!(n.contains("Cinejoy") && n.contains("Movy") && n.contains("NEPU"), "{n}");
    }

    #[test]
    fn resolve_route_maps_movie_and_episode() {
        assert_eq!(resolve_route(None), "movie");
        assert_eq!(resolve_route(Some((2, 5))), "S02E05");
        assert_eq!(resolve_route(Some((10, 1))), "S10E01");
    }

    #[test]
    fn playable_note_reports_source_quality_and_headers_honesty() {
        let n = playable_note(
            "Dune",
            &arbitration::SourceKind::Cinejoy,
            arbitration::Quality::Hd1080,
            "cinejoy/light",
            "Referer: https://x/",
        );
        assert!(n.contains("Dune"), "{n}");
        assert!(n.contains("cinejoy"), "{n}");
        assert!(n.contains("1080p"), "{n}");
        assert!(n.contains("cinejoy/light"), "{n}");
        assert!(n.contains("forwarded to mpv"), "{n}");

        let none = playable_note(
            "Dune",
            &arbitration::SourceKind::Nepu,
            arbitration::Quality::Uhd2160,
            "nepu/nepu-resolver",
            "",
        );
        assert!(none.contains("no source headers needed"), "{none}");
    }

    #[test]
    fn failed_note_lists_every_attempt_in_order() {
        let attempts = vec![
            ("cinejoy".to_string(), "cinejoy: HTTP 502".to_string()),
            ("movy".to_string(), "movy: a numeric tmdb id is required".to_string()),
            ("nepu".to_string(), "nepu: cf challenge".to_string()),
        ];
        let n = failed_note("Dune", &attempts);
        assert!(n.starts_with("Resolve “Dune” failed —"), "{n}");
        let ci = n.find("cinejoy").unwrap();
        let mi = n.find("movy").unwrap();
        let ni = n.find("nepu").unwrap();
        assert!(ci < mi && mi < ni, "attempt order preserved: {n}");

        let empty = failed_note("Dune", &[]);
        assert!(empty.contains("no source returned a candidate"), "{empty}");
    }

    #[test]
    fn is_direct_target_routes_urls_and_existing_files_only() {
        assert!(is_direct_target("https://cdn/x.m3u8", false));
        assert!(is_direct_target("C:/media/x.mkv", true));
        // A non-existent local path, an empty path, or a bare id must resolve.
        assert!(!is_direct_target("C:/media/x.mkv", false));
        assert!(!is_direct_target("", false));
        assert!(!is_direct_target("tt0111161", false));
        assert!(!is_direct_target("nepu:abc", false));
    }

    #[test]
    fn date_in_month_filters_year_month_and_keeps_undated_rows() {
        // L5: the calendar list is scoped to the selected month.
        assert!(date_in_month("2026-12-15", 2026, 12));
        assert!(!date_in_month("2026-11-03", 2026, 12));
        assert!(!date_in_month("2014-11-07", 2026, 12));
        assert!(!date_in_month("2026-12-15", 2027, 12));
        // A blank/malformed (TBA) date belongs to no month and stays visible.
        assert!(date_in_month("", 2026, 12));
        assert!(date_in_month("not a date", 2026, 12));
    }

    #[test]
    fn new_display_title_helpers_are_reachable_from_the_shell() {
        // The cards/spotlight route every title through `titles::display_title`.
        assert_eq!(titles::display_title("X — Full HD · Full HD"), "X");
        assert_eq!(titles::display_title("1234567890abcdef1234567890abcdef.mp4"), titles::UNTITLED_FILE);
    }

    // ── Wave 2b: NEPU domain override + catalog-filter plumbing ────────────

    #[test]
    fn apply_nepu_domain_rewrites_only_the_default_host() {
        // No override -> untouched.
        assert_eq!(
            apply_nepu_domain("https://nepu.us/movies?filter=[]", None),
            "https://nepu.us/movies?filter=[]"
        );
        // An override swaps the host, keeping the path + query.
        assert_eq!(
            apply_nepu_domain("https://nepu.us/movies?filter=%5B%5D&page=2", Some("nepu.to")),
            "https://nepu.to/movies?filter=%5B%5D&page=2"
        );
        // Whitespace around the override is trimmed; a blank override is a no-op.
        assert_eq!(
            apply_nepu_domain("https://nepu.us/anime", Some("  nepu.to  ")),
            "https://nepu.to/anime"
        );
        assert_eq!(
            apply_nepu_domain("https://nepu.us/anime", Some("   ")),
            "https://nepu.us/anime"
        );
        // A non-nepu host is never rewritten.
        assert_eq!(
            apply_nepu_domain("https://movy.sc/x", Some("nepu.to")),
            "https://movy.sc/x"
        );
    }

    #[test]
    fn source_default_domains_cover_the_autofetch_sources() {
        assert_eq!(source_default_domain("nepu"), "nepu.us");
        assert_eq!(source_default_domain("movy"), "movy.sc");
        assert_eq!(source_default_domain("cinejoy"), "cinejoy.pk");
        assert_eq!(source_default_domain("iptv"), "");
        assert_eq!(source_default_domain("archive"), "");
    }

    fn up(title: &str, date: &str) -> UpcomingItem {
        UpcomingItem {
            tmdb_id: title.len() as i64,
            kind: "movie".into(),
            title: title.into(),
            release_date: date.into(),
            poster_path: None,
            overview: String::new(),
        }
    }

    #[test]
    fn group_release_media_splits_and_sorts_like_the_reference() {
        // today = 2026-12-20, cutoff = 60 days earlier = 2026-10-21.
        let items = vec![
            up("Old", "2026-01-01"),        // before the window -> dropped
            up("RecentLate", "2026-12-19"), // released, newest first
            up("RecentEarly", "2026-11-01"),
            up("UpcomingLate", "2027-03-01"),
            up("UpcomingSoon", "2026-12-25"),
            up("TBA b", ""),
            up("TBA a", ""),
        ];
        let g = group_release_media(items, "2026-12-20", "2026-10-21");
        assert_eq!(
            g.released.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            vec!["RecentLate", "RecentEarly"]
        );
        assert_eq!(
            g.upcoming.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            vec!["UpcomingSoon", "UpcomingLate"]
        );
        assert_eq!(
            g.tba.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            vec!["TBA a", "TBA b"]
        );
    }

    #[test]
    fn discover_and_hub_tab_labels_match_the_reference() {
        assert_eq!(
            DiscoverTab::ALL.map(|t| t.label()),
            ["NEPU", "TWITCH", "IPTV", "HUB"]
        );
        assert_eq!(HubTab::ALL.map(|t| t.label()), ["STATS", "RELEASES"]);
        assert_eq!(ReleaseKind::Movie.as_str(), "movie");
        assert_eq!(ReleaseKind::Tv.as_str(), "tv");
    }

    // ── no-TMDB NEPU enrichment (scripted page host; never the network) ──

    /// A scripted [`crate::resolver_host::PageHost`]: replays queued eval results
    /// in order (a ready poll, a page HTML, a browse JSON, ...). Reused shape from
    /// the resolver_host tests, kept local so the shell's enrichment core is
    /// exercised offline.
    struct FakeHost {
        replies: std::collections::VecDeque<Result<String, String>>,
    }
    impl FakeHost {
        fn new(replies: Vec<Result<String, String>>) -> Self {
            Self { replies: replies.into() }
        }
    }
    impl crate::resolver_host::PageHost for FakeHost {
        fn navigate(&mut self, _url: &str) -> Result<(), String> {
            Ok(())
        }
        fn eval(&mut self, _js: &str, _timeout: Duration) -> Result<String, String> {
            self.replies.pop_front().unwrap_or(Ok("null".to_string()))
        }
        fn title(&mut self) -> Result<String, String> {
            Ok(String::new())
        }
    }

    fn ready_reply() -> Result<String, String> {
        Ok(r#"{"ready":true,"blocked":false,"kind":"","title":"","href":""}"#.to_string())
    }

    #[test]
    fn nepu_enrich_keeps_matches_drops_unresolved_and_flags_owned() {
        use galahub_core::recommender::{ModelPick, NepuPlan};

        // Search "Alpha" -> one card that genuinely matches; its detail page
        // exposes stream id 9. Search "Ghost" -> only an unrelated card (no match).
        let alpha_html = r#"<div class="list-movie"><a class="list-media" href="/movie/a">A</a><div class="list-caption"><a class="list-title" href="/movie/a">Alpha</a><div class="list-year">2020</div></div></div>"#;
        let ghost_html = r#"<div class="list-movie"><a class="list-media" href="/movie/b">B</a><div class="list-caption"><a class="list-title" href="/movie/b">Beta</a></div></div>"#;
        let detail = serde_json::json!({
            "ok": true, "kind": "detail", "blocked": false,
            "streams": [{"stream_id": "9", "label": "Full HD"}],
            "items": [], "seasons": []
        })
        .to_string();
        let host = FakeHost::new(vec![
            // Alpha: search (ready + matching card), then detail (ready + streams).
            ready_reply(),
            Ok(serde_json::to_string(alpha_html).unwrap()),
            ready_reply(),
            Ok(detail),
            // Owned Film: search returns an unrelated card (no match) -> owned kept.
            ready_reply(),
            Ok(serde_json::to_string(ghost_html).unwrap()),
            // Ghost: search returns an unrelated card (no match) -> dropped.
            ready_reply(),
            Ok(serde_json::to_string(ghost_html).unwrap()),
        ]);
        let mut svc = ResolverService::default();
        svc.nepu_host = Some(Box::new(host));

        let plan = NepuPlan {
            picks: vec![
                ModelPick { title: "Alpha".into(), reason: "r1".into(), source: "tmdb".into() },
                // Owned title with no NEPU hit: kept as a library pick.
                ModelPick { title: "Owned Film".into(), reason: "r2".into(), source: "library".into() },
                // Neither owned nor on NEPU: dropped honestly.
                ModelPick { title: "Ghost".into(), reason: "r3".into(), source: "tmdb".into() },
            ],
            library: vec!["Owned Film".to_string()],
            model_used: "test".to_string(),
        };
        let report = nepu_enrich_picks_core(&mut svc, &plan, None);
        assert_eq!(report.total, 3);
        // Alpha (taste) + Owned Film (library) survive.
        assert_eq!(report.rows.len(), 2);
        let alpha = report.rows.iter().find(|r| r.title == "Alpha").unwrap();
        assert_eq!(alpha.source, "taste");
        assert_eq!(alpha.play_url.as_deref(), Some("https://nepu.us/movie/a"));
        assert_eq!(alpha.play_stream_id.as_deref(), Some("9"));
        let owned = report.rows.iter().find(|r| r.title == "Owned Film").unwrap();
        assert_eq!(owned.source, "library");
        assert!(owned.play_url.is_none(), "an owned pick has no NEPU target");
        // Ghost was dropped (not owned, not on NEPU).
        assert_eq!(report.dropped, vec!["Ghost".to_string()]);
    }
}
