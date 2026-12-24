//! `resolve_probe` — a manual dev tool that live-exercises the **Movy** resolve
//! and the **NEPU series→episode descent** through a real, off-screen WebView2
//! host, the same way `crates/app/src/resolver_host.rs` does in the app.
//!
//! It is deliberately **not** a test: `cargo test` never runs it, and
//! `cargo check --workspace --all-targets` only type-checks it. It performs real
//! network work (Cloudflare-gated sites) so it must be run by hand.
//!
//! ## Usage
//! ```text
//! cargo run -p galahub-probe -- movy                     # Inception (TMDB id via hub.db key, else 27205)
//! cargo run -p galahub-probe -- movy "The Matrix" 603    # title + explicit TMDB id
//! cargo run -p galahub-probe -- series                   # first card of https://nepu.us/shows
//! cargo run -p galahub-probe -- series <nepu-series-url> # a specific NEPU series page
//! cargo run -p galahub-probe -- all                      # movy then series (default)
//! cargo run -p galahub-probe -- diag                     # Movy seed-fetch CORS/CF diagnostic
//! ```
//!
//! Build/run with the repo toolchain, e.g.:
//! ```text
//! cd /d/GalaHub-GPUI && cargo run -p galahub-probe -- movy
//! ```
//!
//! ## Why it looks the way it does
//! * Movy (movy.sc) and NEPU are Cloudflare-gated: the seed and lane endpoints
//!   answer `403` to a plain client and only clear a **rendered** WebView2. The
//!   hosts here are created **visible but parked at (-32000,-32000)** with
//!   background throttling disabled — mirroring `WebviewHost::build_offscreen`
//!   in `crates/app/src/webview.rs` (WebView2 suspends a hidden view, so
//!   Cloudflare never clears it).
//! * Each source's `INIT_JS` (`movy::INIT_JS` / `nepu::INIT_JS`) is injected at
//!   document start. Movy is resolved with **two** hosts (a seed host and a lane
//!   host) exactly like the app's `ResolverService`, because `movy::resolve_title`
//!   needs a `SeedProvider` and a `LaneFetcher` at once.
//! * WebView2 delivers `evaluate_script_with_callback` replies on the thread's
//!   message loop, so a tiny `PeekMessage`/`DispatchMessage` pump runs while each
//!   eval is outstanding.
//!
//! ## Audio
//! Both `INIT_JS` scripts mute every media element (muted + volume 0) and this
//! probe never spawns mpv, so nothing plays audibly.

