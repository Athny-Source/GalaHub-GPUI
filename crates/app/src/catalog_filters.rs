//! `catalog_filters` — the app-side view-model for the NEPU catalog tab + filter
//! system (the owner's "movies / series / cartoons / 4k / 3d tabs" and "more
//! filters and a system" asks).
//!
//! It is deliberately SELF-CONTAINED: it depends only on `galahub_core::nepu`
//! (the real tabs/filters/URL builder) and `std` — no other app module — so it
//! can be wired in by adding a single `mod catalog_filters;` line to `main.rs`
//! (wave 2). Everything here is pure, so it is fully unit-tested below.
//!
//! The core module owns the *facts* (the real NEPU section URLs, category ids
//! and `?filter=<json>` shape). This module owns the *selection state* the UI
//! needs: which tab is active and which value each filter holds, and builds the
//! browse URL the off-screen WebView2 host should load.

use std::collections::BTreeMap;

use galahub_core::nepu::{self, CatalogTab};

/// A tab pill for the catalog tab row.
#[derive(Debug, Clone, PartialEq)]
pub struct TabPill {
    pub id: String,
    pub label: String,
    /// Mirrors [`CatalogTab::supported`] — an unsupported tab is rendered
    /// disabled (no fabricated URL is ever browsed).
    pub supported: bool,
    pub note: String,
}

/// One filter control (the key NEPU filters by, its label, and its options).
#[derive(Debug, Clone, PartialEq)]
pub struct FilterControl {
    pub key: String,
    pub label: String,
    /// `(value, label)` options; value `""` is the "All" entry.
    pub options: Vec<(String, String)>,
}

/// The catalog tab pills in canonical order.
pub fn tab_pills() -> Vec<TabPill> {
    nepu::catalog_tabs()
        .into_iter()
        .map(|t| TabPill {
            id: t.id,
            label: t.label,
            supported: t.supported,
            note: t.note,
        })
        .collect()
}

/// The filter controls for the toolbar (Sort / Quality / Genre).
pub fn filter_controls() -> Vec<FilterControl> {
    nepu::catalog_filters()
        .into_iter()
        .map(|f| FilterControl {
            key: f.key,
            label: f.label,
            options: f.options,
        })
        .collect()
}

/// Look up a tab by its id from the core catalog.
pub fn find_tab(tab_id: &str) -> Option<CatalogTab> {
    nepu::catalog_tabs().into_iter().find(|t| t.id == tab_id)
}

/// The default sort value the app boots a listing with (matches the reference
/// `Nepu.tsx` default of "Popularity").
pub const DEFAULT_SORT: &str = "popular";

/// The tab the Discover hub opens on.
pub const DEFAULT_TAB: &str = "movies";

/// The user's catalog selection: the active tab id plus one value per filter
/// key. Values are stored as `key -> value`; an empty value means "All".
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogSelection {
    /// The active tab id (`movies` | `series` | `cartoons` | `4k` | `3d`).
    pub tab_id: String,
    values: BTreeMap<String, String>,
}

impl CatalogSelection {
    /// Start a selection on `tab_id` with the default sort and no other filter.
    pub fn new(tab_id: &str) -> Self {
        let mut values = BTreeMap::new();
        values.insert("sorting".to_string(), DEFAULT_SORT.to_string());
        Self {
            tab_id: tab_id.to_string(),
            values,
        }
    }

    /// The active tab, if it is a real one.
    pub fn tab(&self) -> Option<CatalogTab> {
        find_tab(&self.tab_id)
    }

    /// Switch the active tab, keeping the chosen sort/quality (the reference
    /// re-applies the same sort/quality when the category changes).
    pub fn set_tab(&mut self, tab_id: &str) -> bool {
        if find_tab(tab_id).is_none() {
            return false;
        }
        self.tab_id = tab_id.to_string();
        true
    }

