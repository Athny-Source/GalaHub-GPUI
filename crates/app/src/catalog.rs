//! `catalog` — the NEPU catalog browse view-model for the TV and Anime tabs.
//!
//! The TV / Anime tabs used to be a filter over the user's *local* library
//! rows only, which made them dead ends when the library held no TV/anime.
//! This module models a second mode for those tabs: browse the live NEPU
//! catalog (`/shows`, `/anime`) through the same off-screen WebView2 resolver
//! host the movie resolver uses, and render the returned `div.list-movie`
//! cards as poster-wall tiles.
//!
//! Everything here is pure: it turns a real [`NepuPage`] into display cards and
//! honest status strings. The network browse and the poster downloads live in
//! the shell (they are `!Send`-host / background work, not view-model logic).

use galahub_core::nepu::{NepuItem, NepuPage};

use crate::titles;

/// Which tab a catalog browse targets. `Tv` browses NEPU `/shows` (series);
/// `Anime` browses NEPU `/anime` (the site's anime section).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogTab {
    Tv,
    Anime,
}

impl CatalogTab {
    /// The NEPU section listing URL for this tab (the canonical sidebar URLs).
    pub fn base_url(self) -> &'static str {
        match self {
            CatalogTab::Tv => "https://nepu.us/shows",
            CatalogTab::Anime => "https://nepu.us/anime",
        }
    }

    /// The tab label ("TV" / "Anime").
    pub fn label(self) -> &'static str {
        match self {
            CatalogTab::Tv => "TV",
            CatalogTab::Anime => "Anime",
        }
    }

    /// Human label for the "Load catalog" affordance.
    pub fn browse_label(self) -> &'static str {
        match self {
            CatalogTab::Tv => "Browse NEPU shows",
            CatalogTab::Anime => "Browse NEPU anime",
        }
    }
}

/// The state of one tab's NEPU catalog browse. `Idle` is the honest "not
/// loaded yet" state; the tab shows the library rows until a browse is run.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CatalogState {
    #[default]
    Idle,
    /// A browse is in flight against the off-screen NEPU host.
    Loading,
    /// A browse returned real cards (empty = the site returned no rows).
    Loaded(Vec<CatalogCard>),
    /// The browse failed with the site's real error (challenge / timeout / …).
    Error(String),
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
    page.items
        .iter()
        .filter_map(card_from_item)
        .collect()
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

/// A short honest sub-line for the tab heading.
pub fn status_line(state: &CatalogState, tab: CatalogTab) -> String {
    match state {
        CatalogState::Idle => format!(
            "Library view · press “{}” to browse the live NEPU {} catalog.",
            tab.browse_label(),
            tab.label()
        ),
        CatalogState::Loading => format!("Loading NEPU catalog ({})…", tab.base_url()),
        CatalogState::Loaded(cards) => format!(
            "{} NEPU catalog row{} · live from {}",
            cards.len(),
            if cards.len() == 1 { "" } else { "s" },
            tab.base_url()
        ),
        CatalogState::Error(e) => format!("NEPU catalog failed — {e}"),
    }
}

/// One-line label describing the active view mode for the toggle.
pub fn view_note(mode: CatalogView, tab: CatalogTab) -> String {
    match mode {
        CatalogView::Library => format!("{} library rows", tab.label()),
        CatalogView::Catalog => format!("NEPU {} catalog", tab.label()),
    }
}

/// Which of the two views a TV/Anime tab is showing.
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

    #[test]
    fn tab_urls_are_the_canonical_sidebar_sections() {
        assert_eq!(CatalogTab::Tv.base_url(), "https://nepu.us/shows");
        assert_eq!(CatalogTab::Anime.base_url(), "https://nepu.us/anime");
        assert_eq!(CatalogTab::Tv.label(), "TV");
        assert_eq!(CatalogTab::Anime.label(), "Anime");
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
        let loading = status_line(&CatalogState::Loading, CatalogTab::Anime);
        assert!(loading.contains("Loading NEPU catalog"), "{loading}");
        assert!(loading.contains("https://nepu.us/anime"), "{loading}");
        let one = status_line(&CatalogState::Loaded(vec![CatalogCard::default()]), CatalogTab::Tv);
        assert!(one.contains("1 NEPU catalog row "), "{one}");
        let many = status_line(
            &CatalogState::Loaded(vec![CatalogCard::default(), CatalogCard::default()]),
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
    }
}
