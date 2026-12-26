//! Playlists tab (Library page) — pure view state + formatting.
//!
//! Parity target: the Tauri reference `src/components/Playlists.tsx`
//! (+ `Playlists.css`). The reference rendered Playlists as a TAB of the
//! Library page (`<Playlists embedded/>`); this port does the same with a
//! `LIBRARY | PLAYLISTS` segmented control at the top of the Library page.
//!
//! Everything here is data/derivation with no I/O so it can be unit-tested: the
//! sub-tab labels, the honest count / empty / status copy, the field
//! placeholders, and the default export file name. The GPUI render itself lives
//! in `shell.rs` (it needs the private `AppView` state + `cx`); this module is
//! only the pure half.

use std::path::Path;

pub use galahub_core::playlists::export_file_name;

/// The Library page's two sub-tabs (reference `embedded` Playlists tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryTab {
    Library,
    Playlists,
}

impl LibraryTab {
    /// Both sub-tabs in strip order.
    pub const ALL: [LibraryTab; 2] = [LibraryTab::Library, LibraryTab::Playlists];

    /// The pill label.
    pub fn label(self) -> &'static str {
        match self {
            LibraryTab::Library => "LIBRARY",
            LibraryTab::Playlists => "PLAYLISTS",
        }
    }
}

/// The fields the Playlists tab edits (each drives one focus handle + buffer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistField {
    /// New-playlist name.
    New,
    /// Path/URL for the selected playlist's "add" row.
    Add,
    /// Path of a JSON file to import.
    Import,
    /// Path to export the selected playlist to (blank = the default location).
    Export,
}

/// `"N playlists"` / `"N playlist"` (reference copy).
pub fn playlists_label(n: usize) -> String {
    format!("{n} playlist{}", if n == 1 { "" } else { "s" })
}

/// `"N items"` / `"N item"` (reference row/detail copy).
pub fn items_label(n: usize) -> String {
    format!("{n} item{}", if n == 1 { "" } else { "s" })
}

/// The corner kind badge for a playlist item (`"local"` -> `FILE`, else `URL`).
pub fn kind_label(kind: &str) -> &'static str {
    if kind.eq_ignore_ascii_case("url") {
        "URL"
    } else {
        "FILE"
    }
}

/// The right-side count line for the Playlists tab header.
pub fn header_label(n: usize) -> String {
    playlists_label(n)
}

/// Field placeholders (reference `placeholder` values).
pub fn placeholder(field: PlaylistField) -> &'static str {
    match field {
        PlaylistField::New => "New playlist name",
        PlaylistField::Add => "Local path or https:// URL",
        PlaylistField::Import => "Path to a playlist .json",
        PlaylistField::Export => "Export path (blank = default)",
    }
}

/// Honest empty copy when no playlist exists yet (reference empty state).
pub fn no_playlists_label() -> &'static str {
    "No playlists yet — create one above."
}

/// Honest copy for the selected playlist's detail pane with no items.
pub fn empty_playlist_label() -> &'static str {
    "This playlist is empty — add a file or URL above."
}

/// Honest copy for the detail pane before a playlist is selected.
pub fn select_label() -> &'static str {
    "Select a playlist to see its items."
}

/// The honest note shown while the write gate is closed.
pub fn gate_note() -> &'static str {
    "Adding, removing and deleting write to hub.db and need the write gate. \
     Start with GALAHUB_ALLOW_WRITES=1 to enable writes (a backup is taken first); \
     read-only for now."
}

/// `Created “<name>”` note (reference `status`).
pub fn created_note(name: &str) -> String {
    format!("Created \u{201c}{name}\u{201d}")
}

/// The note after adding an item.
pub fn added_note(kind: &str, path: &str) -> String {
    format!("Added {} — {path}", kind_label(kind).to_lowercase())
}

/// The note after removing an item.
pub fn removed_note() -> &'static str {
    "Item removed."
}

/// The note after moving an item up/down.
pub fn moved_note(up: bool) -> &'static str {
    if up {
        "Moved up."
    } else {
        "Moved down."
    }
}

/// The note after deleting a playlist.
pub fn deleted_note() -> &'static str {
    "Playlist deleted."
}

/// The note after a successful export.
pub fn exported_note(path: &str) -> String {
    format!("Exported to {path}")
}

