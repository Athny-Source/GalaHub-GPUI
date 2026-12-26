//! IPTV tab (Discover page) — pure view state + formatting.
//!
//! Parity target: the Tauri reference `src/components/Iptv.tsx` (+ `Iptv.css`).
//! Everything here is data/derivation with no I/O so it can be unit-tested:
//! the Discover tab strip (`NEPU | TWITCH | IPTV | HUB`), the category-sidebar
//! ordering + "rare categories" fold, favourites totals, the honest count /
//! empty / load-more copy, and the on-disk layout for cached channel logos
//! (`<data>/iptv-logos/<fnv16hex>.<png|jpg|gif|webp>`).
//!
//! The GPUI render itself lives in `shell.rs` (it needs the private `AppView`
//! state + `cx`); this module is only the pure half.

use std::path::{Path, PathBuf};

use galahub_core::iptv::{IptvChannel, IptvGroup};

/// The Discover page tab strip: `NEPU | TWITCH | IPTV | HUB`. NEPU is the
/// existing live catalog; TWITCH and HUB are honest "not ported yet" pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverTab {
    Nepu,
    Twitch,
    Iptv,
    Hub,
}

impl DiscoverTab {
    /// Every tab, in strip order.
    pub const ALL: [DiscoverTab; 4] = [
        DiscoverTab::Nepu,
        DiscoverTab::Twitch,
        DiscoverTab::Iptv,
        DiscoverTab::Hub,
    ];

    /// The pill label (uppercase, matching the reference chrome).
    pub fn label(self) -> &'static str {
        match self {
            DiscoverTab::Nepu => "NEPU",
            DiscoverTab::Twitch => "TWITCH",
            DiscoverTab::Iptv => "IPTV",
            DiscoverTab::Hub => "HUB",
        }
    }
}

/// The IPTV tab's two views: the channel browser or the pinned Favorites view
/// (every starred channel + starred category across all sources).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IptvView {
    Channels,
    Favorites,
}

/// Reference `PAGE_SIZE`: channels per page (load-more appends).
pub const PAGE_SIZE: i64 = 120;
/// Reference `RARE_MIN`: categories with fewer channels fold behind "Show more".
pub const RARE_MIN: i64 = 5;
/// Sub-directory (under the app data dir) holding cached channel logos.
pub const LOGO_DIR: &str = "iptv-logos";
/// The one-click free public catalogue.
pub use galahub_core::iptv::DEFAULT_PLAYLIST;

/// The right-hand count line for the channels view —
/// `"N channels[ · source]"`, or `"No channels[ · source]"`.
pub fn channels_label(total: i64, source_name: Option<&str>) -> String {
    let base = if total > 0 {
        format!("{total} channels")
    } else {
        "No channels".to_string()
    };
    match source_name.filter(|n| !n.is_empty()) {
        Some(n) => format!("{base} · {n}"),
        None => base,
    }
}

/// The count line for the Favorites view (`"N favorite"` / `"N favorites"`).
pub fn favorites_label(n: i64) -> String {
    format!("{n} favorite{}", if n == 1 { "" } else { "s" })
}

/// The pinned Favorites entry's badge: starred categories + starred channels.
pub fn fav_total(fav_groups: usize, fav_channels: i64) -> i64 {
    fav_groups as i64 + fav_channels
}

/// The channel-search placeholder for the active view.
pub fn search_placeholder(view: IptvView) -> &'static str {
    match view {
        IptvView::Favorites => "Search favorites…",
        IptvView::Channels => "Search channels…",
    }
}

/// Honest empty copy for the channels view: a real "load a playlist" prompt
/// when nothing is loaded, else "no match".
pub fn empty_channels_label(has_sources: bool) -> &'static str {
    if has_sources {
        "No channels match."
    } else {
        "Load a playlist to see channels."
    }
}

/// Honest empty copy for the Favorites view.
pub fn empty_fav_label(fav_total: i64) -> &'static str {
    if fav_total == 0 {
        "No favorites yet — star a category or channel with ☆."
    } else {
        "No favorites match."
    }
}

/// The load-more button label (`"Load more (shown / total)"`).
pub fn load_more_label(shown: usize, total: i64) -> String {
    format!("Load more ({shown} / {total})")
}

/// The collapsed long-tail button label.
pub fn show_more_label(n: usize) -> String {
    format!("Show {n} more categories")
}