    /// Set one filter value. An empty value clears the key ("All").
    pub fn set(&mut self, key: &str, value: &str) {
        let v = value.trim();
        if v.is_empty() {
            self.values.remove(key);
        } else {
            self.values.insert(key.to_string(), v.to_string());
        }
    }

    /// The current value for a filter key (`""` when unset).
    pub fn get(&self, key: &str) -> &str {
        self.values.get(key).map(|s| s.as_str()).unwrap_or("")
    }

    /// The selection as `(key, value)` pairs (sorted by key), ready for the core
    /// URL builder.
    pub fn as_pairs(&self) -> Vec<(String, String)> {
        self.values
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// The `?filter=<json>` object for the current selection alone (no tab
    /// defaults) — handy for display/tests.
    #[allow(dead_code)]
    pub fn filter_json(&self) -> String {
        nepu::build_filter_json(&self.as_pairs())
    }

    /// Build the browse URL for a page of the active tab. Returns an honest error
    /// when the tab id is unknown or the selection targets an unsupported tab.
    pub fn build_url(&self, page: u32) -> Result<String, String> {
        let tab = self
            .tab()
            .ok_or_else(|| format!("unknown catalog tab '{}'", self.tab_id))?;
        if !tab.supported {
            return Err(format!("catalog tab '{}' is not supported by NEPU", tab.id));
        }
        nepu::catalog_url(&tab, &self.as_pairs(), page)
    }

    /// Advance `key`'s value to the next real option (wrapping). Returns the new
    /// `(value, label)` pair, or `None` when the key is not a real filter.
    pub fn cycle(&mut self, key: &str) -> Option<(String, String)> {
        let ctrl = filter_controls().into_iter().find(|c| c.key == key)?;
        if ctrl.options.is_empty() {
            return None;
        }
        let cur = self.get(key).to_string();
        let idx = ctrl
            .options
            .iter()
            .position(|(v, _)| v == &cur)
            .unwrap_or(0);
        let next = ctrl.options[(idx + 1) % ctrl.options.len()].clone();
        self.set(key, &next.0);
        Some(next)
    }

    /// The display label for `key`'s current value ("All" when unset; the real
    /// option label when known; else the raw value).
    pub fn value_label(&self, key: &str) -> String {
        let cur = self.get(key);
        if cur.is_empty() {
            return "All".to_string();
        }
        if let Some(ctrl) = filter_controls().into_iter().find(|c| c.key == key) {
            if let Some((_, l)) = ctrl.options.iter().find(|(v, _)| v == cur) {
                return l.clone();
            }
        }
        cur.to_string()
    }

    /// Reset the user's filters: clear Quality/Genre (so the tab's own default
    /// applies again) and restore the default sort.
    pub fn clear_filters(&mut self) {
        self.set("quality", "");
        self.set("category", "");
        self.set("sorting", DEFAULT_SORT);
    }

    /// Whether any filter differs from the tab's default (Sort at
    /// [`DEFAULT_SORT`], no Quality/Genre chosen).
    pub fn is_filtered(&self) -> bool {
        self.get("sorting") != DEFAULT_SORT
            || !self.get("quality").is_empty()
            || !self.get("category").is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_pills_are_the_five_requested_sections() {
        let pills = tab_pills();
        let labels: Vec<&str> = pills.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["Movies", "Series", "Cartoons", "4K", "3D"]);
        assert!(pills.iter().all(|p| p.supported));
        assert_eq!(pills[0].id, "movies");
        assert_eq!(pills[4].id, "3d");
    }

    #[test]
    fn filter_controls_expose_sort_quality_genre() {
        let ctrls = filter_controls();
        let keys: Vec<&str> = ctrls.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["sorting", "quality", "category"]);
        assert!(ctrls[1].options.iter().any(|(v, _)| v == "Ultra HD"));
        assert!(ctrls[2].options.iter().any(|(_, l)| l == "Cartoons"));
    }

