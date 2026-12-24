//! galahub-gpui — native GPUI rework of GalaHub (M0 shell).

mod art;
mod browse;
mod catalog;
mod catalog_filters;
mod discover;
mod home;
mod library;
mod player_bar;
mod prefs;
mod releases;
mod sources_ui;
mod downloads_ui;
mod downloads_service;
mod resolver_host;
mod settings;
mod titles;
mod shell;
mod theme;
mod webview;

use gpui_kit::{
    AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions, point, px,
    size,
};

fn main() {
    // MP2 manual visual check: `--probe [secs]` opens the shell, shows the
    // native mpv child window for N seconds and quits.
    let args: Vec<String> = std::env::args().collect();
    let probe = shell::probe_secs_from_args(&args);

    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(90.), px(70.)),
                size(px(1440.), px(900.)),
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(shell::TITLE.into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let view = cx.new(|cx| shell::AppView::new(cx).with_probe(probe));
        gpui_kit::open_window(options, cx, move |_, _| view).detach_and_log_err(cx);
    });
}
