//! Where the flyout goes on Windows: next to the notification icon, in
//! physical pixels, with the caption taken off and the corners rounded.

use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use gpui::Window;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromRect,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowRect, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_POPUP, WS_VISIBLE,
};

use crate::view::{self, Rect};

/// Distance between the flyout and the edges of the work area, logical px.
const MARGIN: f32 = 12.;

/// Where the window goes and how large it is, for a wanted logical size.
pub struct Placement {
    /// Physical pixels.
    pub rect: Rect,
    /// Physical pixels per logical pixel on that monitor.
    pub scale: f32,
}

fn rect_of(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

/// Next to `anchor` (the notification icon), or in the bottom right
/// corner of the primary monitor's work area when there is none.
pub fn placement(anchor: Option<Rect>, logical: (u32, u32)) -> Option<Placement> {
    // SAFETY: plain queries; the structures are sized as the API wants.
    unsafe {
        let monitor = match anchor {
            Some(a) => MonitorFromRect(
                &RECT {
                    left: a.left,
                    top: a.top,
                    right: a.right,
                    bottom: a.bottom,
                },
                MONITOR_DEFAULTTONEAREST,
            ),
            None => MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let work = rect_of(info.rcWork);
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = dpi_x.max(48) as f32 / 96.;
        // No icon known: as if it sat just below the corner.
        let anchor = anchor.unwrap_or(Rect {
            left: work.right - 1,
            top: work.bottom,
            right: work.right,
            bottom: work.bottom + 1,
        });
        let px_size = (
            (logical.0 as f32 * scale).round() as i32,
            (logical.1 as f32 * scale).round() as i32,
        );
        Some(Placement {
            rect: view::place(anchor, work, px_size, (MARGIN * scale).round() as i32),
            scale,
        })
    }
}

/// Move and size the window to `rect`. A move onto a monitor of another
/// DPI makes Windows (and GPUI) resize it once more; so check and repeat.
fn apply(hwnd: HWND, rect: Rect) {
    for _ in 0..3 {
        // SAFETY: plain calls on our window.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                SWP_NOACTIVATE,
            );
            let mut now = RECT::default();
            if GetWindowRect(hwnd, &mut now).is_ok() && rect_of(now) == rect {
                return;
            }
        }
    }
}

fn hwnd_of(window: &Window) -> Option<HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut core::ffi::c_void)),
        _ => None,
    }
}

/// Keeps the window as large as its content wants, and in its place.
///
/// Used from the thread the states come from, never from the window's own:
/// GPUI handles the resulting WM_SIZE by updating the app, which it cannot
/// do while the app is already being updated (as it is whenever the view
/// runs), and then the window is resized but its content is not. From
/// another thread the message is delivered when the window's thread is
/// back in its message loop.
pub struct Placer {
    /// The window, once it exists (0: not yet).
    hwnd: AtomicIsize,
    anchor: Option<Rect>,
    sizes: Mutex<Sizes>,
}

/// Logical sizes of the window.
struct Sizes {
    wanted: (u32, u32),
    /// The one the window was last given.
    applied: Option<(u32, u32)>,
}

impl Placer {
    pub fn new(anchor: Option<Rect>, initial: (u32, u32)) -> Placer {
        Placer {
            hwnd: AtomicIsize::new(0),
            anchor,
            sizes: Mutex::new(Sizes {
                wanted: initial,
                applied: None,
            }),
        }
    }

    /// The content wants `size` from now on.
    pub fn want(&self, size: (u32, u32)) {
        if let Ok(mut s) = self.sizes.lock() {
            s.wanted = size;
        }
        self.fit();
    }

    /// Give the window the wanted size, if it does not have it.
    pub fn fit(&self) {
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd == 0 {
            return;
        }
        let Ok(mut s) = self.sizes.lock() else {
            return;
        };
        if s.applied == Some(s.wanted) {
            return;
        }
        if let Some(p) = placement(self.anchor, s.wanted) {
            apply(HWND(hwnd as *mut core::ffi::c_void), p.rect);
        }
        s.applied = Some(s.wanted);
    }
}

/// Take the caption and the frame off the new window (the client area is
/// the window), round its corners, and from here on let `placer` keep it
/// in place and in size.
pub fn adopt(window: &Window, placer: &std::sync::Arc<Placer>) {
    let Some(hwnd) = hwnd_of(window) else {
        return;
    };
    let round = DWMWCP_ROUND;
    // SAFETY: style and a 4-byte attribute of our window.
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const round).cast(),
            size_of_val(&round) as u32,
        );
    }
    // The first time right away, in case the window did not come up
    // exactly where it was asked to (another monitor, another scale).
    placer.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
    let placer = placer.clone();
    std::thread::spawn(move || placer.fit());
}
