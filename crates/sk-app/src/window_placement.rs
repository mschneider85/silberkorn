//! Windows: switching between a maximized window and full screen without the window visibly
//! passing through its normal (restored) size.
//!
//! A full screen window must not be maximized (winit then limits it to the work area, leaving
//! the taskbar area black). Leaving maximized normally shows the restored size for a moment;
//! setting the restored size to the monitor first avoids that. The window manager's
//! maximize / restore animations are switched off around these steps (they looked like a zoom).

/// Normal (restored) window rect: left, top, right, bottom in workspace coordinates.
pub type NormalRect = [i32; 4];

/// Native window handle of the app window, if available.
#[cfg(windows)]
pub fn native_handle(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
pub fn native_handle(_frame: &eframe::Frame) -> Option<isize> {
    None
}

/// Leaves maximized straight to the size of the monitor. Returns the previous normal rect,
/// for [`maximize_again`]; `None` if it didn't work (the caller falls back to un-maximizing).
#[cfg(windows)]
pub fn leave_maximized_to_monitor(hwnd: isize) -> Option<NormalRect> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWNORMAL, SetWindowPlacement};
    let mut wp = placement(hwnd)?;
    let r = wp.rcNormalPosition;
    let previous = [r.left, r.top, r.right, r.bottom];
    // SAFETY: plain Win32 calls with properly sized, initialized structs.
    unsafe {
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
            return None;
        }
        // The normal rect is in workspace coordinates (relative to the work area).
        let (dx, dy) = (mi.rcWork.left - mi.rcMonitor.left, mi.rcWork.top - mi.rcMonitor.top);
        let m = mi.rcMonitor;
        wp.rcNormalPosition.left = m.left - dx;
        wp.rcNormalPosition.top = m.top - dy;
        wp.rcNormalPosition.right = m.right - dx;
        wp.rcNormalPosition.bottom = m.bottom - dy;
        wp.showCmd = SW_SHOWNORMAL as u32;
        wp.flags = 0;
        (SetWindowPlacement(hwnd, &wp) != 0).then_some(previous)
    }
}

/// Maximizes the window in one step and restores its previous normal rect.
#[cfg(windows)]
pub fn maximize_again(hwnd: isize, normal: NormalRect) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_MAXIMIZE, SW_SHOWMAXIMIZED, SetWindowPlacement, ShowWindow};
    // Maximize first (straight from the monitor size), then put back the normal rect: setting it
    // while the window is still in its normal state would move the window there for a moment,
    // showing the desktop behind it.
    // SAFETY: plain Win32 call on our own window.
    unsafe {
        ShowWindow(hwnd, SW_MAXIMIZE);
    }
    let Some(mut wp) = placement(hwnd) else { return };
    let [left, top, right, bottom] = normal;
    wp.rcNormalPosition.left = left;
    wp.rcNormalPosition.top = top;
    wp.rcNormalPosition.right = right;
    wp.rcNormalPosition.bottom = bottom;
    wp.showCmd = SW_SHOWMAXIMIZED as u32;
    wp.flags = 0;
    // SAFETY: see above.
    unsafe {
        SetWindowPlacement(hwnd, &wp);
    }
}

/// Switches the window manager's minimize / maximize / restore animations of the window.
#[cfg(windows)]
pub fn set_animations(hwnd: isize, enabled: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
    let disabled: i32 = (!enabled).into();
    // SAFETY: the attribute takes a BOOL (i32).
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED as u32, (&disabled as *const i32).cast(), std::mem::size_of::<i32>() as u32);
    }
}

