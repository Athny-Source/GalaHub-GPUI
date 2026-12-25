//! MP2 — native child window that hosts the mpv video output.
//!
//! The reference Tauri app created a `MediaHubMpvView` win32 child window inside
//! its main HWND (`E:/MediaHub/src-tauri/src/lib.rs::create_mpv_child_window`),
//! passed its handle to mpv as `--wid=<hwnd>`, moved it with `MoveWindow` on
//! every geometry report and kept it hidden while idle so it could never cover
//! the UI. This is the tauri-free port of that pattern for the GPUI shell:
//!
//!   * [`video_rect`] (pure) — the video region inside the client area: right of
//!     the 64px rail, below the 54px top strip, above the 72px reserved for the
//!     floating player bar (MP3). Logical px scaled by the window's DPI factor.
//!   * [`MpvWindow`] (win32) — `CreateWindowExW(WS_CHILD | WS_CLIPCHILDREN |
//!     WS_VISIBLE)` under the GPUI window's HWND, **visible at creation** so mpv's
//!     `--wid` has a rendered window to attach to (a hidden child rendered
//!     nowhere — the audio-only bug); [`MpvWindow::show`] /
//!     [`MpvWindow::hide`], [`MpvWindow::set_rect`], [`MpvWindow::wid_arg`]
//!     (`--wid=<hwnd>` for the mpv spawn in MP3). Dropping it destroys the child.
//!
//! No live mpv.exe is vendored yet: MP3 spawns mpv against [`MpvWindow::wid_arg`].
//! The child window itself is real and covered by win32 tests below.

/// Slim icon-only rail width (logical px) — mirrors `theme::RAIL_W`.
pub const RAIL_W: f32 = 64.0;
/// Page top strip height (logical px) — mirrors the `h(px(54.))` in `shell.rs`.
pub const TOP_STRIP_H: f32 = 54.0;
/// Space kept clear at the bottom for the floating player pill (bar height +
/// its 18px bottom margin + a little breathing room).
pub const BAR_RESERVE_H: f32 = 72.0;

/// A rectangle in physical pixels, relative to the parent window's client area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    /// Whole-pixel edges for `MoveWindow`. Never degenerate (min 1x1): a 0-size
    /// child window is an invalid rectangle for win32.
    pub fn to_pixels(self) -> (i32, i32, i32, i32) {
        (
            self.x.round() as i32,
            self.y.round() as i32,
            (self.w.round() as i32).max(1),
            (self.h.round() as i32).max(1),
        )
    }
}

