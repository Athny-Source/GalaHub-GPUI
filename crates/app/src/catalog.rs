//! `catalog` — the NEPU catalog browse view-model for the TV, Anime and Movies
//! (Discover) tabs.
//!
//! The TV / Anime / Discover tabs used to be a filter over the user's *local*
//! library rows only, which made them dead ends when the library held no
//! TV/anime/movies. This module models a second mode for those tabs: browse the
//! live NEPU catalog (`/shows`, `/anime`, `/movies`) through the same off-screen
//! WebView2 resolver host the movie resolver uses, and render the returned
//! `div.list-movie` cards as poster-wall tiles — with real "Load more" paging
//! driven by the `next_page` link NEPU publishes on each listing page.
//!
//! Everything here is pure: it turns a real [`NepuPage`] into display cards,
//! folds paged results (deduping by card href), and reports honest status
//! strings. The network browse and the poster downloads live in the shell (they
//! are `!Send`-host / background work, not view-model logic).

use std::collections::HashSet;

use galahub_core::nepu::{NepuItem, NepuPage};

use crate::titles;

/// Which tab a catalog browse targets. `Tv` browses NEPU `/shows` (series);
/// `Anime` browses NEPU `/anime`; `Movie` browses NEPU `/movies` (the Discover
/// tab's catalog mode).
#[allow(dead_code)] // Tv/Movie slots retired in wave 2b (Discover uses its own filtered slot)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogTab {
    Tv,
    Anime,
    Movie,
}

impl CatalogTab {
    /// The NEPU section listing URL for this tab (the canonical sidebar URLs).
    pub fn base_url(self) -> &'static str {
        match self {
            CatalogTab::Tv => "https://nepu.us/shows",
            CatalogTab::Anime => "https://nepu.us/anime",
            CatalogTab::Movie => "https://nepu.us/movies",
        }
    }

    /// The tab label ("TV" / "Anime" / "Movies").
    pub fn label(self) -> &'static str {
        match self {
            CatalogTab::Tv => "TV",
            CatalogTab::Anime => "Anime",
            CatalogTab::Movie => "Movies",
        }
    }

    /// Human label for the "Load catalog" affordance.
    pub fn browse_label(self) -> &'static str {
        match self {
            CatalogTab::Tv => "Browse NEPU shows",
            CatalogTab::Anime => "Browse NEPU anime",
            CatalogTab::Movie => "Browse NEPU movies",
        }
    }

    /// Wall column count for this tab's catalog grid.
    pub fn cols(self) -> usize {
        match self {
            CatalogTab::Tv => crate::browse::TV_COLS,
            CatalogTab::Anime => crate::browse::ANIME_COLS,
            CatalogTab::Movie => crate::browse::MOVIE_COLS,
        }
    }
}

/// One loaded catalog page: the accumulated (deduped) cards, the NEPU URL of
/// the *next* page (empty when the site published none) and whether a
/// "Load more" fetch is currently in flight.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CatalogPage {
    pub cards: Vec<CatalogCard>,
    /// Absolute NEPU next-page URL (`…&page=N`), or empty when there is none.
    pub next_page: String,
    /// A "Load more" page fetch is in flight (disables the button).
    pub appending: bool,
    /// Monotonic request id of the browse that produced this page. Used by the
    /// shell to drop a stale response that would otherwise clobber a newer one.
    pub req: u64,
}

/// The state of one tab's NEPU catalog browse. `Idle` is the honest "not
/// loaded yet" state; the tab shows the library rows until a browse is run.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CatalogState {
    #[default]
    Idle,
    /// A browse is in flight against the off-screen NEPU host (`req` is the
    /// request id, so a late-arriving older response can be discarded).
    Loading { req: u64 },
    /// A browse returned real cards (empty = the site returned no rows).
    Loaded(CatalogPage),
    /// The browse failed with the site's real error (challenge / timeout / …).
    Error(String),
}

