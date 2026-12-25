//! `webview` — SRC1: the wry / WebView2 child host for the GPUI shell.
//!
//! Mirrors the Perseus `canvas.rs` pattern (`E:/Perseus/crates/app/src/canvas.rs`):
//! a native `WebView2` is created **as a child of the GPUI top-level window's
//! Win32 HWND** via [`wry::WebViewBuilder::build_as_child`], positioned with a
//! logical rect that this module turns into a `GetDpiForWindow`-scaled physical
//! rect so it tracks the GPUI client area on every resize, and hidden at creation
//! so it can never cover UI paint until [`WebviewHost::show`] reveals it.
//!
//! ## Ownership — no leaks
//! Unlike Perseus's `canvas.rs` (which leaks a raw `*const WebView` for its IPC
//! closure to re-enter), this host **owns** the single-owner, `!Clone`
//! [`wry::WebView`] inside a `RefCell<Option<…>>`. The core `mpv_window.rs`
//! reference is the same idea for the mpv child. The page→host IPC closure is
//! supplied by the caller ([`WebviewOpts::ipc`]) and never needs a second
//! webview handle, so nothing has to be leaked and [`Drop`] tears the view down
//! cleanly.
//!
//! ## Threading — create on the GPUI main thread
//! On Windows `wry`/WebView2 must be created on the thread that owns the window
//! message pump; the child is parented to the GPUI HWND and shares its message
//! loop. [`WebviewHost::build`] is therefore aliased **`create_on_main_thread`**:
//! call it from within a GPUI window callback (e.g. `AppView::render` /
//! `on_window_resized`), never from a background executor. [`wry::WebView`] is
//! `!Send`/`!Sync`, so a [`WebviewHost`] is single-thread — keep it in the
//! main-thread view, not behind a `Send` bound.
//!
//! ## Capabilities
//! This is a plain page host: **no custom protocol**, and **no shell/fs
//! capability** is granted (wry exposes no such toggle — we simply add none), so
//! loaded source pages cannot touch the local filesystem or open OS targets.
//! DevTools are **off unless [`WebviewOpts::debug`]**. A configurable user-agent
//! ([`WebviewOpts::user_agent`]) lets source pages be fetched as a normal browser.

#![allow(dead_code)] // API completed ahead of its SRC1 shell caller (M3/M4 batch).

/// Slim icon-only rail width (logical px) — mirrors `theme::RAIL_W` and the
/// core `mpv_window::RAIL_W`.
pub const RAIL_W: f32 = 64.0;
/// Page top strip height (logical px) — mirrors the `h(px(54.))` top bar in
/// `shell.rs` and core `mpv_window::TOP_STRIP_H`.
pub const TOP_STRIP_H: f32 = 54.0;

/// Navy page background (`theme::Theme::navy().bg`, `0x0a0e17`) as RGBA — the
/// colour the WebView2 is painted before first content, so the reveal never
/// flashes white against the navy shell.
pub const NAVY_BG: (u8, u8, u8, u8) = (0x0a, 0x0e, 0x17, 0xff);

/// A rectangle in **logical** pixels, relative to the parent window's client
/// area. Physical conversion happens in `set_bounds` via the parent DPI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    /// Whole-pixel edges at DPI `scale`, never degenerate (min 1×1): a 0-size
    /// WebView2 rect is invalid.
    pub fn to_physical(self, scale: f32) -> (i32, i32, i32, i32) {
        let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        (
            (self.x * s).round() as i32,
            (self.y * s).round() as i32,
            ((self.w * s).round() as i32).max(1),
            ((self.h * s).round() as i32).max(1),
        )
    }
}

/// A page→host IPC handler: receives the body of each
/// `window.ipc.postMessage(...)` the page sends.
pub type IpcHandler = Box<dyn Fn(String) + 'static>;

/// Options for [`WebviewHost::build`]. `Default` is the safe, hidden, navy host
/// with no user-agent override, no init script, no IPC and DevTools off.
pub struct WebviewOpts {
    /// User-agent for source pages (e.g. a desktop Chrome string so sites serve
    /// their full page). `None` = WebView2 default.
    pub user_agent: Option<String>,
    /// Script injected at document start in every frame. `None` = none.
    pub init_script: Option<String>,
    /// Page→host message handler. `None` = IPC bridge disabled (the page's
    /// `window.ipc` calls are simply dropped).
    pub ipc: Option<IpcHandler>,
    /// Enable WebView2 DevTools (`F12`/right-click inspect) — **off by default**.
    pub debug: bool,
    /// Background colour (RGBA) painted before content; defaults to [`NAVY_BG`].
    pub background: (u8, u8, u8, u8),
    /// Create the child visible. Default `false`: created hidden and revealed by
    /// [`WebviewHost::show`] once the shell has painted the frame.
    pub visible: bool,
}

impl Default for WebviewOpts {
    fn default() -> Self {
        Self {
            user_agent: None,
            init_script: None,
            ipc: None,
            debug: false,
            background: NAVY_BG,
            visible: false,
        }
    }
}