/// The video rect for a client area of `client_w x client_h` physical px at DPI
/// `scale`. Layout: `[rail][video]` across, `[top strip][video][bar reserve]`
/// down. Degenerate client sizes give a zero-width/height rect (the caller
/// clamps to 1px for win32, the child is hidden in that state anyway).
pub fn video_rect(client_w: f32, client_h: f32, scale: f32) -> Rect {
    let rail = RAIL_W * scale;
    let top = TOP_STRIP_H * scale;
    let bar = BAR_RESERVE_H * scale;
    Rect {
        x: rail,
        y: top,
        w: (client_w - rail).max(0.0),
        h: (client_h - top - bar).max(0.0),
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::Rect;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Option<WndProc>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: isize,
        h_icon: isize,
        h_cursor: isize,
        hbr_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
        fn RegisterClassW(lpWndClass: *const WndClassW) -> u16;
        fn CreateWindowExW(
            dwExStyle: u32,
            lpClassName: *const u16,
            lpWindowName: *const u16,
            dwStyle: u32,
            x: i32,
            y: i32,
            nWidth: i32,
            nHeight: i32,
            hWndParent: isize,
            hMenu: isize,
            hInstance: isize,
            lpParam: *mut c_void,
        ) -> isize;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn MoveWindow(hwnd: isize, x: i32, y: i32, w: i32, h: i32, repaint: i32) -> i32;
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
        fn IsWindow(hwnd: isize) -> i32;
        fn GetParent(hwnd: isize) -> isize;
        fn GetWindowRect(hwnd: isize, rect: *mut WinRect) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetStockObject(index: i32) -> isize;
    }

    const WS_CHILD: u32 = 0x4000_0000;
    const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
    const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    const SW_HIDE: i32 = 0;
    const SW_SHOW: i32 = 5;
    const HWND_TOP: isize = 0;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const BLACK_BRUSH: i32 = 4;
    const GWL_STYLE: i32 = -16;
    const WS_VISIBLE: u32 = 0x1000_0000;

    unsafe extern "system" fn child_wndproc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        // mpv owns everything inside the child; the class proc is plain default
        // (black brush background, no custom handling).
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Registered class atom for the mpv child view (0 = not registered yet).
    /// RegisterClassW is per-process, so it is done once.
    static MPV_CLASS: AtomicU32 = AtomicU32::new(0);

    fn ensure_child_class() -> Result<(), String> {
        if MPV_CLASS.load(Ordering::SeqCst) != 0 {
            return Ok(());
        }
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        if hinstance == 0 {
            return Err("GetModuleHandleW(None) failed".to_string());
        }
        let class_name = wide("GalaHubMpvChildView");
        let wc = WndClassW {
            style: 0,
            lpfn_wnd_proc: Some(child_wndproc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinstance,
            h_icon: 0,
            h_cursor: 0,
            hbr_background: unsafe { GetStockObject(BLACK_BRUSH) },
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
        };
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            if MPV_CLASS.load(Ordering::SeqCst) != 0 {
                return Ok(());
            }
            return Err("RegisterClassW(GalaHubMpvChildView) failed".to_string());
        }
        MPV_CLASS.store(atom as u32, Ordering::SeqCst);
        Ok(())
    }

    /// The mpv video host child window inside a parent HWND.
    ///
    /// Created **visible** (`WS_CHILD | WS_VISIBLE`, 100x100) so mpv's `--wid`
    /// attaches its video output; the shell's first `sync_video_host` moves it to
    /// the video rect and hides it again while nothing plays. Not `Clone`;
    /// dropping destroys the HWND.
    pub struct MpvWindow {
        hwnd: isize,
        parent: isize,
    }

    impl MpvWindow {
        /// Create the hidden child window under `parent` (a live HWND, normally
        /// the GPUI top-level window raw Win32 window handle).
        pub fn create(parent: isize) -> Result<Self, String> {
            if parent == 0 || unsafe { IsWindow(parent) } == 0 {
                return Err(format!("parent hwnd {parent:#x} is not a window"));
            }
            ensure_child_class()?;
            let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let class_name = wide("GalaHubMpvChildView");
            let title = wide("");
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    // WS_VISIBLE at creation: mpv's `--wid` needs a window that is
                    // already visible to attach its video output; a hidden child
                    // (the old `WS_CHILD`-only style) left mpv rendering nowhere.
                    // 100x100 (non-degenerate) matches the reference; the first
                    // sync_video_host moves it to the video rect and hides it
                    // again when nothing plays.
                    WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | WS_VISIBLE,
                    0,
                    0,
                    100,
                    100,
                    parent,
                    0,
                    hinstance,
                    std::ptr::null_mut(),
                )
            };
            if hwnd == 0 {
                return Err("CreateWindowExW(GalaHubMpvChildView) failed".to_string());
            }
            Ok(Self { hwnd, parent })
        }

        /// The child HWND (the value mpv needs for `--wid`).
        pub fn hwnd(&self) -> isize {
            self.hwnd
        }

        /// The parent HWND it was created under.
        pub fn parent(&self) -> isize {
            self.parent
        }

        /// The mpv command-line argument that renders into this child:
        /// `--wid=<hwnd>`.
        pub fn wid_arg(&self) -> String {
            format!("--wid={}", self.hwnd)
        }

        /// Move/resize the child to a client-relative physical-pixel rect.
        pub fn set_rect(&self, rect: Rect) -> Result<(), String> {
            let (x, y, w, h) = rect.to_pixels();
            let ok = unsafe { MoveWindow(self.hwnd, x, y, w, h, 1) };
            if ok == 0 {
                return Err(format!("MoveWindow({x},{y},{w}x{h}) failed"));
            }
            Ok(())
        }

        /// Reveal the child and raise it above GPUI-painted content.
        pub fn show(&self) {
            unsafe {
                ShowWindow(self.hwnd, SW_SHOW);
                SetWindowPos(
                    self.hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }

        /// Hide the child (idle / stopped) so it cannot cover the UI.
        pub fn hide(&self) {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }

        /// Whether the child itself has the `WS_VISIBLE` style set (own
        /// visibility — independent of whether the parent is shown).
        pub fn is_visible(&self) -> bool {
            let style = unsafe { GetWindowLongPtrW(self.hwnd, GWL_STYLE) } as u32;
            style & WS_VISIBLE != 0
        }

        /// The child window rect in screen coordinates as `(x, y, w, h)`.
        pub fn window_rect(&self) -> Option<(i32, i32, i32, i32)> {
            let mut r = WinRect::default();
            if unsafe { GetWindowRect(self.hwnd, &mut r) } == 0 {
                return None;
            }
            Some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        }

        /// The parent win32 recorded for the child.
        pub fn get_parent(&self) -> isize {
            unsafe { GetParent(self.hwnd) }
        }
    }

    impl Drop for MpvWindow {
        fn drop(&mut self) {
            if self.hwnd != 0 && unsafe { IsWindow(self.hwnd) } != 0 {
                unsafe {
                    DestroyWindow(self.hwnd);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_window_for_test(hwnd: isize) -> bool {
        unsafe { IsWindow(hwnd) != 0 }
    }

    #[cfg(test)]
    pub(crate) mod test_support {
        use super::*;
        static PARENT_CLASS: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

        unsafe extern "system" fn parent_wndproc(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        /// A hidden 800x600 top-level window standing in for the GPUI window.
        pub(crate) struct TestParent {
            pub hwnd: isize,
        }

        impl TestParent {
            pub(crate) fn new() -> Self {
                let atom = *PARENT_CLASS.get_or_init(|| {
                    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
                    let class_name = wide("GalaHubTestHostWindow");
                    let wc = WndClassW {
                        style: 0,
                        lpfn_wnd_proc: Some(parent_wndproc),
                        cb_cls_extra: 0,
                        cb_wnd_extra: 0,
                        h_instance: hinstance,
                        h_icon: 0,
                        h_cursor: 0,
                        hbr_background: 0,
                        lpsz_menu_name: std::ptr::null(),
                        lpsz_class_name: class_name.as_ptr(),
                    };
                    unsafe { RegisterClassW(&wc) }
                });
                assert_ne!(atom, 0, "RegisterClassW(test parent) failed");
                let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
                let class_name = wide("GalaHubTestHostWindow");
                let title = wide("galahub-test-host");
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        title.as_ptr(),
                        0x00CF_0000,
                        0,
                        0,
                        800,
                        600,
                        std::ptr::null::<c_void>() as isize,
                        0,
                        hinstance,
                        std::ptr::null_mut(),
                    )
                };
                assert_ne!(hwnd, 0, "CreateWindowExW(test parent) failed");
                Self { hwnd }
            }

            /// Screen coordinates of the client-area origin.
            pub(crate) fn client_origin(&self) -> (i32, i32) {
                #[repr(C)]
                struct Point {
                    x: i32,
                    y: i32,
                }
                unsafe extern "system" {
                    fn ClientToScreen(hwnd: isize, point: *mut Point) -> i32;
                }
                let mut pt = Point { x: 0, y: 0 };
                assert_ne!(unsafe { ClientToScreen(self.hwnd, &mut pt) }, 0);
                (pt.x, pt.y)
            }
        }

        impl Drop for TestParent {
            fn drop(&mut self) {
                if self.hwnd != 0 && unsafe { IsWindow(self.hwnd) } != 0 {
                    unsafe {
                        DestroyWindow(self.hwnd);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use platform::MpvWindow;

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::Rect;

    /// Xlib handle types (opaque; we only pass them around).
    type Display = std::ffi::c_void;
    type XWindow = std::os::raw::c_ulong;

    #[link(name = "X11")]
    unsafe extern "C" {
        fn XOpenDisplay(name: *const std::os::raw::c_char) -> *mut Display;
        fn XCloseDisplay(dpy: *mut Display) -> std::os::raw::c_int;
        fn XCreateSimpleWindow(
            dpy: *mut Display,
            parent: XWindow,
            x: std::os::raw::c_int,
            y: std::os::raw::c_int,
            width: std::os::raw::c_uint,
            height: std::os::raw::c_uint,
            border_width: std::os::raw::c_uint,
            border: std::os::raw::c_ulong,
            background: std::os::raw::c_ulong,
        ) -> XWindow;
        fn XDestroyWindow(dpy: *mut Display, w: XWindow) -> std::os::raw::c_int;
        fn XMoveResizeWindow(
            dpy: *mut Display,
            w: XWindow,
            x: std::os::raw::c_int,
            y: std::os::raw::c_int,
            width: std::os::raw::c_uint,
            height: std::os::raw::c_uint,
        ) -> std::os::raw::c_int;
        fn XMapWindow(dpy: *mut Display, w: XWindow) -> std::os::raw::c_int;
        fn XUnmapWindow(dpy: *mut Display, w: XWindow) -> std::os::raw::c_int;
        fn XFlush(dpy: *mut Display) -> std::os::raw::c_int;
        fn XSync(dpy: *mut Display, discard: std::os::raw::c_int) -> std::os::raw::c_int;
    }

    /// X11 child window that hosts mpv's video output (`mpv --wid=<xid>`).
    ///
    /// Linux mirror of the Win32 implementation: a `WS_CHILD`-style X11 child
    /// of the GPUI window, created un-mapped, moved with `XMoveResizeWindow`
    /// and mapped/unmapped as playback starts and stops. mpv renders straight
    /// into this window, so it must stay mapped while playing (a hidden window
    /// renders nowhere — the same "audio-only" rule as on Windows).
    ///
    /// The GPUI window must be an X11 (or XWayland) client for `parent` to be
    /// an X window id; on a pure Wayland surface there is no X11 id to embed
    /// into, and `create` reports that honestly.
    pub struct MpvWindow {
        dpy: *mut Display,
        win: XWindow,
        parent: XWindow,
        visible: std::cell::Cell<bool>,
        rect: std::cell::Cell<Rect>,
    }

    impl MpvWindow {
        /// Create an (unmapped) child window under the GPUI X11 window `parent`.
        pub fn create(parent: isize) -> Result<Self, String> {
            if parent == 0 {
                return Err("parent is not an X11 window id".to_string());
            }
            let dpy = unsafe { XOpenDisplay(std::ptr::null()) };
            if dpy.is_null() {
                return Err("cannot open X display (is DISPLAY set?)".to_string());
            }
            // 1x1 black window, borderless, created un-mapped (hidden until play).
            let win = unsafe {
                XCreateSimpleWindow(
                    dpy,
                    parent as XWindow,
                    0,
                    0,
                    1,
                    1,
                    0,
                    0,
                    0,
                )
            };
            if win == 0 {
                unsafe { XCloseDisplay(dpy) };
                return Err("XCreateSimpleWindow failed".to_string());
            }
            unsafe { XSync(dpy, 0) };
            Ok(MpvWindow {
                dpy,
                win,
                parent: parent as XWindow,
                visible: std::cell::Cell::new(false),
                rect: std::cell::Cell::new(Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 }),
            })
        }
        /// The X11 window id (also the `--wid` value).
        pub fn hwnd(&self) -> isize {
            self.win as isize
        }
        pub fn parent(&self) -> isize {
            self.parent as isize
        }
        /// mpv's `--wid` argument: the child window id in decimal.
        pub fn wid_arg(&self) -> String {
            self.win.to_string()
        }
        pub fn set_rect(&self, rect: Rect) -> Result<(), String> {
            let (x, y, w, h) = rect.to_pixels();
            unsafe {
                XMoveResizeWindow(
                    self.dpy,
                    self.win,
                    x,
                    y,
                    w.max(1) as std::os::raw::c_uint,
                    h.max(1) as std::os::raw::c_uint,
                );
                XSync(self.dpy, 0);
            }
            self.rect.set(rect);
            Ok(())
        }
        pub fn show(&self) {
            if !self.visible.get() {
                unsafe {
                    XMapWindow(self.dpy, self.win);
                    XSync(self.dpy, 0);
                }
                self.visible.set(true);
            }
        }
        pub fn hide(&self) {
            if self.visible.get() {
                unsafe {
                    XUnmapWindow(self.dpy, self.win);
                    XSync(self.dpy, 0);
                }
                self.visible.set(false);
            }
        }
        pub fn is_visible(&self) -> bool {
            self.visible.get()
        }
        pub fn window_rect(&self) -> Option<(i32, i32, i32, i32)> {
            let (x, y, w, h) = self.rect.get().to_pixels();
            Some((x, y, w, h))
        }
        pub fn get_parent(&self) -> isize {
            self.parent as isize
        }
    }

    impl Drop for MpvWindow {
        fn drop(&mut self) {
            unsafe {
                XDestroyWindow(self.dpy, self.win);
                XSync(self.dpy, 0);
                XCloseDisplay(self.dpy);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub use platform::MpvWindow;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_rect_insets_rail_top_and_bar() {
        let r = video_rect(1440.0, 900.0, 1.0);
        assert_eq!(r, Rect { x: 64.0, y: 54.0, w: 1376.0, h: 774.0 });
    }

    #[test]
    fn video_rect_scales_with_dpi() {
        let r = video_rect(1440.0, 900.0, 1.5);
        assert_eq!(r, Rect { x: 96.0, y: 81.0, w: 1344.0, h: 711.0 });
    }

    #[test]
    fn video_rect_degenerate_client_is_zero_not_negative() {
        let r = video_rect(40.0, 80.0, 1.0);
        assert_eq!(r.x, 64.0);
        assert_eq!(r.w, 0.0);
        assert_eq!(r.h, 0.0);
    }

    #[test]
    fn rect_to_pixels_rounds_and_clamps_to_one() {
        let r = Rect { x: 64.4, y: 53.6, w: 0.0, h: -3.0 };
        assert_eq!(r.to_pixels(), (64, 54, 1, 1));
        let r = Rect { x: 96.0, y: 81.0, w: 1344.0, h: 711.0 };
        assert_eq!(r.to_pixels(), (96, 81, 1344, 711));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod win32_tests {
    use super::platform::test_support::TestParent;
    use super::*;

    #[test]
    fn create_with_invalid_parent_is_an_honest_error() {
        let err = MpvWindow::create(0).err().expect("zero hwnd must fail");
        assert!(err.contains("not a window"), "{err}");
        let err = MpvWindow::create(0x7fff_fff0).err().expect("bogus hwnd must fail");
        assert!(err.contains("not a window"), "{err}");
    }

    #[test]
    fn child_is_created_visible_under_the_parent() {
        // WS_VISIBLE at creation so mpv's `--wid` attaches its video output (a
        // hidden child rendered nowhere — the audio-only bug); the first
        // sync_video_host moves it and hides it while nothing plays.
        let parent = TestParent::new();
        let child = MpvWindow::create(parent.hwnd).expect("create child");
        assert_ne!(child.hwnd(), 0);
        assert_eq!(child.parent(), parent.hwnd);
        assert_eq!(child.get_parent(), parent.hwnd);
        assert!(child.is_visible());
        assert_eq!(child.wid_arg(), format!("--wid={}", child.hwnd()));
    }

    #[test]
    fn show_and_hide_toggle_visibility() {
        let parent = TestParent::new();
        let child = MpvWindow::create(parent.hwnd).expect("create child");
        assert!(child.is_visible(), "created visible for mpv --wid");
        child.hide();
        assert!(!child.is_visible());
        child.show();
        assert!(child.is_visible());
        child.show();
        child.show();
        assert!(child.is_visible());
    }

    #[test]
    fn set_rect_places_the_child_client_relative() {
        let parent = TestParent::new();
        let child = MpvWindow::create(parent.hwnd).expect("create child");
        let r = video_rect(1440.0, 900.0, 1.0);
        child.set_rect(r).expect("set_rect");
        let (ox, oy) = parent.client_origin();
        let (x, y, w, h) = child.window_rect().expect("window rect");
        assert_eq!((x - ox, y - oy), (64, 54));
        assert_eq!((w, h), (1376, 774));
        let r2 = video_rect(1000.0, 700.0, 1.0);
        child.set_rect(r2).expect("set_rect 2");
        let (x, y, w, h) = child.window_rect().expect("window rect 2");
        assert_eq!((x - ox, y - oy), (64, 54));
        assert_eq!((w, h), (936, 574));
    }

    #[test]
    fn two_children_share_the_registered_class() {
        let parent = TestParent::new();
        let a = MpvWindow::create(parent.hwnd).expect("first child");
        let b = MpvWindow::create(parent.hwnd).expect("second child (class reused)");
        assert_ne!(a.hwnd(), b.hwnd());
        assert_eq!(a.get_parent(), parent.hwnd);
        assert_eq!(b.get_parent(), parent.hwnd);
    }

    #[test]
    fn drop_destroys_the_child_window() {
        let parent = TestParent::new();
        let child = MpvWindow::create(parent.hwnd).expect("create child");
        let hwnd = child.hwnd();
        drop(child);
        assert!(!super::platform::is_window_for_test(hwnd));
    }
}