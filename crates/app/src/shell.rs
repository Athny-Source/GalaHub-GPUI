//! GalaHub GPUI shell — navy/gold "stream" chrome (U1).
//!
//! Slim 64px icon-only rail, page top strip (`GALA HUB / <TAB>` tag + search
//! field), and a floating now-playing pill that only renders while something
//! is actually playing (MP3 supplies that state; until then it never shows).
//! The Library page reads the real `%APPDATA%/media-hub/hub.db` read-only
//! through `galahub-core`; an error or an empty table is shown honestly. The
//! other pages are honest "not ported yet" cards — no mock rows, no invented
//! stats.

use galahub_core::db::{self, LibraryItem};
use galahub_core::paths;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled, Window, div, px, relative,
};

use crate::theme::{self, Theme};

pub const TITLE: &str = "GalaHub";
/// Tag shown at the left of every page top strip.
pub const TAG_ROOT: &str = "GALA HUB";

#[derive(Clone, Copy)]
struct NavItem {
    id: &'static str,
    label: &'static str,
    icon: &'static str,
}

/// Rail destinations from UI-DECISIONS: Home, Calendar, Library, Movies, TV,
/// Anime, Sources, Downloads, Settings. No Live TV tab (dropped by owner).
const NAV: [NavItem; 9] = [
    NavItem { id: "home", label: "Home", icon: "⌂" },
    NavItem { id: "calendar", label: "Calendar", icon: "▦" },
    NavItem { id: "library", label: "Library", icon: "▤" },
    NavItem { id: "movies", label: "Movies", icon: "▶" },
    NavItem { id: "tv", label: "TV", icon: "▣" },
    NavItem { id: "anime", label: "Anime", icon: "◈" },
    NavItem { id: "sources", label: "Sources", icon: "❖" },
    NavItem { id: "downloads", label: "Downloads", icon: "⇩" },
    NavItem { id: "settings", label: "Settings", icon: "⚙" },
];

/// The `GALA HUB / <TAB>` tag text, e.g. `GALA HUB / MOVIES`.
#[allow(dead_code)] // whole-tag form for page titles (strip renders it two-tone)
pub fn page_tag(page: &'static str) -> String {
    match NAV.iter().find(|n| n.id == page) {
        Some(n) => format!("{TAG_ROOT} / {}", n.label.to_uppercase()),
        None => TAG_ROOT.to_string(),
    }
}

#[allow(dead_code)]
enum LibraryState {
    Loading,
    Loaded(Vec<LibraryItem>),
    Failed(String),
}

pub struct AppView {
    theme: Theme,
    page: &'static str,
    db_path: String,
    library: LibraryState,
    selected: Option<i64>,
    /// Now-playing state owned by MP3; nothing plays yet, so the floating
    /// pill stays hidden (never a fake "playing" bar).
    player_playing: bool,
    /// Seconds since the pointer last moved (updated once MP3 drives input).
    player_idle_secs: f32,
}

impl AppView {
    pub fn new() -> Self {
        let (db_path, library) = match paths::default_db_path() {
            Ok(p) => {
                let shown = p.display().to_string();
                match db::open_read_only(&p).and_then(|c| db::list_library(&c)) {
                    Ok(items) => (shown, LibraryState::Loaded(items)),
                    Err(e) => (shown, LibraryState::Failed(e.to_string())),
                }
            }
            Err(e) => ("(no path)".into(), LibraryState::Failed(e)),
        };
        Self {
            theme: Theme::navy(),
            page: "library",
            db_path,
            library,
            selected: None,
            player_playing: false,
            player_idle_secs: 0.0,
        }
    }