/// Sidebar order (reference `sortedGroups`): favourites first, then the
/// most-populated, then alphabetical (case-insensitive).
pub fn sort_groups(groups: &[IptvGroup]) -> Vec<IptvGroup> {
    let mut v: Vec<IptvGroup> = groups.to_vec();
    v.sort_by(|a, b| {
        b.favorited
            .cmp(&a.favorited)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    v
}

/// Case-insensitive substring filter over category names (reference
/// `searchedGroups`). An empty query returns the list unchanged.
pub fn filter_groups(groups: &[IptvGroup], query: &str) -> Vec<IptvGroup> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return groups.to_vec();
    }
    groups
        .iter()
        .filter(|g| g.name.to_lowercase().contains(&q))
        .cloned()
        .collect()
}

/// Split the (already sorted) group list into `(main, rare)`. A favourited
/// group or one with `>= RARE_MIN` channels stays in main; the rest is the long
/// tail folded behind "Show more". While actively searching, everything is main
/// (reference `mainGroups`/`rareGroups`).
pub fn split_groups(sorted: &[IptvGroup], searching: bool) -> (Vec<IptvGroup>, Vec<IptvGroup>) {
    if searching {
        return (sorted.to_vec(), Vec::new());
    }
    let mut main = Vec::new();
    let mut rare = Vec::new();
    for g in sorted {
        if g.favorited || g.count >= RARE_MIN {
            main.push(g.clone());
        } else {
            rare.push(g.clone());
        }
    }
    (main, rare)
}

/// The display sub-label under a channel name (its group), or `""`.
pub fn channel_sub(ch: &IptvChannel) -> String {
    ch.group_name.clone().unwrap_or_default()
}

/// Deterministic 16-hex key for a logo URL (FNV-1a 64-bit). Not cryptographic:
/// it only needs to be stable and collision-resistant enough for a file cache.
/// Blank/whitespace URLs yield `None`.
pub fn logo_key(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    Some(format!("{h:016x}"))
}

/// The extension a downloaded logo body should be stored under, sniffed from
/// its magic bytes. GPUI decodes images by file extension, so an unknown body
/// (or SVG, which the loader cannot rasterise here) is not savable.
pub fn logo_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && bytes[8..12] == *b"WEBP" {
        return Some("webp");
    }
    None
}

/// `<data_dir>/iptv-logos`.
pub fn logo_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(LOGO_DIR)
}