impl CatalogState {
    /// The request id the state belongs to (0 for Idle/Error).
    pub fn req(&self) -> u64 {
        match self {
            CatalogState::Loading { req } => *req,
            CatalogState::Loaded(p) => p.req,
            _ => 0,
        }
    }
}

/// One displayable catalog card, derived from a real [`NepuItem`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CatalogCard {
    /// Absolute NEPU href (`https://nepu.us/movie/<slug>` or `/show/<slug>`).
    pub href: String,
    pub title: String,
    pub year: String,
    pub quality: String,
    pub rating: String,
    /// A TMDB poster URL once known (empty until the background fill resolves
    /// it) — the shell renders it through the on-disk art store.
    pub poster_url: String,
}

/// Build display cards from a browsed NEPU page: real content rows only — a
/// card needs a non-empty href and a usable display title (a bare hash/stream
/// label is dropped, never shown as a fake title).
pub fn cards(page: &NepuPage) -> Vec<CatalogCard> {
    page.items.iter().filter_map(card_from_item).collect()
}

fn card_from_item(it: &NepuItem) -> Option<CatalogCard> {
    let href = it.href.trim();
    if href.is_empty() {
        return None;
    }
    let title = titles::display_title(&it.title);
    if title.trim().is_empty()
        || title == titles::UNTITLED
        || title == titles::UNTITLED_FILE
        || title == titles::VIDEO_STREAM
    {
        return None;
    }
    Some(CatalogCard {
        href: href.to_string(),
        title,
        year: it.year.trim().to_string(),
        quality: it.quality.trim().to_string(),
        rating: it.rating.trim().to_string(),
        poster_url: it.poster_url.trim().to_string(),
    })
}

/// Fold a fresh *first-page* browse (`req` = its request id) into a
/// [`CatalogPage`]. Used by the initial load and by "Reload catalog".
pub fn page_from(page: &NepuPage, req: u64) -> CatalogPage {
    CatalogPage {
        cards: cards(page),
        next_page: page.next_page.trim().to_string(),
        appending: false,
        req,
    }
}

/// True when the catalog has a further page NEPU offered (a "Load more"
/// affordance should be shown).
pub fn has_more(p: &CatalogPage) -> bool {
    !p.next_page.is_empty()
}

/// Mark a "Load more" fetch in flight (disables the button). No-op when there
/// is no next page, so a stray click cannot flip into a bogus loading state.
pub fn begin_append(p: &CatalogPage) -> CatalogPage {
    let mut next = p.clone();
    next.appending = has_more(&next);
    next
}

/// Append the rows of a fetched *next* page to an existing page, deduping by
/// card href/id (a row already present is skipped). Returns the new page and
/// the number of rows actually added. `next_page` advances to the fetched
/// page's own next link so paging keeps walking; `appending` clears; the
/// request id is preserved from `existing` (the append belongs to the same
/// browse).
pub fn append_page(existing: &CatalogPage, page: &NepuPage) -> (CatalogPage, usize) {
    let mut seen: HashSet<String> = existing.cards.iter().map(|c| c.href.clone()).collect();
    let mut out = existing.cards.clone();
    let mut added = 0usize;
    for c in cards(page) {
        if seen.insert(c.href.clone()) {
            out.push(c);
            added += 1;
        }
    }
    (
        CatalogPage {
            cards: out,
            next_page: page.next_page.trim().to_string(),
            appending: false,
            req: existing.req,
        },
        added,
    )
}

/// After a failed "Load more": keep the accumulated cards, clear `appending`
/// and keep `next_page` so the user can retry the same page. Returns the
/// (unchanged-cards) page.
pub fn append_failed(existing: &CatalogPage) -> CatalogPage {
    let mut p = existing.clone();
    p.appending = false;
    p
}