    /// Slim icon-only rail: active icon sits in a gold square.
    fn render_rail(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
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
                        this.page = id;
                        this.player_idle_secs = 0.0;
                        cx.notify();
                    }))
                    .child(item.icon),
            );
        }
        rail.into_any_element()
    }

    /// Page top strip: `GALA HUB / <TAB>` tag on the left, search field on
    /// the right. The field is visual chrome only until U2 wires it to
    /// `db::list_library_page` — its placeholder says so instead of faking
    /// a working search.
    fn render_top_strip(&self) -> impl IntoElement {
        let t = self.theme.clone();
        let active_label = NAV
            .iter()
            .find(|n| n.id == self.page)
            .map(|n| n.label)
            .unwrap_or("");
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
                    .flex()
                    .flex_row()
                    .items_center()
                    .w(px(300.))
                    .h(px(32.))
                    .px(px(12.))
                    .rounded(px(theme::RADIUS_PILL))
                    .bg(t.input_bg)
                    .border_1()
                    .border_color(t.input_border)
                    .text_size(px(theme::TEXT_UI))
                    .text_color(t.text_faint)
                    .child("Search — wired in U2"),
            )
    }

    /// Floating pill now-playing bar. Renders only while playing and not
    /// idle; with no player wired (MP3 pending) this is `None`.
    fn render_player_pill(&self) -> Option<impl IntoElement> {
        let t = self.theme.clone();
        if !theme::player_bar_visible(self.player_playing, self.player_idle_secs) {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .px(px(16.))
                .py(px(8.))
                .rounded(px(theme::RADIUS_PILL))
                .bg(t.bg2)
                .border_1()
                .border_color(t.border_strong)
                .text_size(px(theme::TEXT_UI))
                .text_color(t.text)
                .child(div().text_color(t.accent).child("▶"))
                .child("Playing"),
        )
    }

    fn page_heading(&self, title: &'static str, sub: Option<String>) -> impl IntoElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .pb(px(14.))
            .child(div().text_size(px(22.)).font_weight(FontWeight::BOLD).text_color(t.text).child(title))
            .when_some(sub, |d, s| d.child(div().text_size(px(12.)).text_color(t.text_faint).child(s)))
    }

    fn render_library(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme.clone();
        let body: gpui_kit::AnyElement = match &self.library {
            LibraryState::Loading => div().text_color(t.text_dim).child("Loading your library…").into_any_element(),
            LibraryState::Failed(msg) => div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(14.))
                .rounded(px(theme::RADIUS_CARD))
                .bg(t.bg2)
                .border_1()
                .border_color(t.border)
                .child(div().text_color(t.danger).font_weight(FontWeight::SEMIBOLD).child("Could not read hub.db"))
                .child(div().text_size(px(12.)).text_color(t.text_dim).child(msg.clone()))
                .child(div().text_size(px(12.)).text_color(t.text_faint).child(format!("Path: {}", self.db_path)))
                .into_any_element(),
            LibraryState::Loaded(items) if items.is_empty() => div()
                .text_color(t.text_dim)
                .child("Nothing in your library yet — the Tauri app adds rows to hub.db; this view only reads.")
                .into_any_element(),
            LibraryState::Loaded(items) => {
                let mut grid = div().flex().flex_row().flex_wrap().items_start().gap(px(10.));
                for it in items.iter() {
                    let id = it.id;
                    let active = self.selected == Some(id);
                    let title = it.title.clone();
                    let badge = match it.kind.as_str() {
                        "nepu" => "NEPU",
                        "url" => "URL",
                        _ => "FILE",
                    };
                    grid = grid.child(
                        div()
                            .id(("card", id as usize))
                            .w(px(180.))
                            .p(px(12.))
                            .rounded(px(theme::RADIUS_CARD))
                            .bg(if active { t.bg4 } else { t.bg2 })
                            .border_1()
                            .border_color(if active { t.border_strong } else { t.border })
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.border_strong))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = Some(id);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(theme::RADIUS_PILL))
                                    .bg(t.accent_soft)
                                    .text_size(px(10.))
                                    .text_color(t.accent)
                                    .child(badge),
                            )
                            .child(
                                div()
                                    .pt(px(6.))
                                    .text_size(px(13.))
                                    .text_color(t.text)
                                    .overflow_hidden()
                                    .child(title),
                            ),
                    );
                }
                grid.into_any_element()
            }
        };

        let count_line = match &self.library {
            LibraryState::Loaded(items) => Some(format!("{} item(s) · {}", items.len(), self.db_path)),
            _ => Some(self.db_path.clone()),
        };
        let selected_line = self.selected.and_then(|sel| match &self.library {
            LibraryState::Loaded(items) => items.iter().find(|i| i.id == sel).map(|i| i.title.clone()),
            _ => None,
        });

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .gap(px(10.))
            .child(self.page_heading("Library", count_line))
            .child(div().id("library-scroll").flex().flex_col().flex_1().min_h(px(0.)).overflow_y_scroll().child(body))
            .when_some(selected_line, |d, title| {
                d.child(
                    div()
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(t.border)
                        .text_size(px(12.))
                        .text_color(t.text_dim)
                        .child(format!("Selected: {title} · playback is wired in a later milestone (no player yet)")),
                )
            })
    }

    fn render_main(&mut self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let t = self.theme.clone();
        let page = self.page;
        let content: gpui_kit::AnyElement = if page == "library" {
            self.render_library(cx).into_any_element()
        } else {
            let (title, note) = match page {
                "home" => ("Home", "Dashboard widgets (recently watched, system stats) are not ported yet."),
                "calendar" => ("Calendar", "The airing/release calendar is not ported yet."),
                "movies" | "tv" | "anime" => ("Discover", "Source resolution lives behind WebView2 (M4); not ported yet."),
                "sources" => ("Sources", "Nepu, Cinejoy, Movy, Twitch, IPTV, Pluto, Archive.org — M4."),
                "downloads" => ("Downloads", "The download queue UI lands with MP4; the core runner (P8) is ported but not wired to this view."),
                "settings" => ("Settings", "Settings pages are not ported yet."),
                _ => ("GalaHub", "Not ported yet."),
            };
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
            .child(self.render_top_strip())
            .child(div().flex().flex_col().flex_1().min_h(px(0.)).p(px(22.)).child(content))
            .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme.clone();
        let rail = self.render_rail(cx);
        let main = self.render_main(cx);
        let pill = self.render_player_pill();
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::player_bar_visible;

    #[test]
    fn rail_matches_locked_destinations() {
        let ids: Vec<&str> = NAV.iter().map(|n| n.id).collect();
        assert_eq!(
            ids,
            ["home", "calendar", "library", "movies", "tv", "anime", "sources", "downloads", "settings"]
        );
        // Owner dropped the Live TV tab.
        assert!(!ids.iter().any(|i| *i == "live" || *i == "livetv"));
        assert!(NAV.iter().all(|n| !n.icon.is_empty()));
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
}
