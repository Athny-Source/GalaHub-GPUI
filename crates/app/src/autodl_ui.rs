//! Auto-download (autodl) view model — pure, tabled, unit-tested.
//!
//! The GPUI Downloads page and Settings page show the real `auto_downloads`
//! journal + the `autodl_enabled` / `autodl_cap_gb` settings. Nothing here
//! invents a row: an absent table or a read error produces an explicit empty /
//! error state, and the feature is OFF by default (safety rule, matching the
//! reference `AutoDownloadSettings.tsx`).
//!
//! Ported from the reference `src/components/AutoDownloadSettings.tsx` labels +
//! the usage bar logic; the config/journal reads are `galahub_core::autodl`.

use galahub_core::autodl::{self, AutoDlConfig, AutoDlItem};

/// Reference `KIND_LABEL`.
pub fn kind_label(kind: &str) -> String {
    match kind {
        "movie-pick" => "Movie".to_string(),
        "next-episode" => "Episode".to_string(),
        other => other.to_string(),
    }
}

/// Reference `STATUS_LABEL`.
pub fn status_label(status: &str) -> String {
    match status {
        "downloading" => "Downloading".to_string(),
        "ready" => "Ready".to_string(),
        "watched" => "Watched".to_string(),
        "deleted" => "Deleted".to_string(),
        "failed" => "Failed".to_string(),
        other => other.to_string(),
    }
}

/// Short human-readable byte string (reference `humanBytes`).
pub fn human_bytes(n: u64) -> String {
    autodl::human_bytes(n)
}

/// The loaded auto-download state for the pages: the config (or absent), the
/// real journal rows, and an honest error/empty flag.
#[derive(Clone, Debug, Default)]
pub struct AutodlModel {
    /// `None` until loaded; `Some(config)` once hub.db answered.
    pub config: Option<AutoDlConfig>,
    /// Real journal rows (newest first), excluding `deleted`.
    pub items: Vec<AutoDlItem>,
    /// Set only when the read genuinely failed (never on a missing table).
    pub error: Option<String>,
    /// Whether the first read has completed.
    pub loaded: bool,
}

impl AutodlModel {
    /// A read that failed (hub.db unreadable etc.). Honest — no rows.
    pub fn unavailable(error: String) -> Self {
        AutodlModel {
            config: None,
            items: Vec::new(),
            error: Some(error),
            loaded: true,
        }
    }