/// The corner pill for a catalog card: the real quality badge when the site
/// published one, else the real rating, else a plain `NEPU` tag. Never a
/// fabricated quality.
pub fn card_pill(c: &CatalogCard) -> String {
    if !c.quality.is_empty() {
        return c.quality.clone();
    }
    if !c.rating.is_empty() {
        return format!("★ {}", c.rating);
    }
    "NEPU".to_string()
}

/// A short honest sub-line for a tab heading.
pub fn status_line(state: &CatalogState, tab: CatalogTab) -> String {
    status_line_for(state, tab.label(), tab.base_url(), tab.browse_label())
}

/// The tab-agnostic form of [`status_line`], for a catalog whose target is a
/// [`crate::catalog_filters::CatalogSelection`] (the Discover hub's Series /
/// Cartoons / 4K / 3D tabs, whose section is not one of the three fixed
/// [`CatalogTab`]s). `label` is the display name, `base_url` the section URL the
/// rows came from, `browse_label` the "browse the catalog" affordance label.
pub fn status_line_for(
    state: &CatalogState,
    label: &str,
    base_url: &str,
    browse_label: &str,
) -> String {
    match state {
        CatalogState::Idle => format!(
            "Library view · press “{browse_label}” to browse the live NEPU {label} catalog."
        ),
        CatalogState::Loading { .. } => format!("Loading NEPU {label} catalog…"),
        CatalogState::Loaded(p) if p.appending => format!(
            "{} NEPU catalog row{} · loading more from {}…",
            p.cards.len(),
            if p.cards.len() == 1 { "" } else { "s" },
            short_source(base_url),
        ),
        CatalogState::Loaded(p) => {
            let more = if has_more(p) { " · more available" } else { "" };
            format!(
                "{} NEPU catalog row{} · live from {}{more}",
                p.cards.len(),
                if p.cards.len() == 1 { "" } else { "s" },
                short_source(base_url),
            )
        }
        CatalogState::Error(e) => format!("NEPU catalog failed — {e}"),
    }
}

/// A compact, human-readable source for status lines: the host + path with
/// the scheme and the (often percent-encoded JSON) filter query dropped —
/// `https://nepu.us/movies?filter=%7B…%7D` → `nepu.us/movies`.
pub fn short_source(url: &str) -> String {
    let u = url.trim();
    let no_scheme = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
        .unwrap_or(u);
    let no_query = no_scheme.split(['?', '#']).next().unwrap_or(no_scheme);
    let out = no_query.trim_end_matches('/');
    if out.is_empty() { u.to_string() } else { out.to_string() }
}

/// The feature-hero candidates for a catalog (the Anime page): the first `max`
/// real cards in catalog order. A card with no usable title is skipped so the
/// hero never headlines a blank tile — nothing is fabricated.
pub fn feature_slides(cards: &[CatalogCard], max: usize) -> Vec<CatalogCard> {
    cards
        .iter()
        .filter(|c| !c.title.trim().is_empty())
        .take(max)
        .cloned()
        .collect()
}

/// Which feature slide a monotonically increasing `tick` selects (wraps; 0 for
/// an empty list). Pure so the Anime hero rotation is unit-tested.
pub fn feature_slide(len: usize, tick: u64) -> usize {
    if len == 0 {
        0
    } else {
        (tick as usize) % len
    }
}

/// One-line label describing the active view mode for the toggle.
#[allow(dead_code)] // retired with the Discover/Discover toggle in wave 2b
pub fn view_note(mode: CatalogView, tab: CatalogTab) -> String {
    match mode {
        CatalogView::Library => format!("{} library rows", tab.label()),
        CatalogView::Catalog => format!("NEPU {} catalog", tab.label()),
    }
}