/// DPI factor from a raw `GetDpiForWindow` value (96 dpi == 1.0). A zero/void
/// DPI reads as 1.0. Pure so it is unit-testable without a live window.
pub fn scale_from_dpi(dpi: u32) -> f32 {
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// The page **content rect** (logical px) inside a client area of
/// `client_w × client_h` at DPI `scale`: right of the 64px rail, below the 54px
/// top strip, full remaining height — the same rail/top offsets as
/// `mpv_window::video_rect`, minus the bottom player-bar reserve (a source page
/// runs the full content height). Degenerate sizes clamp to a zero extent.
pub fn content_rect(client_w: f32, client_h: f32, scale: f32) -> Rect {
    let rail = RAIL_W * scale;
    let top = TOP_STRIP_H * scale;
    Rect {
        x: rail,
        y: top,
        w: (client_w - rail).max(0.0),
        h: (client_h - top).max(0.0),
    }
}

/// Clamp an arbitrary logical `rect` into the page content area for a
/// `client_w × client_h` client at `scale` — the caller's fake/oversized rect
/// can never spill under the rail/top strip or past the client edges, and the
/// result is never negative in width/height.
pub fn clamp_to_content(rect: Rect, client_w: f32, client_h: f32, scale: f32) -> Rect {
    let content = content_rect(client_w, client_h, scale);
    let x = rect.x.max(content.x);
    let y = rect.y.max(content.y);
    let right = (rect.x + rect.w).min(content.x + content.w);
    let bottom = (rect.y + rect.h).min(content.y + content.h);
    Rect {
        x,
        y,
        w: (right - x).max(0.0),
        h: (bottom - y).max(0.0),
    }
}

#[cfg(target_os = "linux")]
#[path = "webview_linux.rs"]
mod webview_linux;

#[cfg(target_os = "windows")]
mod platform {
    use super::{Rect, WebviewOpts, scale_from_dpi};
    use std::cell::{Cell, RefCell};
    use std::num::NonZeroIsize;
    use std::rc::Rc;

    use raw_window_handle::{
        HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
    };
    use wry::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
    use wry::{PageLoadEvent, WebView, WebViewBuilder};

    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsWindow(hwnd: isize) -> i32;
        fn GetDpiForWindow(hwnd: isize) -> u32;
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
        fn DestroyWindow(hwnd: isize) -> i32;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn GetModuleHandleW(name: *const u16) -> isize;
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

    /// Off-screen **visible** top-level popup that hosts an "offscreen" resolver
    /// WebView2 (Cloudflare's managed challenge needs a rendered webview; WebView2
    /// suspends rendering for a hidden one — verified in the Tauri resolver).
    /// WS_POPUP | WS_CLIPCHILDREN, 1024x768 logical, parked at (-32000, -32000).
    fn create_offscreen_window() -> isize {
        use std::sync::Once;
        static REG: Once = Once::new();
        const CLASS: &str = "GalaHubResolverOffscreen";
        let class_w: Vec<u16> = CLASS.encode_utf16().chain(std::iter::once(0)).collect();
        let title_w: Vec<u16> = "GalaHub resolver".encode_utf16().chain(std::iter::once(0)).collect();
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
                let scale = dpi_for(hwnd);
                let pw = (1024.0 * scale).round() as i32;
                let ph = (768.0 * scale).round() as i32;
                // SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW
                SetWindowPos(hwnd, 0, -32000, -32000, pw, ph, 0x0004 | 0x0010 | 0x0040);
            }
            hwnd
        }
    }

    /// Newtype so the raw HWND can be handed to wry as a `HasWindowHandle`.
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

    fn dpi_for(hwnd: isize) -> f32 {
        scale_from_dpi(unsafe { GetDpiForWindow(hwnd) })
    }

    /// Logical rect → a `wry::Rect` in **physical** px, scaled by the parent
    /// window's current DPI. Passing a `Physical` rect means wry's own
    /// `to_physical` is the identity here, so there is no double-scaling.
    fn rect_to_wry(parent_hwnd: isize, rect: Rect) -> wry::Rect {
        let (x, y, w, h) = rect.to_physical(dpi_for(parent_hwnd));
        wry::Rect {
            position: Position::Physical(PhysicalPosition::new(x, y)),
            size: Size::Physical(PhysicalSize::new(w as u32, h as u32)),
        }
    }

    /// The SRC1 WebView2 child host. Owns the single-owner `wry::WebView`
    /// (nothing is leaked); dropping it closes WebView2 and destroys the child
    /// HWND. `!Send`/`!Sync` — lives on the GPUI main thread.
    pub struct WebviewHost {
        view: RefCell<Option<WebView>>,
        parent_hwnd: isize,
        rect: Cell<Rect>,
        page_loads: Rc<Cell<u64>>,
        visible: Cell<bool>,
        /// Off-screen popup HWND that hosts this view when built with
        /// [`WebviewHost::build_offscreen`]; `0` for an in-window child host.
        offscreen: Cell<isize>,
    }

    impl WebviewHost {
        /// Create the hidden (or [`WebviewOpts::visible`]) WebView2 child under
        /// `parent_hwnd` at logical `rect`, loading `url`.
        ///
        /// **`create_on_main_thread`**: must be called on the GPUI main thread
        /// (the thread that pumps the window's messages), e.g. from a GPUI window
        /// callback — never a background executor. See the module docs.
        #[doc(alias = "create_on_main_thread")]
        pub fn build(
            parent_hwnd: isize,
            rect: Rect,
            url: &str,
            opts: WebviewOpts,
        ) -> Result<Self, String> {
            if parent_hwnd == 0 || unsafe { IsWindow(parent_hwnd) } == 0 {
                return Err(format!("parent hwnd {parent_hwnd:#x} is not a window"));
            }

            let visible = opts.visible;
            let background = opts.background;
            let debug = opts.debug;
            let page_loads = Rc::new(Cell::new(0u64));
            let counter = page_loads.clone();

            let parent = Parent { hwnd: parent_hwnd };
            let bounds = rect_to_wry(parent_hwnd, rect);

            let mut builder = WebViewBuilder::new()
                .with_url(url)
                .with_bounds(bounds)
                .with_background_color(background)
                .with_visible(visible)
                .with_background_throttling(wry::BackgroundThrottlingPolicy::Disabled)
                .with_devtools(debug)
                .with_on_page_load_handler(move |event, _url| {
                    if matches!(event, PageLoadEvent::Finished) {
                        counter.set(counter.get() + 1);
                    }
                });
            if let Some(ua) = opts.user_agent {
                builder = builder.with_user_agent(ua);
            }
            if let Some(script) = opts.init_script {
                builder = builder.with_initialization_script(script);
            }
            if let Some(ipc) = opts.ipc {
                builder = builder.with_ipc_handler(move |req: wry::http::Request<String>| {
                    ipc(req.body().clone());
                });
            }

            let webview = builder
                .build_as_child(&parent)
                .map_err(|e| format!("WebView2 build_as_child failed: {e:?}"))?;

            Ok(Self {
                view: RefCell::new(Some(webview)),
                parent_hwnd,
                rect: Cell::new(rect),
                page_loads,
                visible: Cell::new(visible),
                offscreen: Cell::new(0),
            })
        }

        /// Build the view inside a **visible but off-screen** 1024x768 popup
        /// window instead of the app's client area. Resolver pages that sit
        /// behind a Cloudflare managed challenge (NEPU, Movy) only clear it in a
        /// rendered WebView2: WebView2 suspends rendering for a hidden view, so
        /// `with_visible(false)` sticks on "Just a moment…" forever. A visible
        /// popup parked at (-32000, -32000) renders while staying out of the
        /// user's way. The popup is destroyed with the host.
        ///
        /// Must be called on the GPUI main thread, like [`WebviewHost::build`].
        #[doc(alias = "create_on_main_thread")]
        pub fn build_offscreen(url: &str, opts: WebviewOpts) -> Result<Self, String> {
            let popup = create_offscreen_window();
            if popup == 0 {
                return Err("CreateWindowExW failed for the off-screen resolver window".to_string());
            }
            let mut o = opts;
            o.visible = true;
            let rect = Rect { x: 0.0, y: 0.0, w: 1024.0, h: 768.0 };
            let host = match Self::build(popup, rect, url, o) {
                Ok(h) => h,
                Err(e) => {
                    unsafe {
                        DestroyWindow(popup);
                    }
                    return Err(e);
                }
            };
            host.offscreen.set(popup);
            Ok(host)
        }

        /// The off-screen popup HWND hosting this view, or `0` when the view is
        /// an in-window child host.
        pub fn offscreen_hwnd(&self) -> isize {
            self.offscreen.get()
        }

        fn with_view<T>(
            &self,
            f: impl FnOnce(&WebView) -> Result<T, String>,
        ) -> Result<T, String> {
            match self.view.borrow().as_ref() {
                Some(view) => f(view),
                None => Err("webview is not hosted (already torn down)".to_string()),
            }
        }

        /// Run `js` in the page.
        pub fn eval(&self, js: &str) -> Result<(), String> {
            self.with_view(|v| {
                v.evaluate_script(js)
                    .map_err(|e| format!("evaluate_script failed: {e:?}"))
            })
        }

        /// Run `js` in the page and deliver its **JSON-serialized** result to
        /// `callback` later (WebView2 `evaluate_script_with_callback`).
        ///
        /// This is the non-blocking half of the resolver transport (A2-01): the
        /// call returns as soon as the script is queued; WebView2 invokes
        /// `callback` on the thread that owns the webview message loop (the GPUI
        /// main thread) once the pump next dispatches. The caller must therefore
        /// **not** block that thread waiting for the reply — route the callback
        /// into a channel and let a worker block instead (see
        /// [`crate::resolver_host::PageBridge`]).
        ///
        /// Exception handling: wry ignores a thrown exception on WebView2 before
        /// 121.0.2277.86 and delivers an empty string; wrap the expression in a
        /// `try/catch` that *returns* the value/error so the result survives as a
        /// real JSON payload.
        pub fn eval_with_callback(
            &self,
            js: &str,
            callback: impl Fn(String) + Send + 'static,
        ) -> Result<(), String> {
            self.with_view(|v| {
                v.evaluate_script_with_callback(js, callback)
                    .map_err(|e| format!("evaluate_script_with_callback failed: {e:?}"))
            })
        }

        /// Navigate the hosted view to `url`.
        pub fn load_url(&self, url: &str) -> Result<(), String> {
            self.with_view(|v| v.load_url(url).map_err(|e| format!("load_url failed: {e:?}")))
        }

        /// Move/resize the child to logical `rect`, scaled by the parent window's
        /// current DPI (`GetDpiForWindow`) so the WebView2 tracks the GPUI client
        /// area across moves and DPI changes.
        pub fn set_bounds(&self, parent_hwnd: isize, rect: Rect) -> Result<(), String> {
            self.rect.set(rect);
            let bounds = rect_to_wry(parent_hwnd, rect);
            self.with_view(|v| {
                v.set_bounds(bounds)
                    .map_err(|e| format!("WebView2 set_bounds failed: {e:?}"))
            })
        }

        fn set_visible(&self, visible: bool) -> Result<(), String> {
            let result = self.with_view(|v| {
                v.set_visible(visible)
                    .map_err(|e| format!("set_visible failed: {e:?}"))
            });
            if result.is_ok() {
                self.visible.set(visible);
            }
            result
        }

        /// Reveal the child (raise it over GPUI-painted content).
        pub fn show(&self) -> Result<(), String> {
            self.set_visible(true)
        }

        /// Hide the child so it cannot cover the UI.
        pub fn hide(&self) -> Result<(), String> {
            self.set_visible(false)
        }

        /// The visibility this host last set (not read back from win32).
        pub fn is_visible(&self) -> bool {
            self.visible.get()
        }

        /// The parent HWND the child was created under.
        pub fn parent_hwnd(&self) -> isize {
            self.parent_hwnd
        }

        /// The logical rect last handed to [`WebviewHost::set_bounds`].
        pub fn rect(&self) -> Rect {
            self.rect.get()
        }

        /// Number of page loads observed as finished (`on_page_load`
        /// `Finished` events) since this host was built.
        pub fn page_loads(&self) -> u64 {
            self.page_loads.get()
        }

        /// Whether the page has finished loading at least once.
        pub fn loaded(&self) -> bool {
            self.page_loads.get() > 0
        }

        /// Clear WebView2 browsing data (cookies, cache, local storage) for this
        /// profile. Async on the WebView2 side; returns once the request is queued.
        pub fn clear_browsing_data(&self) -> Result<(), String> {
            self.with_view(|v| {
                v.clear_all_browsing_data()
                    .map_err(|e| format!("clear_all_browsing_data failed: {e:?}"))
            })
        }

        /// The child HWND hosting this WebView2 (wry's `WebViewExtWindows::hwnd`),
        /// or `0` when the view has been torn down / is not hosted.
        ///
        /// Used by the resolver message pump (A2-02) to restrict
        /// `PeekMessageW` to *this* webview's window tree instead of draining the
        /// whole thread queue (which steals GPUI's own input/paint messages). The
        /// returned HWND is wry's controller/child window; callers that need the
        /// full tree enumerate its descendants via `EnumChildWindows`.
        pub fn child_hwnd(&self) -> isize {
            match self.view.borrow().as_ref() {
                Some(view) => {
                    use wry::WebViewExtWindows as _;
                    view.hwnd().0 as isize
                }
                None => 0,
            }
        }
    }

    impl Drop for WebviewHost {
        fn drop(&mut self) {
            // Drop the wry::WebView in place: wry closes the WebView2 controller
            // and destroys its child HWND. Nothing is leaked, no HWND outlives the
            // host, and no second (leaked) handle lingers as in the Perseus spike.
            let _ = self.view.borrow_mut().take();
            let popup = self.offscreen.get();
            if popup != 0 {
                unsafe {
                    DestroyWindow(popup);
                }
                self.offscreen.set(0);
            }
        }
    }
}