fn main() {
    #[cfg(target_os = "windows")]
    imp::run();

    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("[probe] resolve_probe is Windows-only (it drives WebView2)");
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::time::{Duration, Instant};

    use galahub_core::{movy, nepu};

    /// A realistic desktop Chrome UA (matches `galahub_core::nepu::UA`).
    const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

    /// Per-eval timeout for the page transports.
    const EVAL_TIMEOUT: Duration = Duration::from_secs(12);
    /// Navy page background so a reveal never flashes white (cosmetic parity).
    const NAVY_BG: (u8, u8, u8, u8) = (0x0a, 0x0e, 0x17, 0xff);

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        let mode = args.get(1).map(String::as_str).unwrap_or("all");
        match mode {
            "movy" => {
                let query = args.get(2).cloned().unwrap_or_else(|| "Inception".to_string());
                let tmdb = args
                    .get(3)
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .or_else(|| tmdb_id_for(&query))
                    .unwrap_or(27205);
                if let Err(e) = probe_movy(&query, tmdb) {
                    println!("[probe] movy FAILED: {e}");
                }
            }
            "series" => {
                let url = args.get(2).cloned();
                if let Err(e) = probe_series(url.as_deref()) {
                    println!("[probe] series FAILED: {e}");
                }
            }
            "catalog" => {
                if let Err(e) = probe_catalog() {
                    println!("[probe] catalog FAILED: {e}");
                }
            }
            "diag" => diag(),
            "all" | _ => {
                let query = args.get(2).cloned().unwrap_or_else(|| "Inception".to_string());
                let tmdb = args
                    .get(3)
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .or_else(|| tmdb_id_for(&query))
                    .unwrap_or(27205);
                if let Err(e) = probe_movy(&query, tmdb) {
                    println!("[probe] movy FAILED: {e}");
                }
                if let Err(e) = probe_series(None) {
                    println!("[probe] series FAILED: {e}");
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // TMDB id (read-only hub.db lookup, exactly like shell::tmdb_id_for)
    // -----------------------------------------------------------------------

    fn tmdb_id_for(query: &str) -> Option<i64> {
        let path = galahub_core::paths::default_db_path().ok()?;
        let conn = galahub_core::db::open_read_only(&path).ok()?;
        let key = galahub_core::db::settings_get(&conn, "tmdb_api_key")
            .ok()
            .flatten()?;
        galahub_core::posters::tmdb_id_for_title(query, &key)
            .ok()
            .flatten()
    }

    // -----------------------------------------------------------------------
    // Movy
    // -----------------------------------------------------------------------

    fn probe_movy(query: &str, tmdb_id: i64) -> Result<(), String> {
        println!("[probe] movy: two off-screen hosts on {}", movy::SITE);
        let seed_host = Host::build("about:blank", movy::INIT_JS)?;
        let lane_host = Host::build("about:blank", movy::INIT_JS)?;

        // The app only `prepare_site`s the seed host; a lane fetch runs from the
        // lane host's origin, so (unlike the app) the probe clears the lane host
        // too — otherwise its `fetch()` would run from `about:blank`.
        {
            let mut lp = MovySeed { host: &lane_host };
            movy::prepare_site(&mut lp, movy::SITE, movy::READY_TIMEOUT)?;
        }
        println!("[probe] movy: lane host ready");

        let req = movy::MovyRequest {
            tmdb_id,
            media_type: Some("movie".to_string()),
            title: Some(query.to_string()),
            ..Default::default()
        };

        let mut seed_sp = MovySeed { host: &seed_host };
        let mut lane_sp = MovySeed { host: &lane_host };
        let mut lf = ProbeLaneFetcher { sp: &mut lane_sp };

        println!("[probe] movy: resolving tmdbId={tmdb_id} title={query:?}");
        let p = movy::resolve_title(&mut seed_sp, &mut lf, &req, None)?;
        println!(
            "[probe] movy OK lane={} quality={:?} url={}",
            p.resolved.lane, p.quality, p.url
        );
        println!("[probe] movy sources={} subtitles={}", p.resolved.sources.len(), p.resolved.subtitles.len());
        for s in &p.resolved.sources {
            println!("[probe] movy   source q={:?} url={}", s.quality, s.url);
        }
        println!("[probe] movy headers={}", p.headers);
        Ok(())
    }

    /// A one-shot diagnostic: load movy.sc, report the real page location, then
    /// run the seed fetch variant-by-variant so a "Failed to fetch" can be
    /// attributed to a site-side cause (CORS/credentials/CF) rather than guessed.
    fn diag() {
        let host = match Host::build(movy::SITE, movy::INIT_JS) {
            Ok(h) => h,
            Err(e) => {
                println!("[probe] diag build failed: {e}");
                return;
            }
        };
        let mut sp = MovySeed { host: &host };
        match movy::prepare_site(&mut sp, movy::SITE, Duration::from_secs(40)) {
            Ok(()) => println!("[probe] diag page ready"),
            Err(e) => println!("[probe] diag prepare_site err: {e}"),
        }
        for (label, js) in [
            ("href", "location.href"),
            ("title", "document.title"),
            ("bodyLen", "document.body ? document.body.innerText.length : -1"),
        ] {
            match host.eval_sync(js, EVAL_TIMEOUT) {
                Ok(v) => println!("[probe] diag {label}={v}"),
                Err(e) => println!("[probe] diag {label} err={e}"),
            }
        }

        let seed = movy::seed_url(27205);
        let url = serde_json::to_string(&seed).unwrap();
        let js = format!(
            r#"(function(){{
  window.__diag = {{plain:null,cred:null,noheader:null}};
  var u = {url};
  fetch(u).then(function(r){{return r.text().then(function(t){{window.__diag.plain={{s:r.status,b:t.slice(0,160)}}}});}}).catch(function(e){{window.__diag.plain={{err:String(e)}}}});
  fetch(u,{{credentials:'include',headers:{{'Accept':'*/*'}}}}).then(function(r){{return r.text().then(function(t){{window.__diag.cred={{s:r.status,b:t.slice(0,160)}}}});}}).catch(function(e){{window.__diag.cred={{err:String(e)}}}});
  fetch(u,{{headers:{{'Accept':'*/*'}}}}).then(function(r){{return r.text().then(function(t){{window.__diag.noheader={{s:r.status,b:t.slice(0,160)}}}});}}).catch(function(e){{window.__diag.noheader={{err:String(e)}}}});
  return 1;
}})()"#
        );
        if let Err(e) = host.eval_sync(&js, EVAL_TIMEOUT) {
            println!("[probe] diag start err: {e}");
        }
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(500));
            if let Ok(raw) = host.eval_sync("window.__diag", EVAL_TIMEOUT) {
                let v: serde_json::Value =
                    serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
                let done = ["plain", "cred", "noheader"]
                    .iter()
                    .all(|k| v.get(k).map(|x| !x.is_null()).unwrap_or(false));
                if done || !v.is_null() {
                    println!("[probe] diag result {v}");
                    if done {
                        break;
                    }
                }
            }
        }
    }

    /// Adapts a [`Host`] to [`movy::SeedProvider`] (the app's `MovySeed`).
    struct MovySeed<'a> {
        host: &'a Host,
    }

    impl movy::SeedProvider for MovySeed<'_> {
        fn eval_js(&mut self, js: &str) -> Result<String, String> {
            self.host.eval_sync(js, EVAL_TIMEOUT)
        }
        fn navigate(&mut self, url: &str) -> Result<(), String> {
            self.host.load_url(url)
        }
        fn page_title(&mut self) -> Result<String, String> {
            self.host.title()
        }
    }

    /// A [`movy::LaneFetcher`] over a page transport — a copy of the app's
    /// `resolver_host::MovyLaneFetcher` so the probe exercises the same
    /// seed/lane/decrypt sequence.
    struct ProbeLaneFetcher<'a> {
        sp: &'a mut dyn movy::SeedProvider,
    }

    impl movy::LaneFetcher for ProbeLaneFetcher<'_> {
        fn fetch_seed(&mut self, media_id: i64) -> Result<String, String> {
            let seed = movy::fetch_seed_via(self.sp, media_id)?;
            Ok(seed.value().to_string())
        }

        fn fetch_lane(
            &mut self,
            lane: &str,
            req: &movy::MovyRequest,
            seed: &str,
        ) -> Result<Option<(Vec<movy::MovySource>, Vec<movy::MovySubtitle>)>, movy::LaneError> {
            let url = movy::lane_url(lane, req, seed);
            let (status, body) = match movy::fetch_via_page(self.sp, &url, movy::REQ_TIMEOUT) {
                Ok(v) => v,
                Err(e) => return Err(movy::LaneError::new(None, e)),
            };
            if status != 200 {
                return Err(movy::LaneError::new(Some(status), format!("{lane}: HTTP {status}")));
            }
            let plain = movy::decrypt_mvm1(&body, seed, req.tmdb_id as u32)
                .map_err(|e| movy::LaneError::new(None, format!("{lane}: {e}")))?;
            let (sources, subtitles) = movy::parse_sources(&plain)
                .map_err(|e| movy::LaneError::new(None, format!("{lane}: {e}")))?;
            if sources.is_empty() {
                Ok(None)
            } else {
                Ok(Some((sources, subtitles)))
            }
        }
    }

    // -----------------------------------------------------------------------
    // NEPU series → episode descent
    // -----------------------------------------------------------------------

    fn probe_series(explicit_url: Option<&str>) -> Result<(), String> {
        let host = Host::build("about:blank", nepu::INIT_JS)?;
        let base = nepu::DEFAULT_DOMAIN;
        let to = nepu::Timeouts::default();
        let mut nh = NepuHost { host: &host };

        let series_url = match explicit_url {
            Some(u) => u.to_string(),
            None => {
                let listing_url = format!("{base}/shows");
                println!("[probe] nepu: browsing {listing_url}");
                let listing = nepu::browse_with(&mut nh, &listing_url, &to)?;
                println!("[probe] nepu: /shows kind={} cards={}", listing.kind, listing.items.len());
                let item = listing
                    .items
                    .first()
                    .ok_or_else(|| "nepu: /shows returned no cards".to_string())?;
                println!("[probe] nepu: first show card: {:?} -> {}", item.title, item.href);
                item.href.clone()
            }
        };

        println!("[probe] nepu: browsing series page {series_url}");
        let page = nepu::browse_with(&mut nh, &series_url, &to)?;
        println!(
            "[probe] nepu: series kind={} title={:?} streams={} seasons={}",
            page.kind,
            page.title,
            page.streams.len(),
            page.seasons.len()
        );

        // A detail page that exposes a stream directly.
        if let Some(s) = page.streams.first() {
            let sid = s.stream_id.clone();
            println!("[probe] nepu: page exposes a stream directly id={sid} label={:?}", s.label);
            let r = nepu::resolve_with(&mut nh, &sid, &series_url, &to)?;
            println!("[probe] nepu OK (direct) url={}", r.m3u8_url);
            return Ok(());
        }

        // A series page: descend to the first episode that has its own page.
        let ep = page
            .seasons
            .iter()
            .flat_map(|s| s.episodes.iter())
            .find(|e| !e.href.trim().is_empty())
            .cloned()
            .ok_or_else(|| format!("nepu: {series_url} exposed no stream and no episodes"))?;
        println!(
            "[probe] nepu: descending to S{}E{} {:?} -> {}",
            ep.season, ep.episode, ep.title, ep.href
        );
        let ep_page = nepu::browse_with(&mut nh, &ep.href, &to)?;
        println!(
            "[probe] nepu: episode page kind={} streams={}",
            ep_page.kind,
            ep_page.streams.len()
        );
        let stream = ep_page
            .streams
            .first()
            .or_else(|| page.streams.first())
            .ok_or_else(|| format!("nepu: episode page {} exposed no stream", ep.href))?;
        let sid = stream.stream_id.clone();
        let label = stream.label.clone();
        println!("[probe] nepu: episode stream id={sid} label={label:?}");
        let r = nepu::resolve_with(&mut nh, &sid, &ep.href, &to)?;
        println!(
            "[probe] nepu OK (episode S{}E{} label={:?}) url={}",
            ep.season, ep.episode, label, r.m3u8_url
        );
        let head: String = r.manifest.chars().take(80).collect();
        println!("[probe] nepu manifest len={} head={head:?}", r.manifest.len());
        Ok(())
    }

    /// Live-probe the catalog tabs added in wave 1: build each tab's real NEPU
    /// `?filter=<json>` URL (Movies / Series / Cartoons / 4K) and browse it
    /// through the off-screen host, printing one honest line per tab.
    fn probe_catalog() -> Result<(), String> {
        let host = Host::build("about:blank", nepu::INIT_JS)?;
        let to = nepu::Timeouts::default();
        let mut nh = NepuHost { host: &host };
        // The four owner-named tabs (3D is also defined but optional here).
        let wanted = ["movies", "series", "cartoons", "4k", "3d"];
        for tab in nepu::catalog_tabs() {
            if !wanted.contains(&tab.id.as_str()) {
                continue;
            }
            let url = nepu::catalog_url(&tab, &[], 1)?;
            match nepu::browse_with(&mut nh, &url, &to) {
                Ok(page) => {
                    let first = page
                        .items
                        .first()
                        .map(|i| i.title.clone())
                        .unwrap_or_default();
                    println!(
                        "[probe] catalog {} {} -> {} row(s), first: {}",
                        tab.id,
                        url,
                        page.items.len(),
                        first
                    );
                }
                Err(e) => {
                    println!("[probe] catalog {} {} -> ERROR: {}", tab.id, url, e);
                }
            }
        }
        Ok(())
    }

    /// Adapts a [`Host`] to [`nepu::ResolverHost`].
    struct NepuHost<'a> {
        host: &'a Host,
    }

    impl nepu::ResolverHost for NepuHost<'_> {
        fn navigate(&mut self, url: &str) -> Result<(), String> {
            self.host.load_url(url)
        }
        fn eval(&mut self, js: &str, timeout: Duration) -> Result<String, String> {
            self.host.eval_sync(js, timeout)
        }
    }

    // -----------------------------------------------------------------------
    // Off-screen WebView2 host (mirrors crates/app/src/webview.rs::build_offscreen)
    // -----------------------------------------------------------------------

    use std::num::NonZeroIsize;
    use std::sync::mpsc::{self, TryRecvError};

    use raw_window_handle::{
        HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
    };
    use wry::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
    use wry::WebView;

    const PM_REMOVE: u32 = 0x0001;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(isize, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: isize,
        h_icon: isize,
        h_cursor: isize,
        h_br_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsWindow(hwnd: isize) -> i32;
        fn GetDpiForWindow(hwnd: isize) -> u32;
        #[allow(clippy::too_many_arguments)]
        fn CreateWindowExW(
            dw_ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *mut core::ffi::c_void,
        ) -> isize;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn RegisterClassW(wc: *const WndClassW) -> u16;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
    }

    fn scale_from_dpi(dpi: u32) -> f32 {
        if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
    }

    /// A visible top-level popup parked off-screen that hosts a WebView2 child
    /// (the Cloudflare-clearable "hidden" host — see the module docs).
    fn create_offscreen_window() -> isize {
        use std::sync::Once;
        static REG: Once = Once::new();
        const CLASS: &str = "GalaHubProbeResolverOffscreen";
        let class_w: Vec<u16> = CLASS.encode_utf16().chain(std::iter::once(0)).collect();
        let title_w: Vec<u16> = "GalaHub probe resolver"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            REG.call_once(|| {
                let hinst = GetModuleHandleW(std::ptr::null());
                let wc = WndClassW {
                    style: 0,
                    lpfn_wnd_proc: Some(DefWindowProcW),
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: hinst,
                    h_icon: 0,
                    h_cursor: 0,
                    h_br_background: 0,
                    lpsz_menu_name: std::ptr::null(),
                    lpsz_class_name: class_w.as_ptr(),
                };
                RegisterClassW(&wc);
            });
            let hinst = GetModuleHandleW(std::ptr::null());
            // WS_POPUP | WS_CLIPCHILDREN
            let style: u32 = 0x8000_0000 | 0x0200_0000;
            // WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
            let ex: u32 = 0x0000_0080 | 0x0800_0000;
            let hwnd = CreateWindowExW(
                ex,
                class_w.as_ptr(),
                title_w.as_ptr(),
                style,
                -32000,
                -32000,
                100,
                100,
                0,
                0,
                hinst,
                std::ptr::null_mut(),
            );
            if hwnd != 0 {
                let scale = scale_from_dpi(GetDpiForWindow(hwnd));
                let pw = (1024.0 * scale).round() as i32;
                let ph = (768.0 * scale).round() as i32;
                // SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW
                SetWindowPos(hwnd, 0, -32000, -32000, pw, ph, 0x0004 | 0x0010 | 0x0040);
            }
            hwnd
        }
    }

    struct Parent {
        hwnd: isize,
    }

    impl HasWindowHandle for Parent {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let handle = match NonZeroIsize::new(self.hwnd) {
                Some(h) => Win32WindowHandle::new(h),
                None => return Err(HandleError::Unavailable),
            };
            Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
        }
    }

    /// Drain this thread's Win32 message queue (WebView2 delivers eval replies
    /// through it, exactly as the GPUI event loop does in the app).
    fn pump_messages() {
        unsafe {
            let mut msg: Msg = std::mem::zeroed();
            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// One off-screen WebView2 host.
    struct Host {
        // Declared first so the WebView2 controller is destroyed before the
        // parent popup HWND during drop.
        view: WebView,
    }

    impl Host {
        fn build(url: &str, init_js: &str) -> Result<Self, String> {
            let popup = create_offscreen_window();
            if popup == 0 {
                return Err("CreateWindowExW failed for the off-screen popup".to_string());
            }
            if unsafe { IsWindow(popup) } == 0 {
                return Err("off-screen popup HWND is not a window".to_string());
            }
            let scale = scale_from_dpi(unsafe { GetDpiForWindow(popup) });
            let pid = Parent { hwnd: popup };
            let bounds = wry::Rect {
                position: Position::Physical(PhysicalPosition::new(0, 0)),
                size: Size::Physical(PhysicalSize::new(
                    (1024.0 * scale).round() as u32,
                    (768.0 * scale).round() as u32,
                )),
            };
            let view = wry::WebViewBuilder::new()
                .with_url(url)
                .with_bounds(bounds)
                .with_background_color(NAVY_BG)
                .with_visible(true)
                .with_background_throttling(wry::BackgroundThrottlingPolicy::Disabled)
                .with_user_agent(UA)
                .with_initialization_script(init_js)
                .build_as_child(&pid)
                .map_err(|e| format!("WebView2 build_as_child failed: {e:?}"))?;
            Ok(Self { view })
        }

        /// Evaluate `js` and return its JSON-serialized result, pumping messages
        /// until WebView2 delivers the reply (or `timeout` elapses).
        fn eval_sync(&self, js: &str, timeout: Duration) -> Result<String, String> {
            let (tx, rx) = mpsc::channel::<String>();
            self.view
                .evaluate_script_with_callback(js, move |s| {
                    let _ = tx.send(s);
                })
                .map_err(|e| format!("evaluate_script_with_callback failed: {e:?}"))?;
            let start = Instant::now();
            loop {
                pump_messages();
                match rx.try_recv() {
                    Ok(s) => return Ok(s),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        return Err("eval callback channel dropped".to_string());
                    }
                }
                if start.elapsed() >= timeout {
                    return Err(format!("eval timed out after {}ms", timeout.as_millis()));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn load_url(&self, url: &str) -> Result<(), String> {
            self.view.load_url(url).map_err(|e| format!("load_url failed: {e:?}"))
        }

        fn title(&self) -> Result<String, String> {
            let raw = self.eval_sync("document.title", Duration::from_secs(5))?;
            Ok(serde_json::from_str::<String>(&raw)
                .unwrap_or_else(|_| raw.trim_matches('"').to_string()))
        }
    }
}