/// Which of the two views a TV/Anime/Discover tab is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogView {
    /// The scoped local `library_items` rows (the previous behaviour).
    Library,
    /// The live NEPU catalog browse.
    Catalog,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(href: &str, title: &str, year: &str, quality: &str, rating: &str) -> NepuItem {
        NepuItem {
            href: href.into(),
            title: title.into(),
            year: year.into(),
            poster_url: String::new(),
            rating: rating.into(),
            quality: quality.into(),
        }
    }

    fn page(items: Vec<NepuItem>) -> NepuPage {
        NepuPage { items, ..Default::default() }
    }

    fn page_next(items: Vec<NepuItem>, next: &str) -> NepuPage {
        NepuPage { items, next_page: next.into(), ..Default::default() }
    }

    #[test]
    fn tab_urls_are_the_canonical_sidebar_sections() {
        assert_eq!(CatalogTab::Tv.base_url(), "https://nepu.us/shows");
        assert_eq!(CatalogTab::Anime.base_url(), "https://nepu.us/anime");
        assert_eq!(CatalogTab::Movie.base_url(), "https://nepu.us/movies");
        assert_eq!(CatalogTab::Tv.label(), "TV");
        assert_eq!(CatalogTab::Anime.label(), "Anime");
        assert_eq!(CatalogTab::Movie.label(), "Movies");
    }

    #[test]
    fn cards_keep_real_rows_and_drop_junk() {
        let p = page(vec![
            item("https://nepu.us/show/severance", "Severance", "2022", "Full HD", "8.4"),
            // Empty href -> dropped.
            item("", "Ghost", "", "", ""),
            // Junk hash title -> dropped.
            item("https://nepu.us/movie/x", "1e50ec986bf8a5d72a3107b664f4c313.mp4", "", "", ""),
        ]);
        let cards = cards(&p);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].href, "https://nepu.us/show/severance");
        assert_eq!(cards[0].title, "Severance");
        assert_eq!(cards[0].year, "2022");
        assert_eq!(cards[0].quality, "Full HD");
    }

    #[test]
    fn pills_prefer_quality_then_rating_then_plain_tag() {
        let q = CatalogCard { quality: "4K".into(), rating: "9.1".into(), ..Default::default() };
        assert_eq!(card_pill(&q), "4K");
        let r = CatalogCard { rating: "9.1".into(), ..Default::default() };
        assert_eq!(card_pill(&r), "★ 9.1");
        let none = CatalogCard::default();
        assert_eq!(card_pill(&none), "NEPU");
    }

    #[test]
    fn status_lines_are_honest_per_state() {
        let idle = status_line(&CatalogState::Idle, CatalogTab::Tv);
        assert!(idle.contains("Browse NEPU shows"), "{idle}");
        let loading = status_line(&CatalogState::Loading { req: 1 }, CatalogTab::Anime);
        assert!(loading.contains("Loading NEPU Anime catalog"), "{loading}");
        // The status line stays readable: no raw encoded-URL spew.
        assert!(!loading.contains("http"), "{loading}");
        let one = status_line(
            &CatalogState::Loaded(page_from(&page(vec![item("h", "T", "", "", "")]), 1)),
            CatalogTab::Tv,
        );
        assert!(one.contains("1 NEPU catalog row "), "{one}");
        let many = status_line(
            &CatalogState::Loaded(page_from(
                &page(vec![item("h", "T", "", "", ""), item("h2", "T2", "", "", "")]),
                1,
            )),
            CatalogTab::Tv,
        );
        assert!(many.contains("2 NEPU catalog rows"), "{many}");
        let err = status_line(&CatalogState::Error("cloudflare-challenge: page not ready".into()), CatalogTab::Tv);
        assert!(err.contains("cloudflare-challenge"), "{err}");
    }

    #[test]
    fn view_note_names_the_active_mode() {
        assert_eq!(view_note(CatalogView::Library, CatalogTab::Tv), "TV library rows");
        assert_eq!(view_note(CatalogView::Catalog, CatalogTab::Anime), "NEPU Anime catalog");
        assert_eq!(view_note(CatalogView::Catalog, CatalogTab::Movie), "NEPU Movies catalog");
    }

    // ---- next-page paging -------------------------------------------------

    #[test]
    fn page_from_keeps_next_page_and_req() {
        let p = page_from(
            &page_next(vec![item("https://nepu.us/movie/a", "A", "2024", "", "")], "https://nepu.us/movies?page=2"),
            7,
        );
        assert_eq!(p.cards.len(), 1);
        assert_eq!(p.next_page, "https://nepu.us/movies?page=2");
        assert!(!p.appending);
        assert_eq!(p.req, 7);
        assert!(has_more(&p));
    }

    #[test]
    fn page_from_without_next_has_no_more() {
        let p = page_from(&page(vec![item("a", "A", "", "", "")]), 1);
        assert_eq!(p.next_page, "");
        assert!(!has_more(&p));
    }

    #[test]
    fn begin_append_flips_only_when_there_is_more() {
        let with = page_from(
            &page_next(vec![item("a", "A", "", "", "")], "https://nepu.us/movies?page=2"),
            1,
        );
        let started = begin_append(&with);
        assert!(started.appending);
        assert!(has_more(&started));
        // No next page -> a stray click cannot enter a bogus loading state.
        let without = page_from(&page(vec![item("a", "A", "", "", "")]), 1);
        let noop = begin_append(&without);
        assert!(!noop.appending);
    }

    #[test]
    fn append_page_adds_new_rows_and_dedupes_by_href() {
        let first = page_from(
            &page_next(
                vec![
                    item("https://nepu.us/movie/a", "A", "2024", "", ""),
                    item("https://nepu.us/movie/b", "B", "2023", "", ""),
                ],
                "https://nepu.us/movies?page=2",
            ),
            3,
        );
        // Page 2 repeats A (dedupe) and adds C, with no further page.
        let second = page(vec![
            item("https://nepu.us/movie/a", "A dup", "2024", "", ""),
            item("https://nepu.us/movie/c", "C", "2022", "", ""),
        ]);
        let (merged, added) = append_page(&first, &second);
        assert_eq!(added, 1, "A was a duplicate; only C is new");
        assert_eq!(merged.cards.len(), 3);
        assert_eq!(
            merged.cards.iter().map(|c| c.href.as_str()).collect::<Vec<_>>(),
            vec![
                "https://nepu.us/movie/a",
                "https://nepu.us/movie/b",
                "https://nepu.us/movie/c"
            ]
        );
        // The duplicate kept the original title (A, not "A dup").
        assert_eq!(merged.cards[0].title, "A");
        // No next page on the fetched page -> paging ends.
        assert_eq!(merged.next_page, "");
        assert!(!merged.appending);
        assert_eq!(merged.req, 3, "append preserves the browse request id");
    }

    #[test]
    fn append_page_advances_the_next_page_link() {
        let first = page_from(
            &page_next(vec![item("a", "A", "", "", "")], "https://nepu.us/movies?page=2"),
            1,
        );
        let second = page_next(
            vec![item("https://nepu.us/movie/b", "B", "", "", "")],
            "https://nepu.us/movies?page=3",
        );
        let (merged, added) = append_page(&begin_append(&first), &second);
        assert_eq!(added, 1);
        assert!(has_more(&merged));
        assert_eq!(merged.next_page, "https://nepu.us/movies?page=3");
    }

    #[test]
    fn append_failed_keeps_cards_and_retryable_next_page() {
        let started = begin_append(&page_from(
            &page_next(vec![item("a", "A", "", "", "")], "https://nepu.us/movies?page=2"),
            9,
        ));
        assert!(started.appending);
        let failed = append_failed(&started);
        assert!(!failed.appending, "the in-flight flag clears");
        assert_eq!(failed.cards.len(), 1, "cards are kept");
        assert!(has_more(&failed), "the next page stays so the user can retry");
        assert_eq!(failed.req, 9);
    }

    #[test]
    fn status_line_reports_more_available_and_loading_more() {
        let with_more = CatalogState::Loaded(page_from(
            &page_next(vec![item("a", "A", "", "", "")], "https://nepu.us/movies?page=2"),
            1,
        ));
        let s = status_line(&with_more, CatalogTab::Movie);
        assert!(s.contains("more available"), "{s}");
        let loading_more = CatalogState::Loaded(begin_append(&page_from(
            &page_next(vec![item("a", "A", "", "", "")], "https://nepu.us/movies?page=2"),
            1,
        )));
        let s2 = status_line(&loading_more, CatalogTab::Movie);
        assert!(s2.contains("loading more"), "{s2}");
        let done = CatalogState::Loaded(page_from(&page(vec![item("a", "A", "", "", "")]), 1));
        let s3 = status_line(&done, CatalogTab::Movie);
        assert!(!s3.contains("more available") && !s3.contains("loading more"), "{s3}");
    }

    #[test]
    fn state_req_reports_the_request_id() {
        assert_eq!(CatalogState::Idle.req(), 0);
        assert_eq!(CatalogState::Loading { req: 5 }.req(), 5);
        assert_eq!(CatalogState::Error("x".into()).req(), 0);
        let loaded = CatalogState::Loaded(page_from(&page(vec![item("a", "A", "", "", "")]), 8));
        assert_eq!(loaded.req(), 8);
    }

    #[test]
    fn status_line_for_is_tab_agnostic() {
        let idle = status_line_for(&CatalogState::Idle, "Series", "https://nepu.us/shows", "Browse NEPU series");
        assert!(idle.contains("NEPU Series catalog"), "{idle}");
        let loaded = CatalogState::Loaded(page_from(
            &page_next(vec![item("a", "A", "", "", "")], "https://nepu.us/shows?page=2"),
            1,
        ));
        let s = status_line_for(&loaded, "Series", "https://nepu.us/shows?filter=[]", "Browse NEPU series");
        assert!(s.contains("live from nepu.us/shows"), "{s}");
        assert!(s.contains("more available"), "{s}");
        // The fixed-tab form delegates to it, so both agree.
        assert_eq!(status_line(&CatalogState::Loading { req: 1 }, CatalogTab::Anime), status_line_for(&CatalogState::Loading { req: 1 }, "Anime", "https://nepu.us/anime", "Browse NEPU anime"));
    }

    #[test]
    fn feature_slides_keep_real_titled_cards_in_order() {
        let cards = vec![
            CatalogCard { href: "a".into(), title: "Frieren".into(), ..Default::default() },
            CatalogCard { href: "b".into(), title: "   ".into(), ..Default::default() },
            CatalogCard { href: "c".into(), title: "Dandadan".into(), ..Default::default() },
            CatalogCard { href: "d".into(), title: "Solo Leveling".into(), ..Default::default() },
        ];
        let slides = feature_slides(&cards, 5);
        // The blank-titled card is skipped; order preserved; capped at max.
        assert_eq!(slides.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), vec!["Frieren", "Dandadan", "Solo Leveling"]);
        assert_eq!(feature_slides(&cards, 2).len(), 2);
        assert!(feature_slides(&[], 5).is_empty());
    }

    #[test]
    fn feature_slide_wraps_and_guards_empty() {
        assert_eq!(feature_slide(0, 7), 0);
        assert_eq!(feature_slide(3, 0), 0);
        assert_eq!(feature_slide(3, 2), 2);
        assert_eq!(feature_slide(3, 3), 0);
        assert_eq!(feature_slide(3, 10), 1);
    }
    #[test]
    fn short_source_strips_scheme_and_query() {
        assert_eq!(short_source("https://nepu.us/movies?filter=%7B%22sorting%22%3A%22popular%22%7D"), "nepu.us/movies");
        assert_eq!(short_source("http://nepu.us/shows?page=2#top"), "nepu.us/shows");
        assert_eq!(short_source("https://nepu.us/anime/"), "nepu.us/anime");
        assert_eq!(short_source(""), "");
    }

}