#[allow(unused_imports)] // re-exported for the shell caller (SRC1 batch)
#[cfg(target_os = "windows")]
pub use platform::WebviewHost;

#[cfg(target_os = "linux")]
mod platform {
    //! Linux backend: a CDP-driven off-screen Chromium host (see
    //! [`crate::webview::webview_linux`]). Same public API as the Windows
    //! WebView2 host, so no caller needs a `cfg`.
    pub use super::webview_linux::WebviewHost;
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod platform {
    use super::{Rect, WebviewOpts};

    const NOT_WINDOWS: &str = "WebView2 host is implemented on Windows only";

    /// Non-Windows stub: the WebView2 child host is a Win32/WebView2 feature.
    pub struct WebviewHost {
        _private: (),
    }

    impl WebviewHost {
        pub fn build(
            _parent_hwnd: isize,
            _rect: Rect,
            _url: &str,
            _opts: WebviewOpts,
        ) -> Result<Self, String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn build_offscreen(_url: &str, _opts: WebviewOpts) -> Result<Self, String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn offscreen_hwnd(&self) -> isize {
            0
        }
        pub fn eval(&self, _js: &str) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn eval_with_callback(
            &self,
            _js: &str,
            _callback: impl Fn(String) + Send + 'static,
        ) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn load_url(&self, _url: &str) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn set_bounds(&self, _parent_hwnd: isize, _rect: Rect) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn show(&self) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn hide(&self) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn is_visible(&self) -> bool {
            false
        }
        pub fn parent_hwnd(&self) -> isize {
            0
        }
        pub fn rect(&self) -> Rect {
            Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 }
        }
        pub fn page_loads(&self) -> u64 {
            0
        }
        pub fn loaded(&self) -> bool {
            false
        }
        pub fn clear_browsing_data(&self) -> Result<(), String> {
            Err(NOT_WINDOWS.to_string())
        }
        pub fn child_hwnd(&self) -> isize {
            0
        }
    }
}