/// The note after a successful import.
pub fn imported_note(name: &str, count: i64) -> String {
    format!("Imported \u{201c}{name}\u{201d} ({count} items)")
}

/// The note while a playlist is starting (reference `status`).
pub fn playing_note(name: &str) -> String {
    format!("Playing \u{201c}{name}\u{201d} in mpv.")
}

/// The prefix used when a write fails and the reader must be told nothing
/// changed (the app appends the real error).
pub const WRITE_FAIL_PREFIX: &str = "Nothing written — ";

/// Wrap a failed write with the honest "nothing written" prefix.
pub fn write_fail(err: &str) -> String {
    format!("{WRITE_FAIL_PREFIX}{err}")
}

/// The default export path for a playlist: `<app_data>/playlists/<stem>.json`.
pub fn default_export_path(app_data_dir: &Path, name: &str) -> std::path::PathBuf {
    app_data_dir
        .join("playlists")
        .join(export_file_name(name))
}

/// A user-supplied export path, or the default when blank. Kept pure so the
/// blank-vs-explicit decision is testable.
pub fn resolve_export_path(app_data_dir: &Path, name: &str, typed: &str) -> std::path::PathBuf {
    let t = typed.trim();
    if t.is_empty() {
        default_export_path(app_data_dir, name)
    } else {
        std::path::PathBuf::from(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_tab_strip_is_the_locked_two() {
        let labels: Vec<&str> = LibraryTab::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(labels, ["LIBRARY", "PLAYLISTS"]);
        assert_eq!(LibraryTab::ALL[0], LibraryTab::Library);
    }

    #[test]
    fn counts_and_kinds_match_the_reference_copy() {
        assert_eq!(playlists_label(0), "0 playlists");
        assert_eq!(playlists_label(1), "1 playlist");
        assert_eq!(playlists_label(3), "3 playlists");
        assert_eq!(items_label(1), "1 item");
        assert_eq!(items_label(0), "0 items");
        assert_eq!(header_label(2), "2 playlists");
        assert_eq!(kind_label("url"), "URL");
        assert_eq!(kind_label("URL"), "URL");
        assert_eq!(kind_label("local"), "FILE");
        assert_eq!(kind_label(""), "FILE");
    }

    #[test]
    fn placeholders_and_empty_copy_are_honest() {
        assert_eq!(placeholder(PlaylistField::New), "New playlist name");
        assert_eq!(placeholder(PlaylistField::Add), "Local path or https:// URL");
        assert!(no_playlists_label().contains("No playlists yet"));
        assert!(empty_playlist_label().contains("empty"));
        assert!(select_label().contains("Select a playlist"));
        assert!(gate_note().contains("GALAHUB_ALLOW_WRITES=1"));
    }

    #[test]
    fn status_notes_match_the_reference() {
        assert_eq!(created_note("Mix"), "Created \u{201c}Mix\u{201d}");
        assert_eq!(added_note("url", "https://y/x"), "Added url — https://y/x");
        assert_eq!(added_note("local", "/a.mkv"), "Added file — /a.mkv");
        assert_eq!(removed_note(), "Item removed.");
        assert_eq!(moved_note(true), "Moved up.");
        assert_eq!(moved_note(false), "Moved down.");
        assert_eq!(deleted_note(), "Playlist deleted.");
        assert_eq!(exported_note("/tmp/x.json"), "Exported to /tmp/x.json");
        assert_eq!(imported_note("Mix", 3), "Imported \u{201c}Mix\u{201d} (3 items)");
        assert!(playing_note("Mix").contains("Mix"));
    }

    #[test]
    fn export_path_blank_uses_the_default() {
        let dir = Path::new("/data/media-hub");
        assert_eq!(
            default_export_path(dir, "Road Trip"),
            Path::new("/data/media-hub/playlists/Road Trip.json")
        );
        assert_eq!(
            resolve_export_path(dir, "Road Trip", "  "),
            Path::new("/data/media-hub/playlists/Road Trip.json")
        );
        assert_eq!(
            resolve_export_path(dir, "Road Trip", "/tmp/out.json"),
            Path::new("/tmp/out.json")
        );
        assert!(write_fail("db locked").starts_with(WRITE_FAIL_PREFIX));
    }
}