/// The cached on-disk logo for `url`, iff it has been downloaded (any known
/// extension). `None` = honest placeholder tile.
pub fn logo_file(data_dir: &Path, url: &str) -> Option<PathBuf> {
    let key = logo_key(url)?;
    let dir = logo_dir(data_dir);
    for ext in ["png", "jpg", "gif", "webp"] {
        let p = dir.join(format!("{key}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grp(name: &str, count: i64, fav: bool) -> IptvGroup {
        IptvGroup {
            name: name.to_string(),
            count,
            favorited: fav,
        }
    }

    fn chan(name: &str, group: Option<&str>, logo: Option<&str>, fav: bool) -> IptvChannel {
        IptvChannel {
            id: 1,
            source_id: 1,
            position: 0,
            name: name.to_string(),
            url: "http://s/x".to_string(),
            logo: logo.map(str::to_string),
            group_name: group.map(str::to_string),
            tvg_name: None,
            favorited: fav,
        }
    }

    #[test]
    fn tab_strip_is_the_locked_four() {
        let labels: Vec<&str> = DiscoverTab::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(labels, ["NEPU", "TWITCH", "IPTV", "HUB"]);
        assert_eq!(DiscoverTab::ALL[0], DiscoverTab::Nepu);
    }

    #[test]
    fn sort_groups_is_favorites_then_popular_then_alpha() {
        let groups = vec![
            grp("Zeta", 2, false),
            grp("News", 50, false),
            grp("Sports", 3, false),
            grp("Alpha", 2, false),
            grp("Starred", 1, true),
        ];
        let sorted = sort_groups(&groups);
        let order: Vec<&str> = sorted.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(order, ["Starred", "News", "Sports", "Alpha", "Zeta"]);
    }

    #[test]
    fn filter_groups_is_case_insensitive_substring() {
        let groups = vec![grp("News", 5, false), grp("Sports", 5, false), grp("Kids", 5, false)];
        let hit_src = filter_groups(&groups, "sp");
        let hit: Vec<&str> = hit_src.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(hit, ["Sports"]);
        assert_eq!(filter_groups(&groups, "NEWS").len(), 1);
        assert_eq!(filter_groups(&groups, "   ").len(), 3, "blank query = unchanged");
    }

    #[test]
    fn split_groups_folds_the_rare_tail_and_disables_the_fold_when_searching() {
        let sorted = vec![
            grp("Popular", 10, false),
            grp("Starred", 1, true),
            grp("Tiny", 2, false),
            grp("Also tiny", 4, false),
        ];
        let (main, rare) = split_groups(&sorted, false);
        assert_eq!(
            main.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            ["Popular", "Starred"]
        );
        assert_eq!(
            rare.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            ["Tiny", "Also tiny"]
        );
        // Searching never hides matches: everything is main, nothing rare.
        let (main, rare) = split_groups(&sorted, true);
        assert_eq!(main.len(), 4);
        assert!(rare.is_empty());
    }

    #[test]
    fn labels_match_the_reference_copy() {
        assert_eq!(channels_label(1519, Some("iptv-org (all)")), "1519 channels · iptv-org (all)");
        assert_eq!(channels_label(1519, None), "1519 channels");
        assert_eq!(channels_label(0, Some("x")), "No channels · x");
        assert_eq!(channels_label(0, None), "No channels");
        assert_eq!(channels_label(1, Some("")), "1 channels", "reference has no singular form");
        assert_eq!(favorites_label(1), "1 favorite");
        assert_eq!(favorites_label(0), "0 favorites");
        assert_eq!(favorites_label(3), "3 favorites");
        assert_eq!(fav_total(2, 5), 7);
        assert_eq!(load_more_label(120, 1519), "Load more (120 / 1519)");
        assert_eq!(show_more_label(40), "Show 40 more categories");
    }

    #[test]
    fn empty_and_placeholder_copy_is_honest() {
        assert_eq!(empty_channels_label(true), "No channels match.");
        assert_eq!(empty_channels_label(false), "Load a playlist to see channels.");
        assert!(empty_fav_label(0).contains("No favorites yet"));
        assert_eq!(empty_fav_label(5), "No favorites match.");
        assert_eq!(search_placeholder(IptvView::Channels), "Search channels…");
        assert_eq!(search_placeholder(IptvView::Favorites), "Search favorites…");
    }

    #[test]
    fn channel_sub_reads_the_group() {
        assert_eq!(channel_sub(&chan("A", Some("News"), None, false)), "News");
        assert_eq!(channel_sub(&chan("B", None, None, false)), "");
    }

    #[test]
    fn logo_key_is_stable_and_rejects_blanks() {
        let a = logo_key("https://logo.example/cnn.png").unwrap();
        let b = logo_key("https://logo.example/cnn.png").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, logo_key("https://logo.example/bbc.png").unwrap());
        assert_eq!(logo_key("   "), None);
        assert_eq!(logo_key(""), None);
    }

    #[test]
    fn logo_ext_sniffs_the_common_formats() {
        assert_eq!(logo_ext(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]), Some("png"));
        assert_eq!(logo_ext(&[0xFF, 0xD8, 0xFF, 0x00]), Some("jpg"));
        assert_eq!(logo_ext(b"GIF89a...."), Some("gif"));
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(b"WEBPVP8 ");
        assert_eq!(logo_ext(&webp), Some("webp"));
        assert_eq!(logo_ext(b"<svg></svg>"), None, "svg is not rasterisable here");
        assert_eq!(logo_ext(&[]), None);
    }

    #[test]
    fn logo_file_only_reports_downloaded_files() {
        let dir = std::env::temp_dir().join(format!("galahub_iptvui_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = "https://logo.example/cnn.png";
        assert_eq!(logo_file(&dir, url), None, "nothing downloaded yet");
        let key = logo_key(url).unwrap();
        std::fs::create_dir_all(logo_dir(&dir)).unwrap();
        let path = logo_dir(&dir).join(format!("{key}.png"));
        std::fs::write(&path, &[0x89, 0x50, 0x4E, 0x47]).unwrap();
        assert_eq!(logo_file(&dir, url), Some(path));
        assert_eq!(logo_file(&dir, "https://logo.example/other.png"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