    /// Build from a read that succeeded (or a missing `auto_downloads` table,
    /// which is treated as "no rows yet", not an error).
    pub fn loaded(config: AutoDlConfig, items: Vec<AutoDlItem>) -> Self {
        AutodlModel {
            config: Some(config),
            items,
            error: None,
            loaded: true,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.as_ref().map(|c| c.enabled).unwrap_or(false)
    }

    /// `used / cap` percent, clamped to 0..=100; 0 when the cap is unknown.
    pub fn usage_pct(&self) -> u32 {
        match &self.config {
            Some(c) if c.cap_bytes > 0 => {
                ((c.used_bytes as f64 / c.cap_bytes as f64) * 100.0).round().clamp(0.0, 100.0) as u32
            }
            _ => 0,
        }
    }

    /// The reference usage bar is "hot" at >= 90%.
    pub fn usage_hot(&self) -> bool {
        self.usage_pct() >= 90
    }

    /// `12.4 GB of 25 GB used · 3 items · via nepu` (reference usage text).
    pub fn usage_line(&self) -> String {
        let Some(c) = &self.config else {
            return "Auto-download state unavailable.".to_string();
        };
        let cap = if c.cap_bytes > 0 {
            human_bytes(c.cap_bytes)
        } else {
            "—".to_string()
        };
        let label = if c.item_count == 1 { "item" } else { "items" };
        format!(
            "{} of {} used · {} {} · via {}",
            human_bytes(c.used_bytes),
            cap,
            c.item_count,
            label,
            c.source
        )
    }

    /// Honest empty-state text (reference `autodl-empty`), depending on whether
    /// the feature is off or merely has no rows yet.
    pub fn empty_text(&self) -> String {
        if !self.loaded {
            return "Loading…".to_string();
        }
        if !self.is_enabled() {
            "Auto-download is off — nothing has been downloaded. Turn it on to let \
             Picked-for-you titles arrive in the background."
                .to_string()
        } else {
            "No auto-downloaded items yet. Enable it and use \u{201c}Download top 5 picks \
             now\u{201d}, or use \u{201c}Download next\u{201d} on a NEPU series."
                .to_string()
        }
    }

    /// The number of journal rows currently shown.
    pub fn item_count(&self) -> usize {
        self.items.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(enabled: bool, cap_gb: u32, used: u64, count: i64) -> AutoDlConfig {
        AutoDlConfig {
            enabled,
            cap_gb,
            cap_bytes: cap_gb as u64 * 1024 * 1024 * 1024,
            used_bytes: used,
            item_count: count,
            source: "nepu".to_string(),
        }
    }

    fn item(id: i64, title: &str, status: &str, size: i64) -> AutoDlItem {
        AutoDlItem {
            id,
            title: title.into(),
            path: String::new(),
            size_bytes: size,
            kind: "movie-pick".into(),
            status: status.into(),
            created_at: id,
            watched_at: None,
        }
    }

    #[test]
    fn labels_match_reference() {
        assert_eq!(kind_label("movie-pick"), "Movie");
        assert_eq!(kind_label("next-episode"), "Episode");
        assert_eq!(kind_label("weird"), "weird");
        assert_eq!(status_label("downloading"), "Downloading");
        assert_eq!(status_label("ready"), "Ready");
        assert_eq!(status_label("watched"), "Watched");
        assert_eq!(status_label("failed"), "Failed");
    }

    #[test]
    fn default_is_off_and_honest() {
        let m = AutodlModel::default();
        assert!(!m.loaded);
        assert!(m.config.is_none());
        assert!(!m.is_enabled());
        assert_eq!(m.usage_pct(), 0);
        assert_eq!(m.empty_text(), "Loading…");
    }

    #[test]
    fn loaded_config_drives_usage_and_hotness() {
        // 12.5 GB of 25 GB = 50% (not hot).
        let m = AutodlModel::loaded(cfg(true, 25, 25 * 1024 * 1024 * 1024 / 2, 3), vec![]);
        assert!(m.loaded);
        assert!(m.is_enabled());
        assert_eq!(m.usage_pct(), 50);
        assert!(!m.usage_hot());
        assert_eq!(m.usage_line(), "13 GB of 25 GB used · 3 items · via nepu");
        // 24 GB of 25 GB = 96% -> hot.
        let m = AutodlModel::loaded(cfg(true, 25, 24 * 1024 * 1024 * 1024, 1), vec![]);
        assert_eq!(m.usage_pct(), 96);
        assert!(m.usage_hot());
        assert!(m.usage_line().contains("1 item"), "singular: {}", m.usage_line());
    }

    #[test]
    fn usage_pct_guards_zero_cap() {
        let mut c = cfg(true, 25, 100, 0);
        c.cap_bytes = 0;
        let m = AutodlModel::loaded(c, vec![]);
        assert_eq!(m.usage_pct(), 0);
    }

    #[test]
    fn empty_text_depends_on_enabled() {
        let m = AutodlModel::loaded(cfg(false, 25, 0, 0), vec![]);
        assert!(m.empty_text().contains("Auto-download is off"));
        let m = AutodlModel::loaded(cfg(true, 25, 0, 0), vec![]);
        assert!(m.empty_text().contains("No auto-downloaded items yet"));
    }

    #[test]
    fn unavailable_reports_error_not_rows() {
        let m = AutodlModel::unavailable("boom".into());
        assert_eq!(m.error.as_deref(), Some("boom"));
        assert!(m.items.is_empty());
        assert!(m.loaded);
        assert!(!m.is_enabled());
    }

    #[test]
    fn items_are_counted() {
        let m = AutodlModel::loaded(
            cfg(true, 25, 0, 2),
            vec![item(1, "A", "ready", 5), item(2, "B", "downloading", 0)],
        );
        assert_eq!(m.item_count(), 2);
    }
}