#[allow(unused_imports)] // re-exported for the shell caller (SRC1 batch)
#[cfg(not(target_os = "windows"))]
pub use platform::WebviewHost;

/// Pure player-control *model* — the state and geometry for the owner's playback
/// feedback (items 7/8/9). No GPUI, no win32, no I/O: every item here is a value
/// the shell can unit-test in isolation and wire in wave 2 (`shell.rs`).
///
/// The public surface wave 2 consumes:
///  * [`player_ctrl::PlayerSessionGate`] — item 7, the double-load guard.
///  * [`player_ctrl::PlayerView`] / [`player_ctrl::WindowMode`] / [`player_ctrl::PlayerLayout`]
///    — item 8, the fit/fill/pip/fullscreen rect maths.
///  * [`player_ctrl::PlayerPrefs`] — item 8, volume/mute/speed/subtitles/tracks.
///  * [`player_ctrl::controls_visible`] — item 8, the auto-hide rule.
///  * [`player_ctrl::PlayerLocationState`] / [`player_ctrl::PlayerLocation`] —
///    item 9, the route-change "Now playing" mini-pill state machine.
pub mod player_ctrl {
    #![allow(dead_code)] // consumed by the wave-2 shell wiring (not landed yet)

    use std::time::{Duration, Instant};

    /// Fallback video aspect when mpv has not reported one yet (16:9).
    pub const DEFAULT_ASPECT: f32 = 16.0 / 9.0;
    /// Volume floor/ceiling (mpv allows up to 130 for a software boost).
    pub const VOLUME_MIN: f32 = 0.0;
    pub const VOLUME_MAX: f32 = 130.0;
    /// One click of a volume `±` button.
    pub const VOLUME_STEP: f32 = 5.0;
    /// The discrete playback speeds the speed control cycles through.
    pub const SPEEDS: [f32; 7] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
    /// Picture-in-Picture child-window size (logical px) and its corner margin.
    pub const PIP_W: f32 = 360.0;
    pub const PIP_H: f32 = 202.0;
    pub const PIP_MARGIN: f32 = 16.0;
    /// Controls auto-hide after this long with no pointer movement while playing.
    pub const CONTROLS_HIDE_AFTER: Duration = Duration::from_millis(2500);
    /// Same-target re-requests inside this window are collapsed (item 7).
    pub const DUPLICATE_WINDOW: Duration = Duration::from_millis(1500);

    fn sane_scale(s: f32) -> f32 {
        if s.is_finite() && s > 0.0 { s } else { 1.0 }
    }

    // ─────────────────────────── item 7: double-play gate ───────────────────

