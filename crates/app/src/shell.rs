//! GalaHub GPUI shell — M0.
//!
//! Left rail (the Tauri app's `RAIL_PRIMARY` destinations) + a content area.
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

use crate::theme::Theme;

pub const TITLE: &str = "GalaHub";

#[derive(Clone, Copy)]
struct NavItem {
    id: &'static str,
    label: &'static str,
    icon: &'static str,
}

/// Same destinations as `RAIL_PRIMARY` in `src/components/Sidebar.tsx`.
const NAV: [NavItem; 8] = [
    NavItem { id: "home", label: "Home", icon: "⌂" },
    NavItem { id: "calendar", label: "Calendar", icon: "▦" },
    NavItem { id: "library", label: "Library", icon: "▤" },
    NavItem { id: "movies", label: "Movies", icon: "▶" },
    NavItem { id: "tv", label: "TV", icon: "▣" },
    NavItem { id: "anime", label: "Anime", icon: "◈" },
    NavItem { id: "sources", label: "Sources", icon: "❖" },
    NavItem { id: "settings", label: "Settings", icon: "⚙" },
];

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
            theme: Theme::ember(),
            page: "library",
            db_path,
            library,
            selected: None,
        }
    }

    fn render_rail(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let t = self.theme.clone();
        let mut rail = div()
            .flex()
            .flex_col()
            .w(px(220.))
            .h(relative(1.))
            .bg(t.bg2)
            .border_r_1()
            .border_color(t.border)
            .child(
                div()
                    .px(px(18.))
                    .py(px(16.))
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(t.accent)
                    .child(TITLE),
            )
            .child(div().px(px(18.)).pb(px(10.)).text_size(px(11.)).text_color(t.text_faint).child("GPUI rework · M0"));
        for item in NAV.iter() {
            let id = item.id;
            let active = self.page == id;
            rail = rail.child(
                div()
                    .id(("nav", NAV.iter().position(|n| n.id == id).unwrap_or(0)))
                    .mx(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.accent_soft).text_color(t.accent))
                    .when(!active, |d| d.text_color(t.text_dim).hover(|s| s.bg(t.hover_bg)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.page = id;
                        cx.notify();
                    }))
                    .child(div().w(px(18.)).text_size(px(14.)).child(item.icon))
                    .child(div().text_size(px(14.)).child(item.label)),
            );
        }
        rail.into_any_element()
    }

    fn page_heading(&self, title: &'static str, sub: Option<String>) -> impl IntoElement {
        let t = self.theme.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .pb(px(14.))
            .child(div().text_size(px(24.)).font_weight(FontWeight::BOLD).text_color(t.text).child(title))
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
                .rounded(px(11.))
                .bg(t.bg3)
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
                            .rounded(px(11.))
                            .bg(if active { t.bg4 } else { t.bg3 })
                            .border_1()
                            .border_color(if active { t.border_strong } else { t.border })
                            .cursor_pointer()
                            .hover(|s| s.border_color(t.border_strong))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = Some(id);
                                cx.notify();
                            }))
                            .child(div().text_size(px(10.)).text_color(t.accent).child(badge))
                            .child(
                                div()
                                    .pt(px(4.))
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
            .min_w(px(0.))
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
                        .rounded(px(11.))
                        .bg(t.bg3)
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
            .p(px(22.))
            .child(content)
            .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme.clone();
        let rail = self.render_rail(cx);
        let main = self.render_main(cx);
        div()
            .flex()
            .flex_row()
            .w(relative(1.))
            .h(relative(1.))
            .bg(t.bg)
            .text_color(t.text)
            .child(rail)
            .child(main)
    }
}