    #[test]
    fn selection_builds_the_tab_specific_url() {
        // 4K tab inherits the core default (category 31 + newest overridden by
        // the app's default sort? no — the app default sort 'popular' wins).
        let sel = CatalogSelection::new("4k");
        let url = sel.build_url(1).unwrap();
        assert!(url.starts_with("https://nepu.us/movies?filter="), "{url}");
        assert!(url.contains("31"), "the tab's category default is kept: {url}");
        assert!(url.contains("popular"), "the app default sort applies: {url}");
        // Page 2 carries the page param.
        assert!(sel.build_url(2).unwrap().contains("page=2"));
        // Series targets /shows.
        let s = CatalogSelection::new("series");
        assert!(s.build_url(1).unwrap().starts_with("https://nepu.us/shows?filter="));
    }

    #[test]
    fn set_and_clear_drive_the_filter_object() {
        let mut sel = CatalogSelection::new("movies");
        sel.set("quality", "HD");
        assert_eq!(sel.get("quality"), "HD");
        assert!(sel.filter_json().contains("\"quality\":\"HD\""));
        // Clearing removes the key.
        sel.set("quality", "");
        assert_eq!(sel.get("quality"), "");
        assert!(!sel.filter_json().contains("quality"));
    }

    #[test]
    fn unknown_tab_is_an_honest_error_and_set_tab_rejects_bad_ids() {
        let mut sel = CatalogSelection::new("movies");
        assert!(!sel.set_tab("nope"));
        assert_eq!(sel.tab_id, "movies");
        assert!(sel.set_tab("cartoons"));
        let bad = CatalogSelection {
            tab_id: "nope".to_string(),
            values: BTreeMap::new(),
        };
        assert!(bad.build_url(1).is_err());
        assert!(bad.tab().is_none());
    }

    #[test]
    fn switching_tab_keeps_the_chosen_sort_and_quality() {
        let mut sel = CatalogSelection::new("movies");
        sel.set("sorting", "imdb");
        sel.set("quality", "Ultra HD");
        assert!(sel.set_tab("cartoons"));
        let url = sel.build_url(1).unwrap();
        assert!(url.contains("imdb") && url.contains("Ultra"), "{url}");
        assert!(url.contains("category") && url.contains("3"), "cartoons category kept: {url}");
    }

    #[test]
    fn cycle_walks_real_options_and_wraps() {
        let mut sel = CatalogSelection::new("movies");
        // Quality starts unset ("All", value ""), cycles to the first real
        // option then onward, skipping back to All at the end.
        assert_eq!(sel.get("quality"), "");
        assert_eq!(sel.value_label("quality"), "All");
        let first = sel.cycle("quality").unwrap();
        assert_eq!(first, ("CAM".to_string(), "CAM".to_string()));
        assert_eq!(sel.value_label("quality"), "CAM");
        // Walking the whole option list returns to All (empty value).
        let n = filter_controls().iter().find(|c| c.key == "quality").unwrap().options.len();
        for _ in 1..n {
            sel.cycle("quality");
        }
        assert_eq!(sel.get("quality"), "", "wraps back to All");
        // An unknown key is a no-op.
        assert!(sel.cycle("nope").is_none());
    }

    #[test]
    fn clear_filters_restores_defaults_and_flag() {
        let mut sel = CatalogSelection::new("4k");
        sel.set("sorting", "imdb");
        sel.set("quality", "HD");
        sel.set("category", "3");
        assert!(sel.is_filtered());
        sel.clear_filters();
        assert!(!sel.is_filtered());
        assert_eq!(sel.get("sorting"), DEFAULT_SORT);
        assert_eq!(sel.get("quality"), "");
        // Clearing Category lets the 4K tab's own default (31) apply again.
        let url = sel.build_url(1).unwrap();
        assert!(url.contains("31"), "4K tab default category returns: {url}");
        assert!(!url.contains("\"category\":\"3\""), "{url}");
    }
}