/// Whether the window should drop its (hidden) title bar style, see [`drop_caption`].
static DROP_CAPTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Decides at startup whether [`drop_caption`] applies: with the display drawn by OpenGL (old
/// Intel drivers there show the picture shifted down by a title bar height, see below), or as
/// `SILBERKORN_TITELSTIL=ohne` / `mit` says, for testing on other machines.
pub fn decide_drop_caption(opengl: bool) {
    let drop = match std::env::var("SILBERKORN_TITELSTIL").ok().as_deref() {
        Some("ohne") => true,
        Some("mit") => false,
        _ => opengl,
    };
    if drop {
        log::info!("Fenster ohne Titelleisten-Stil (gegen Versatz bei OpenGL-Treibern)");
    }
    DROP_CAPTION.store(drop, std::sync::atomic::Ordering::Relaxed);
}

/// winit keeps the title bar style (WS_CAPTION) on our undecorated windows and only hides the
/// title bar through WM_NCCALCSIZE. Old OpenGL drivers (Intel HD 4600) still place the picture
/// below the title bar they assume: a black band on top, everything shifted down, clicks
/// landing above their target. Without the style they take the whole window. winit sets the
/// style again with each change of a window (maximize, full screen), hence called per frame;
/// for all app windows (main and viewer window, both undecorated), found by winit's window
/// class among the windows of this (the UI) thread, so file dialogs and the like stay as they are.
///
/// Without the style Windows maximizes to the whole monitor, over the taskbar (as for a full
/// screen window): [`limit_maximized`] keeps it to the work area.
#[cfg(windows)]
pub fn drop_captions() {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GWL_STYLE, GetClassNameW, GetWindowLongW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW,
        SetWindowPos, WS_CAPTION, WS_SIZEBOX,
    };
    static SUBCLASSED: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());
    if !DROP_CAPTION.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> BOOL {
        // SAFETY: plain Win32 calls on a window of this thread; the subclass procedure lives as
        // long as the program.
        unsafe {
            let mut class = [0u16; 32];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            // winit's helper windows are no resizable ones.
            if String::from_utf16_lossy(&class[..n]) != "Window Class" || style & WS_SIZEBOX == 0 {
                return 1;
            }
            let mut done = SUBCLASSED.lock().unwrap_or_else(|e| e.into_inner());
            if !done.contains(&hwnd) {
                done.push(hwnd);
                if SetWindowSubclass(hwnd, Some(limit_maximized), 1, 0) == 0 {
                    log::warn!("Fenster: Begrenzung beim Maximieren nicht möglich");
                }
            }
            if style & WS_CAPTION != 0 {
                SetWindowLongW(hwnd, GWL_STYLE, (style & !WS_CAPTION) as i32);
                SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            1
        }
    }
    // SAFETY: enumerates the windows of this thread with the callback above.
    unsafe {
        EnumThreadWindows(GetCurrentThreadId(), Some(each), 0);
    }
}

/// Maximized size and position: the work area of the window's monitor (relative to the
/// monitor, as WM_GETMINMAXINFO expects).
#[cfg(windows)]
unsafe extern "system" fn limit_maximized(hwnd: isize, msg: u32, wparam: usize, lparam: isize, _id: usize, _data: usize) -> isize {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows_sys::Win32::UI::Shell::DefSubclassProc;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MINMAXINFO, WM_GETMINMAXINFO};
    // SAFETY: called by Windows with valid arguments; for WM_GETMINMAXINFO `lparam` points to a
    // MINMAXINFO.
    unsafe {
        let result = DefSubclassProc(hwnd, msg, wparam, lparam);
        if msg == WM_GETMINMAXINFO && lparam != 0 {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) != 0 {
                let (w, m) = (mi.rcWork, mi.rcMonitor);
                let info = &mut *(lparam as *mut MINMAXINFO);
                info.ptMaxPosition.x = w.left - m.left;
                info.ptMaxPosition.y = w.top - m.top;
                info.ptMaxSize.x = w.right - w.left;
                info.ptMaxSize.y = w.bottom - w.top;
            }
            return 0;
        }
        result
    }
}

#[cfg(not(windows))]
pub fn drop_captions() {}

#[cfg(windows)]
fn placement(hwnd: isize) -> Option<windows_sys::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT};
    // SAFETY: see above.
    unsafe {
        let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
        wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        (GetWindowPlacement(hwnd, &mut wp) != 0).then_some(wp)
    }
}

#[cfg(not(windows))]
pub fn leave_maximized_to_monitor(_hwnd: isize) -> Option<NormalRect> {
    None
}

#[cfg(not(windows))]
pub fn maximize_again(_hwnd: isize, _normal: NormalRect) {}

#[cfg(not(windows))]
pub fn set_animations(_hwnd: isize, _enabled: bool) {}