    /// The decision from [`PlayerSessionGate::request`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Decision {
        /// Load the target (a new session, a replace, or an intentional replay).
        Start,
        /// Drop the request: the same target is already loading or just started.
        IgnoreDuplicate,
    }

    /// Item 7 — a pure guard against double-loading the same target on top of
    /// itself (which spawned two mpv sessions). `request` collapses a repeated
    /// `target` while it is `loading` **or** within [`DUPLICATE_WINDOW`] of the
    /// last start; a *different* target always Starts (it replaces the current
    /// one). The clock is injected via [`PlayerSessionGate::request_at`] so the
    /// window is testable without sleeps.
    #[derive(Debug)]
    pub struct PlayerSessionGate {
        current_target: Option<String>,
        last_start: Instant,
        loading: bool,
    }

    impl Default for PlayerSessionGate {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlayerSessionGate {
        pub fn new() -> Self {
            Self { current_target: None, last_start: Instant::now(), loading: false }
        }

        /// [`Self::request_at`] against the real clock.
        pub fn request(&mut self, target: &str) -> Decision {
            self.request_at(target, Instant::now())
        }

        /// The debounced request decision at an explicit instant.
        pub fn request_at(&mut self, target: &str, now: Instant) -> Decision {
            let same = self.current_target.as_deref() == Some(target);
            if same {
                let within = now.saturating_duration_since(self.last_start) < DUPLICATE_WINDOW;
                if self.loading || within {
                    return Decision::IgnoreDuplicate;
                }
            }
            self.current_target = Some(target.to_string());
            self.last_start = now;
            self.loading = true;
            Decision::Start
        }

        /// Playback actually began: clear the `loading` flag so a genuine replay
        /// after the window is allowed.
        pub fn on_loaded(&mut self) {
            self.loading = false;
        }

        /// Playback stopped / session gone: forget the target entirely.
        pub fn on_stopped(&mut self) {
            self.current_target = None;
            self.loading = false;
        }

        /// Whether a target is currently associated with this gate.
        pub fn is_active(&self) -> bool {
            self.current_target.is_some()
        }

        /// The target currently gated, if any.
        pub fn current_target(&self) -> Option<&str> {
            self.current_target.as_deref()
        }

        /// Whether the current target is still being loaded (not yet `on_loaded`).
        pub fn is_loading(&self) -> bool {
            self.loading
        }
    }

    // ─────────────────────────── item 8: layout + rects ─────────────────────

    /// The chrome metrics the video rect is inset by (logical px). Defaults
    /// mirror `webview::RAIL_W/TOP_STRIP_H` and `mpv_window::BAR_RESERVE_H`.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct PlayerLayout {
        pub rail_w: f32,
        pub top_strip_h: f32,
        pub bar_h: f32,
    }

    impl Default for PlayerLayout {
        fn default() -> Self {
            Self { rail_w: super::RAIL_W, top_strip_h: super::TOP_STRIP_H, bar_h: 72.0 }
        }
    }

    /// A rectangle in **physical** px, relative to the client area.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct VideoRect {
        pub x: f32,
        pub y: f32,
        pub w: f32,
        pub h: f32,
    }

    impl VideoRect {
        /// Whole-pixel edges for `MoveWindow`; never degenerate (min 1×1).
        pub fn to_pixels(self) -> (i32, i32, i32, i32) {
            (
                self.x.round() as i32,
                self.y.round() as i32,
                (self.w.round() as i32).max(1),
                (self.h.round() as i32).max(1),
            )
        }

        /// The overlap of two rects (zero-width/height, never negative).
        pub fn intersect(self, o: VideoRect) -> VideoRect {
            let x = self.x.max(o.x);
            let y = self.y.max(o.y);
            let right = (self.x + self.w).min(o.x + o.w);
            let bottom = (self.y + self.h).min(o.y + o.h);
            VideoRect { x, y, w: (right - x).max(0.0), h: (bottom - y).max(0.0) }
        }
    }

    /// The page **content area** (physical px): right of the rail, below the top
    /// strip, above the bar reserve. `client_*` are the *logical* client size.
    pub fn content_area(
        client_w: f32,
        client_h: f32,
        scale: f32,
        layout: PlayerLayout,
    ) -> VideoRect {
        let s = sane_scale(scale);
        let rail = layout.rail_w * s;
        let top = layout.top_strip_h * s;
        let bar = layout.bar_h * s;
        VideoRect {
            x: rail,
            y: top,
            w: (client_w * s - rail).max(0.0),
            h: (client_h * s - top - bar).max(0.0),
        }
    }

    /// Letterbox (`Fit`): the largest `aspect` rect that fits *inside* `area`,
    /// centred. Width/height match the source; the surrounding area is page.
    fn letterbox(area: VideoRect, aspect: f32) -> VideoRect {
        if area.w <= 0.0 || area.h <= 0.0 {
            return VideoRect { x: area.x, y: area.y, w: area.w.max(0.0), h: area.h.max(0.0) };
        }
        let a = if aspect.is_finite() && aspect > 0.0 { aspect } else { DEFAULT_ASPECT };
        let area_a = area.w / area.h;
        // Contain: fill the tighter axis, shrink the other.
        let (w, h) = if area_a > a { (area.h * a, area.h) } else { (area.w, area.w / a) };
        VideoRect { x: area.x + (area.w - w) / 2.0, y: area.y + (area.h - h) / 2.0, w, h }
    }

    /// Cover (`Fill`): the smallest `aspect` rect that covers `area`, centred —
    /// it overflows on the cropped axis (the caller clips it, e.g. via
    /// [`VideoRect::intersect`] with the content area, or mpv `panscan`).
    fn cover(area: VideoRect, aspect: f32) -> VideoRect {
        if area.w <= 0.0 || area.h <= 0.0 {
            return VideoRect { x: area.x, y: area.y, w: area.w.max(0.0), h: area.h.max(0.0) };
        }
        let a = if aspect.is_finite() && aspect > 0.0 { aspect } else { DEFAULT_ASPECT };
        let area_a = area.w / area.h;
        // Cover: fill the fuller axis, overflow the other.
        let (w, h) = if area_a > a { (area.w, area.w / a) } else { (area.h * a, area.h) };
        VideoRect { x: area.x + (area.w - w) / 2.0, y: area.y + (area.h - h) / 2.0, w, h }
    }

    /// The window layout mode (fullscreen is a separate toggle on [`PlayerView`]).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WindowMode {
        /// Default: the child fills the content area (mpv letterboxes internally).
        Windowed,
        /// Letterbox the child to the source aspect inside the content area.
        Fit,
        /// Grow the child to cover the content area (crop the overflow axis).
        Fill,
        /// A small fixed 360×202 corner child, bottom-right of the content area.
        Pip,
    }

    /// Item 8 — the player view: a [`WindowMode`] plus a fullscreen toggle. The
    /// `fullscreen` flag, when set, overrides the mode: the video covers the whole
    /// window (rail/top strip included) and controls become an overlay.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct PlayerView {
        pub mode: WindowMode,
        pub fullscreen: bool,
    }

    impl Default for PlayerView {
        fn default() -> Self {
            Self::windowed()
        }
    }

    impl PlayerView {
        pub fn windowed() -> Self {
            Self { mode: WindowMode::Windowed, fullscreen: false }
        }

        /// Set the window mode (a fullscreen toggle is independent of it).
        pub fn set_mode(&mut self, mode: WindowMode) {
            self.mode = mode;
        }

        pub fn toggle_fullscreen(&mut self) {
            self.fullscreen = !self.fullscreen;
        }

        /// Flip between [`WindowMode::Fit`] and [`WindowMode::Fill`] (any other
        /// mode becomes `Fill` first).
        pub fn toggle_fit_fill(&mut self) {
            self.mode = match self.mode {
                WindowMode::Fill => WindowMode::Fit,
                _ => WindowMode::Fill,
            };
        }

        /// The video child rect (physical px). `client_*` are the *logical* client
        /// size; `aspect` is `None` until mpv reports one (falls back to 16:9).
        pub fn video_rect(
            &self,
            client_w: f32,
            client_h: f32,
            scale: f32,
            aspect: Option<f32>,
            layout: PlayerLayout,
        ) -> VideoRect {
            let s = sane_scale(scale);
            if self.fullscreen {
                return VideoRect {
                    x: 0.0,
                    y: 0.0,
                    w: (client_w * s).max(0.0),
                    h: (client_h * s).max(0.0),
                };
            }
            let area = content_area(client_w, client_h, s, layout);
            match self.mode {
                WindowMode::Windowed => area,
                WindowMode::Fit => letterbox(area, aspect.unwrap_or(DEFAULT_ASPECT)),
                WindowMode::Fill => cover(area, aspect.unwrap_or(DEFAULT_ASPECT)),
                WindowMode::Pip => {
                    let w = PIP_W * s;
                    let h = PIP_H * s;
                    let m = PIP_MARGIN * s;
                    let pw = w.min(area.w.max(0.0));
                    let ph = h.min(area.h.max(0.0));
                    VideoRect {
                        x: (area.x + area.w - pw - m).max(area.x),
                        y: (area.y + area.h - ph - m).max(area.y),
                        w: pw,
                        h: ph,
                    }
                }
            }
        }

        /// Item 8 — auto-hidden controls: hide after [`CONTROLS_HIDE_AFTER`] of
        /// idle while playing; always up while paused; nothing while stopped.
        pub fn controls_visible(&self, playing: bool, paused: bool, mouse_idle: Duration) -> bool {
            controls_visible(playing, paused, mouse_idle)
        }
    }

    /// Item 8 — the free auto-hide rule (same as [`PlayerView::controls_visible`]).
    pub fn controls_visible(playing: bool, paused: bool, mouse_idle: Duration) -> bool {
        if !playing {
            return false;
        }
        if paused {
            return true;
        }
        mouse_idle < CONTROLS_HIDE_AFTER
    }

    // ─────────────────────────── item 8: prefs ──────────────────────────────

    /// Item 8 — the player settings (`⚙` panel state). `volume` is `0..=130`,
    /// `speed` is one of [`SPEEDS`]; [`PlayerPrefs::clamp`]/[`PlayerPrefs::validate`]
    /// keep it well-formed.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct PlayerPrefs {
        pub volume: f32,
        pub muted: bool,
        pub speed: f32,
        pub subtitles: bool,
        pub audio_track: Option<u32>,
        pub subtitle_track: Option<u32>,
    }

    impl Default for PlayerPrefs {
        fn default() -> Self {
            Self {
                volume: 100.0,
                muted: false,
                speed: 1.0,
                subtitles: true,
                audio_track: None,
                subtitle_track: None,
            }
        }
    }

    fn nearest_speed(speed: f32) -> f32 {
        if !speed.is_finite() {
            return 1.0;
        }
        SPEEDS
            .iter()
            .copied()
            .min_by(|a, b| (a - speed).abs().partial_cmp(&(b - speed).abs()).unwrap())
            .unwrap_or(1.0)
    }

    impl PlayerPrefs {
        /// Snap every field into its valid range: volume clamped to
        /// `0..=130` (a non-finite volume becomes the 100 default), speed snapped
        /// to the nearest [`SPEEDS`] entry.
        pub fn clamp(&mut self) {
            if !self.volume.is_finite() {
                self.volume = 100.0;
            }
            self.volume = self.volume.clamp(VOLUME_MIN, VOLUME_MAX);
            self.speed = nearest_speed(self.speed);
        }

        /// Step the volume by `delta`, clamped; unmutes on a positive step so a
        /// volume-up always has an audible effect.
        pub fn adjust_volume(&mut self, delta: f32) {
            if delta > 0.0 {
                self.muted = false;
            }
            self.volume = if self.volume.is_finite() { self.volume } else { 100.0 };
            self.volume = (self.volume + delta).clamp(VOLUME_MIN, VOLUME_MAX);
        }

        /// Cycle the speed one step through [`SPEEDS`] (`dir` +1 up / -1 down),
        /// clamped at the ends.
        pub fn cycle_speed(&mut self, dir: i32) {
            let cur = nearest_speed(self.speed);
            let idx = SPEEDS.iter().position(|s| (*s - cur).abs() < 1e-6).unwrap_or(3);
            let next = (idx as i32 + dir).clamp(0, SPEEDS.len() as i32 - 1) as usize;
            self.speed = SPEEDS[next];
        }

        pub fn toggle_mute(&mut self) {
            self.muted = !self.muted;
        }

        pub fn toggle_subtitles(&mut self) {
            self.subtitles = !self.subtitles;
        }

        /// Whether every field is within its valid range.
        pub fn validate(&self) -> bool {
            self.volume.is_finite()
                && self.volume >= VOLUME_MIN
                && self.volume <= VOLUME_MAX
                && self.speed.is_finite()
                && SPEEDS.iter().any(|s| (*s - self.speed).abs() < 1e-6)
        }
    }

    // ─────────────────────────── item 9: location ───────────────────────────

    /// Item 9 — where the playing video lives relative to the current route.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PlayerLocation {
        /// Nothing to show (no active playback).
        Hidden,
        /// Full video over the player page (the Home/player route).
        OnPage,
        /// The collapsed "Now playing" mini pill, shown on every other route.
        MiniPill,
    }

    /// Item 9 — the pure route-change state machine. Clicking a tab away from the
    /// player while something plays must collapse to the mini pill (not leave the
    /// full video over the new page); clicking the pill returns to the player view.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PlayerLocationState {
        playing: bool,
        on_player_route: bool,
    }

    impl Default for PlayerLocationState {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PlayerLocationState {
        pub fn new() -> Self {
            Self { playing: false, on_player_route: true }
        }

        /// Mark whether a playback session is active.
        pub fn set_playing(&mut self, playing: bool) {
            self.playing = playing;
        }

        pub fn is_playing(&self) -> bool {
            self.playing
        }

        /// The current location, derived from `playing` + the route.
        pub fn location(&self) -> PlayerLocation {
            if !self.playing {
                return PlayerLocation::Hidden;
            }
            if self.on_player_route {
                PlayerLocation::OnPage
            } else {
                PlayerLocation::MiniPill
            }
        }

        /// Record the route change (is the player page active?) and return the
        /// location the shell should render.
        pub fn on_route_change(&mut self, route_is_player: bool) -> PlayerLocation {
            self.on_player_route = route_is_player;
            self.location()
        }

        /// The user clicked the mini pill: return to the player view. The shell
        /// must also navigate to the player route; this returns the target
        /// location ([`PlayerLocation::OnPage`] while playing, else `Hidden`).
        pub fn on_pill_click(&mut self) -> PlayerLocation {
            self.on_player_route = true;
            self.location()
        }
    }

    // ─────────────────────────── tests ──────────────────────────────────────

    #[cfg(test)]
    mod tests {
        use super::*;

        fn layout() -> PlayerLayout {
            PlayerLayout::default()
        }

        // ---- item 7: gate ----

        #[test]
        fn gate_starts_a_fresh_target() {
            let mut g = PlayerSessionGate::new();
            let t = Instant::now();
            assert_eq!(g.request_at("/a.mkv", t), Decision::Start);
            assert!(g.is_active());
            assert!(g.is_loading());
            assert_eq!(g.current_target(), Some("/a.mkv"));
        }

        #[test]
        fn gate_ignores_same_target_while_loading() {
            let mut g = PlayerSessionGate::new();
            let t = Instant::now();
            g.request_at("/a.mkv", t);
            // Well past the debounce window, but still loading -> ignore.
            assert_eq!(
                g.request_at("/a.mkv", t + Duration::from_secs(5)),
                Decision::IgnoreDuplicate
            );
        }

        #[test]
        fn gate_ignores_same_target_within_window_after_loaded() {
            let mut g = PlayerSessionGate::new();
            let t = Instant::now();
            g.request_at("/a.mkv", t);
            g.on_loaded();
            assert!(!g.is_loading());
            // 100 ms later: inside the 1500 ms window -> still a duplicate.
            assert_eq!(
                g.request_at("/a.mkv", t + Duration::from_millis(100)),
                Decision::IgnoreDuplicate
            );
        }

        #[test]
        fn gate_allows_same_target_replay_after_window() {
            let mut g = PlayerSessionGate::new();
            let t = Instant::now();
            g.request_at("/a.mkv", t);
            g.on_loaded();
            // 2 s later, not loading -> a deliberate replay Starts.
            assert_eq!(
                g.request_at("/a.mkv", t + Duration::from_millis(2000)),
                Decision::Start
            );
        }

        #[test]
        fn gate_starts_a_different_target_while_playing() {
            let mut g = PlayerSessionGate::new();
            let t = Instant::now();
            g.request_at("/a.mkv", t);
            g.on_loaded();
            assert_eq!(
                g.request_at("/b.mkv", t + Duration::from_millis(50)),
                Decision::Start
            );
            assert_eq!(g.current_target(), Some("/b.mkv"));
        }

        #[test]
        fn gate_stopped_clears_and_allows_restart() {
            let mut g = PlayerSessionGate::new();
            let t = Instant::now();
            g.request_at("/a.mkv", t);
            g.on_stopped();
            assert!(!g.is_active());
            assert_eq!(g.current_target(), None);
            assert_eq!(g.request_at("/a.mkv", t), Decision::Start);
        }

        #[test]
        fn gate_default_is_inactive() {
            let g = PlayerSessionGate::default();
            assert!(!g.is_active());
            assert!(!g.is_loading());
        }

        // ---- item 8: rects at 100% / 150% / 300% ----

        #[test]
        fn windowed_is_the_content_area_at_100() {
            let v = PlayerView::windowed();
            let r = v.video_rect(1280.0, 720.0, 1.0, Some(DEFAULT_ASPECT), layout());
            assert_eq!(r, VideoRect { x: 64.0, y: 54.0, w: 1216.0, h: 594.0 });
            assert_eq!(r, content_area(1280.0, 720.0, 1.0, layout()));
        }

        #[test]
        fn fit_letterboxes_inside_the_content_area() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Fit);
            let r = v.video_rect(1280.0, 720.0, 1.0, Some(DEFAULT_ASPECT), layout());
            // Content 1216x594 (2.047) wider than 16:9 -> height fills, 1056 wide.
            assert_eq!(r, VideoRect { x: 144.0, y: 54.0, w: 1056.0, h: 594.0 });
        }

        #[test]
        fn fill_covers_and_overflows_the_cropped_axis() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Fill);
            let r = v.video_rect(1280.0, 720.0, 1.0, Some(DEFAULT_ASPECT), layout());
            // Width fills (1216), height = 1216/(16/9) = 684 -> overflows top/bottom.
            assert_eq!(r, VideoRect { x: 64.0, y: 9.0, w: 1216.0, h: 684.0 });
            // Clamping to the content area recovers the visible crop.
            let clip = r.intersect(content_area(1280.0, 720.0, 1.0, layout()));
            assert_eq!(clip, VideoRect { x: 64.0, y: 54.0, w: 1216.0, h: 594.0 });
        }

        #[test]
        fn aspect_none_falls_back_to_16_9() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Fit);
            let with = v.video_rect(1280.0, 720.0, 1.0, Some(DEFAULT_ASPECT), layout());
            let none = v.video_rect(1280.0, 720.0, 1.0, None, layout());
            assert_eq!(with, none);
        }

        #[test]
        fn fit_respects_a_non_default_aspect() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Fit);
            // Square video inside a 1216x594 area -> height fills, width = 594.
            let r = v.video_rect(1280.0, 720.0, 1.0, Some(1.0), layout());
            assert_eq!(r, VideoRect { x: 64.0 + (1216.0 - 594.0) / 2.0, y: 54.0, w: 594.0, h: 594.0 });
        }

        #[test]
        fn pip_is_a_fixed_corner_rect() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Pip);
            let r = v.video_rect(1280.0, 720.0, 1.0, Some(DEFAULT_ASPECT), layout());
            assert_eq!(r, VideoRect { x: 904.0, y: 430.0, w: 360.0, h: 202.0 });
        }

        #[test]
        fn fullscreen_covers_the_whole_window() {
            let mut v = PlayerView::windowed();
            v.toggle_fullscreen();
            assert!(v.fullscreen);
            // Even in Pip mode, fullscreen wins.
            v.set_mode(WindowMode::Pip);
            let r = v.video_rect(1280.0, 720.0, 1.0, Some(DEFAULT_ASPECT), layout());
            assert_eq!(r, VideoRect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 });
            v.toggle_fullscreen();
            assert!(!v.fullscreen);
        }

        #[test]
        fn fit_scales_at_150_percent() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Fit);
            // Purely logical client 1000x600 at 1.5 -> physical 1500x900.
            let r = v.video_rect(1000.0, 600.0, 1.5, Some(DEFAULT_ASPECT), layout());
            // area x=96,y=81,w=1404,h=711 (1.974) -> h fills, w=711*16/9=1264.
            assert_eq!(r, VideoRect { x: 166.0, y: 81.0, w: 1264.0, h: 711.0 });
        }

        #[test]
        fn fit_scales_at_300_percent() {
            let mut v = PlayerView::windowed();
            v.set_mode(WindowMode::Fit);
            let r = v.video_rect(1280.0, 720.0, 3.0, Some(DEFAULT_ASPECT), layout());
            // area x=192,y=162,w=3648,h=1782 -> h fills, w=1782*16/9=3168.
            assert_eq!(r, VideoRect { x: 432.0, y: 162.0, w: 3168.0, h: 1782.0 });
            assert_eq!(r.to_pixels(), (432, 162, 3168, 1782));
        }

        #[test]
        fn rect_to_pixels_never_degenerate() {
            let r = VideoRect { x: 1.4, y: 2.6, w: 0.0, h: -5.0 };
            assert_eq!(r.to_pixels(), (1, 3, 1, 1));
        }

        #[test]
        fn bad_scale_reads_as_one() {
            let v = PlayerView::windowed();
            let a = v.video_rect(1280.0, 720.0, f32::NAN, None, layout());
            let b = v.video_rect(1280.0, 720.0, 1.0, None, layout());
            assert_eq!(a, b);
        }

        #[test]
        fn toggle_fit_fill_flips_between_the_two() {
            let mut v = PlayerView::windowed();
            v.toggle_fit_fill();
            assert_eq!(v.mode, WindowMode::Fill);
            v.toggle_fit_fill();
            assert_eq!(v.mode, WindowMode::Fit);
        }

        #[test]
        fn controls_hide_after_idle_while_playing() {
            assert!(controls_visible(true, false, Duration::from_millis(0)));
            assert!(controls_visible(true, false, Duration::from_millis(2499)));
            assert!(!controls_visible(true, false, Duration::from_millis(2500)));
            assert!(!controls_visible(true, false, Duration::from_secs(10)));
        }

        #[test]
        fn controls_always_visible_when_paused_or_playing() {
            // Paused: always up, however idle.
            assert!(controls_visible(true, true, Duration::from_secs(60)));
            // Nothing playing: never up, however fresh the pointer.
            assert!(!controls_visible(false, false, Duration::from_millis(0)));
            assert!(!controls_visible(false, true, Duration::from_millis(0)));
        }

        // ---- item 8: prefs ----

        #[test]
        fn prefs_default_is_valid() {
            assert!(PlayerPrefs::default().validate());
            assert_eq!(PlayerPrefs::default().volume, 100.0);
            assert_eq!(PlayerPrefs::default().speed, 1.0);
        }

        #[test]
        fn prefs_clamp_bounds_volume_and_snaps_speed() {
            let mut p = PlayerPrefs { volume: 999.0, speed: 1.1, ..Default::default() };
            p.clamp();
            assert_eq!(p.volume, 130.0);
            assert_eq!(p.speed, 1.0);
            let mut p = PlayerPrefs { volume: -40.0, speed: 0.3, ..Default::default() };
            p.clamp();
            assert_eq!(p.volume, 0.0);
            assert_eq!(p.speed, 0.25);
            let mut p = PlayerPrefs { volume: f32::NAN, speed: f32::NAN, ..Default::default() };
            p.clamp();
            assert_eq!(p.volume, 100.0);
            assert_eq!(p.speed, 1.0);
            assert!(p.validate());
        }

        #[test]
        fn prefs_adjust_volume_steps_and_unmutes() {
            let mut p = PlayerPrefs { volume: 128.0, muted: true, ..Default::default() };
            p.adjust_volume(VOLUME_STEP);
            assert_eq!(p.volume, 130.0); // clamped at the ceiling
            assert!(!p.muted); // a positive step unmutes
            p.adjust_volume(-VOLUME_STEP * 100.0);
            assert_eq!(p.volume, 0.0); // clamped at the floor
        }

        #[test]
        fn prefs_cycle_speed_walks_and_clamps() {
            let mut p = PlayerPrefs::default(); // 1.0 at index 3
            p.cycle_speed(1);
            assert_eq!(p.speed, 1.25);
            p.cycle_speed(1);
            p.cycle_speed(1);
            assert_eq!(p.speed, 2.0);
            p.cycle_speed(1); // already at the top
            assert_eq!(p.speed, 2.0);
            for _ in 0..10 {
                p.cycle_speed(-1);
            }
            assert_eq!(p.speed, 0.25);
            assert!(p.validate());
        }

        #[test]
        fn prefs_toggles_flip() {
            let mut p = PlayerPrefs::default();
            assert!(!p.muted);
            p.toggle_mute();
            assert!(p.muted);
            p.toggle_subtitles();
            assert!(!p.subtitles);
        }

        // ---- item 9: location ----

        #[test]
        fn location_hidden_when_nothing_plays() {
            let mut s = PlayerLocationState::new();
            assert_eq!(s.location(), PlayerLocation::Hidden);
            assert_eq!(s.on_route_change(false), PlayerLocation::Hidden);
        }

        #[test]
        fn location_on_page_while_on_the_player_route() {
            let mut s = PlayerLocationState::new();
            s.set_playing(true);
            assert_eq!(s.location(), PlayerLocation::OnPage);
        }

        #[test]
        fn leaving_the_player_route_collapses_to_the_pill() {
            let mut s = PlayerLocationState::new();
            s.set_playing(true);
            assert_eq!(s.on_route_change(false), PlayerLocation::MiniPill);
        }

        #[test]
        fn returning_to_the_player_route_restores_on_page() {
            let mut s = PlayerLocationState::new();
            s.set_playing(true);
            s.on_route_change(false);
            assert_eq!(s.on_route_change(true), PlayerLocation::OnPage);
        }

        #[test]
        fn pill_click_returns_to_the_player_view() {
            let mut s = PlayerLocationState::new();
            s.set_playing(true);
            s.on_route_change(false);
            assert_eq!(s.on_pill_click(), PlayerLocation::OnPage);
            assert_eq!(s.location(), PlayerLocation::OnPage);
        }

        #[test]
        fn pill_click_when_stopped_is_hidden() {
            let mut s = PlayerLocationState::new();
            s.set_playing(false);
            assert_eq!(s.on_pill_click(), PlayerLocation::Hidden);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_rect_insets_rail_and_top() {
        let r = content_rect(1440.0, 900.0, 1.0);
        assert_eq!(r, Rect { x: 64.0, y: 54.0, w: 1376.0, h: 846.0 });
    }

    #[test]
    fn content_rect_scales_with_dpi() {
        let r = content_rect(1440.0, 900.0, 1.5);
        assert_eq!(r, Rect { x: 96.0, y: 81.0, w: 1344.0, h: 819.0 });
    }

    #[test]
    fn content_rect_degenerate_client_is_zero_not_negative() {
        let r = content_rect(40.0, 80.0, 1.0);
        assert_eq!(r.x, 64.0);
        assert_eq!(r.y, 54.0);
        assert_eq!(r.w, 0.0);
        assert_eq!(r.h, 26.0);
    }

    #[test]
    fn scale_from_dpi_maps_96_to_one_and_guards_zero() {
        assert_eq!(scale_from_dpi(96), 1.0);
        assert_eq!(scale_from_dpi(144), 1.5);
        assert_eq!(scale_from_dpi(192), 2.0);
        assert_eq!(scale_from_dpi(0), 1.0);
    }

    #[test]
    fn to_physical_rounds_scales_and_clamps_to_one() {
        let r = Rect { x: 64.4, y: 53.6, w: 0.0, h: -3.0 };
        assert_eq!(r.to_physical(1.0), (64, 54, 1, 1));
        let r = Rect { x: 96.0, y: 81.0, w: 1344.0, h: 711.0 };
        assert_eq!(r.to_physical(1.5), (144, 122, 2016, 1067));
        // A bad scale never zeroes the rect.
        let r = Rect { x: 10.0, y: 10.0, w: 100.0, h: 50.0 };
        assert_eq!(r.to_physical(f32::NAN), (10, 10, 100, 50));
    }

    #[test]
    fn clamp_keeps_a_rect_inside_the_content_area() {
        // Fake oversized rect spills under the rail/top strip and past the edges.
        let fake = Rect { x: 0.0, y: 0.0, w: 5000.0, h: 5000.0 };
        let c = clamp_to_content(fake, 1000.0, 800.0, 1.0);
        assert_eq!(c, Rect { x: 64.0, y: 54.0, w: 936.0, h: 746.0 });
    }

    #[test]
    fn clamp_leaves_an_in_bounds_rect_untouched() {
        let ok = Rect { x: 100.0, y: 200.0, w: 300.0, h: 250.0 };
        let c = clamp_to_content(ok, 1000.0, 800.0, 1.0);
        assert_eq!(c, ok);
    }

    #[test]
    fn clamp_of_an_off_content_rect_is_zero_not_negative() {
        // Entirely left of the rail and above the strip: clamps to zero extent.
        let out = Rect { x: 0.0, y: 0.0, w: 40.0, h: 20.0 };
        let c = clamp_to_content(out, 1000.0, 800.0, 1.0);
        assert_eq!(c.x, 64.0);
        assert_eq!(c.y, 54.0);
        assert_eq!(c.w, 0.0);
        assert_eq!(c.h, 0.0);
    }

    #[test]
    fn clamp_respects_dpi_scaled_content_edges() {
        let fake = Rect { x: 90.0, y: 80.0, w: 5000.0, h: 5000.0 };
        let c = clamp_to_content(fake, 1440.0, 900.0, 1.5);
        // Content area starts at rail 96 / top 81; rect x=90 is clipped to 96.
        assert_eq!(c, Rect { x: 96.0, y: 81.0, w: 1344.0, h: 819.0 });
    }
}
