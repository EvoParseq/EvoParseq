//! Supported Win32 adapters for DWM material and the retained video HWND.
use super::video_window::Window;
use raw_window_handle::RawWindowHandle;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    UI::WindowsAndMessaging::*,
};
pub fn configure_renderer() {
    // Called at the executable entry before Iced, logging or session threads.
    // Backends::from_env is documented in the pinned wgpu public API.
    if let Some(backend) =
        crate::desktop::renderer_default(std::env::var_os("WGPU_BACKEND").is_some())
    {
        std::env::set_var("WGPU_BACKEND", backend);
    }
}
/// A user-started stream may take foreground from this application only.
/// Do not steal focus if the user switched to another process during startup.
pub fn focus_stream_if_app_active(window: &Window) {
    unsafe {
        let mut pid = 0;
        let foreground = GetForegroundWindow();
        GetWindowThreadProcessId(foreground, &mut pid);
        if pid == windows_sys::Win32::System::Threading::GetCurrentProcessId()
            && IsWindow(window.handle()) != 0
            && !window.closing.load(std::sync::atomic::Ordering::Acquire)
        {
            SetForegroundWindow(window.handle());
        }
    }
}
pub fn restored_size(raw: RawWindowHandle) -> Option<crate::desktop::WindowSize> {
    let RawWindowHandle::Win32(raw) = raw else {
        return None;
    };
    unsafe {
        let hwnd = raw.hwnd.get() as HWND;
        if IsWindow(hwnd) == 0 || IsZoomed(hwnd) != 0 || IsIconic(hwnd) != 0 {
            return None;
        }
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect) == 0 {
            return None;
        }
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        if dpi == 0 {
            return None;
        }
        crate::desktop::WindowSize {
            width: (rect.right - rect.left) as f32 * 96. / dpi as f32,
            height: (rect.bottom - rect.top) as f32 * 96. / dpi as f32,
        }
        .validate()
        .ok()
    }
}
pub fn fatal(message: &str) {
    unsafe {
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        MessageBoxW(
            std::ptr::null_mut(),
            wide(message).as_ptr(),
            wide("EvoParseq").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
pub fn material(raw: RawWindowHandle, dark: bool, overlay: bool) {
    if let RawWindowHandle::Win32(raw) = raw {
        unsafe {
            let hwnd = raw.hwnd.get() as HWND;
            if !overlay {
                let icon = crate::branding::icon();
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon as isize);
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icon as isize);
            }
            suppress_border(hwnd);
            let mode = i32::from(dark);
            // The main window paints an opaque client area and uses a native
            // region. A full-window Mica backdrop can remain rectangular behind
            // that region, exposing tinted wedges outside the rounded corners.
            let backdrop = 1u32; // DWMSBT_NONE
                                 // Iced paints the client area. Older systems may reject the
                                 // documented DWM attributes without preventing application drawing.
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&mode as *const i32).cast(),
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE as u32,
                (&backdrop as *const u32).cast(),
                4,
            );
            let margins = windows_sys::Win32::UI::Controls::MARGINS::default();
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            if overlay {
                let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(
                    hwnd,
                    GWL_EXSTYLE,
                    (style & !((WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP) as isize))
                        | WS_EX_TOOLWINDOW as isize,
                );
                // DX12 HWND surfaces may be opaque. Clip the unused outer area
                // and use documented whole-window alpha, without reading pixels.
                SetWindowLongPtrW(
                    hwnd,
                    GWL_EXSTYLE,
                    GetWindowLongPtrW(hwnd, GWL_EXSTYLE) | WS_EX_LAYERED as isize,
                );
                let binding = GetPropW(hwnd, binding_key()) as *const Window;
                let collapsed = !binding.is_null()
                    && (*binding).overlay_tracking.lock().unwrap().bar == Some(hwnd as usize)
                    && (*binding)
                        .overlay_collapsed
                        .load(std::sync::atomic::Ordering::Acquire);
                if SetLayeredWindowAttributes(
                    hwnd,
                    0,
                    crate::desktop::overlay_opacity(collapsed),
                    LWA_ALPHA,
                ) == 0
                {
                    log::warn!("overlay_opacity=unavailable");
                }
                if !binding.is_null() && (*binding).controls().overlay_hidden {
                    ShowWindow(hwnd, SW_HIDE);
                }
                let native = native_corners(hwnd);
                windows_sys::Win32::UI::Shell::SetWindowSubclass(
                    hwnd,
                    Some(overlay_proc),
                    2,
                    usize::from(native),
                );
                if !native {
                    shape(hwnd, 2. * crate::desktop::OVERLAY_RADIUS, false);
                }
            } else {
                let native = native_corners(hwnd);
                if windows_sys::Win32::UI::Shell::SetWindowSubclass(
                    hwnd,
                    Some(resize_proc),
                    1,
                    usize::from(native),
                ) == 0
                {
                    log::warn!("window_resize_adapter=unavailable");
                }
                main_shape(hwnd, false, native);
            }
        }
    }
}
// A custom HRGN is binary coverage and prevents DWM antialiasing. Prefer the
// documented compositor hint; old systems retain the explicit region fallback.
unsafe fn native_corners(hwnd: HWND) -> bool {
    let preference = DWMWCP_ROUND as u32;
    if DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE as u32,
        (&preference as *const u32).cast(),
        4,
    ) < 0
    {
        return false;
    }
    SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
    true
}
pub(super) fn suppress_border(hwnd: HWND) {
    // Documented Windows 11 border suppression. Older Windows may reject it;
    // the client-painted, borderless geometry remains the supported fallback.
    let color = 0xfffffffeu32; // DWMWA_COLOR_NONE
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            (&color as *const u32).cast(),
            4,
        );
    }
}
// Runs only on the owning Iced window thread. No application pointers are stored.
unsafe extern "system" fn resize_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
    if msg == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(resize_proc), 1);
    }
    if msg == WM_NCLBUTTONDBLCLK && wp == HTCAPTION as usize {
        ShowWindow(
            hwnd,
            if IsZoomed(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            },
        );
        return 0;
    }
    if msg == WM_SETCURSOR && (HTLEFT..=HTBOTTOMRIGHT).contains(&(lp as u32 & 0xffff)) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == WM_NCHITTEST {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r) != 0 {
            let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32 / 96.;
            let point = (
                (i32::from(lp as i16) - r.left) as f32 / dpi,
                (i32::from((lp >> 16) as i16) - r.top) as f32 / dpi,
            );
            let edge = crate::desktop::resize_edge(
                (
                    (r.right - r.left) as f32 / dpi,
                    (r.bottom - r.top) as f32 / dpi,
                ),
                point,
                IsZoomed(hwnd) != 0,
            );
            if edge.is_none() && crate::desktop::caption_hit((r.right - r.left) as f32 / dpi, point)
            {
                return HTCAPTION as LRESULT;
            }
            if let Some(edge) = edge {
                return match edge {
                    (-1, -1) => HTTOPLEFT,
                    (1, -1) => HTTOPRIGHT,
                    (-1, 1) => HTBOTTOMLEFT,
                    (1, 1) => HTBOTTOMRIGHT,
                    (-1, 0) => HTLEFT,
                    (1, 0) => HTRIGHT,
                    (0, -1) => HTTOP,
                    _ => HTBOTTOM,
                } as LRESULT;
            }
        }
    }
    let result = DefSubclassProc(hwnd, msg, wp, lp);
    if matches!(msg, WM_SIZE | WM_DPICHANGED | WM_WINDOWPOSCHANGED) {
        main_shape(hwnd, msg == WM_DPICHANGED, data != 0);
    }
    result
}
unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
    if msg == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(overlay_proc), 2);
    }
    let result = DefSubclassProc(hwnd, msg, wp, lp);
    if data == 0 && matches!(msg, WM_SIZE | WM_DPICHANGED | WM_WINDOWPOSCHANGED) {
        shape(
            hwnd,
            2. * crate::desktop::OVERLAY_RADIUS,
            msg == WM_DPICHANGED,
        );
    }
    result
}
unsafe fn main_shape(hwnd: HWND, force: bool, native: bool) {
    if native || IsZoomed(hwnd) != 0 {
        let mut region = RECT::default();
        if GetWindowRgnBox(hwnd, &mut region) != 0 {
            SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
        }
    } else {
        shape(hwnd, 2. * crate::desktop::WINDOW_RADIUS, force);
    }
}
unsafe fn shape(hwnd: HWND, diameter: f32, force: bool) {
    let mut r = RECT::default();
    if GetWindowRect(hwnd, &mut r) == 0 {
        return;
    }
    let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32 / 96.;
    let inset = 0;
    let mut existing = RECT::default();
    if !force
        && GetWindowRgnBox(hwnd, &mut existing) != 0
        && existing.left == 0
        && existing.top == 0
        && existing.right == r.right - r.left
        && existing.bottom == r.bottom - r.top
    {
        return;
    }
    let radius = (diameter * dpi).round() as i32;
    let region = CreateRoundRectRgn(
        inset,
        inset,
        r.right - r.left - inset + 1,
        r.bottom - r.top - inset + 1,
        radius,
        radius,
    );
    if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
        DeleteObject(region);
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tracking {
    pub bar: Option<usize>,
    pub flyout: Option<usize>,
    pub offset: (i32, i32),
    pub target: Option<Anchor>,
    dragging: bool,
    pending: bool,
}
/// Clear process-wide owner attributes before video destruction, leaving
/// Iced responsible for closing its own HWNDs on its UI thread.
pub(super) fn detach_owner(window: &Window) {
    window
        .closing
        .store(true, std::sync::atomic::Ordering::Release);
    let state = std::mem::take(&mut *window.overlay_tracking.lock().unwrap());
    unsafe {
        for handle in [state.flyout, state.bar].into_iter().flatten() {
            let hwnd = handle as HWND;
            if GetWindow(hwnd, GW_OWNER) == window.handle() {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
            }
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_HIDEWINDOW
                    | SWP_ASYNCWINDOWPOS,
            );
        }
    }
}
pub fn track(window: &Arc<Window>, bar: Option<usize>, flyout: Option<usize>) {
    if window.closing.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    if let Some(bar) = bar {
        // This installer runs on the Iced HWND owner thread. A subclass owns
        // exactly one Arc until NCDESTROY; native video threads never dereference
        // another UI thread's HWND data or synchronously wait for that thread.
        unsafe {
            use windows_sys::Win32::UI::Shell::{RemoveWindowSubclass, SetWindowSubclass};
            let hwnd = bar as HWND;
            if IsWindow(hwnd) != 0
                && GetWindowThreadProcessId(hwnd, std::ptr::null_mut())
                    == windows_sys::Win32::System::Threading::GetCurrentThreadId()
                && GetPropW(hwnd, binding_key()).is_null()
            {
                let ptr = Arc::into_raw(window.clone());
                let installed = SetWindowSubclass(hwnd, Some(follow_proc), 3, ptr as usize) != 0;
                if !installed || SetPropW(hwnd, binding_key(), ptr as HANDLE) == 0 {
                    if installed {
                        RemoveWindowSubclass(hwnd, Some(follow_proc), 3);
                    }
                    drop(Arc::from_raw(ptr));
                    log::warn!("overlay_follow_adapter=unavailable");
                }
            }
        }
    }
    // Owned tool windows are controls of the stream, never independent taskbar apps.
    unsafe {
        for handle in [bar, flyout].into_iter().flatten() {
            let hwnd = handle as HWND;
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let tool = (style & !(WS_EX_APPWINDOW as isize)) | WS_EX_TOOLWINDOW as isize;
            if style != tool {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, tool);
            }
            if GetWindow(hwnd, GW_OWNER) != window.handle() {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, window.handle() as isize);
            }
            if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST as isize != 0 {
                SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
    let mut tracking = window.overlay_tracking.lock().unwrap();
    let changed = (tracking.bar, tracking.flyout) != (bar, flyout);
    if tracking.bar != bar {
        tracking.pending = false;
        tracking.offset = (0, 0);
        tracking.dragging = false;
    }
    tracking.bar = bar;
    tracking.flyout = flyout;
    drop(tracking);
    // Close may have raced the process-wide owner update above. Detach the
    // handles we just recorded instead of leaving an Iced window owned by a
    // HWND whose destruction has already started.
    if window.closing.load(std::sync::atomic::Ordering::Acquire) {
        detach_owner(window);
        return;
    }
    if changed {
        // Install position/visibility on the Iced owner thread before its first draw.
        follow(window);
    }
}
/// Native movement events use this directly, independently of telemetry polling.
/// Release the mutex before calling Win32 so cross-thread dispatch cannot hold it.
pub fn follow(window: &Window) {
    let state = *window.overlay_tracking.lock().unwrap();
    let Some(bar) = state.bar else { return };
    if state.dragging {
        return;
    }
    let Some(target) = anchor(window, false, state.offset) else {
        return;
    };
    {
        let mut current = window.overlay_tracking.lock().unwrap();
        if (current.bar, current.flyout, current.offset) != (state.bar, state.flyout, state.offset)
        {
            return;
        }
        current.target = Some(target);
        if current.pending {
            return;
        }
        current.pending = true;
    }
    unsafe {
        let hwnd = bar as HWND;
        let msg = follow_message();
        if msg == 0 {
            window.overlay_tracking.lock().unwrap().pending = false;
            return;
        }
        if GetWindowThreadProcessId(hwnd, std::ptr::null_mut())
            == windows_sys::Win32::System::Threading::GetCurrentThreadId()
        {
            SendMessageW(hwnd, msg, 0, 0);
        } else if PostMessageW(hwnd, msg, 0, 0) == 0 {
            window.overlay_tracking.lock().unwrap().pending = false;
        }
    }
}
fn binding_key() -> *const u16 {
    static KEY: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        "EvoParseq.OverlayBinding"
            .encode_utf16()
            .chain(Some(0))
            .collect()
    })
    .as_ptr()
}
fn follow_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe {
        let name: Vec<u16> = "EvoParseq.ApplyOverlay.v1"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        RegisterWindowMessageW(name.as_ptr())
    })
}
unsafe fn constrain_drag(window: &Window, rect: &mut RECT) {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    if GetClientRect(window.handle(), &mut client) == 0
        || ClientToScreen(window.handle(), &mut origin) == 0
    {
        return;
    }
    let size = (
        rect.right.saturating_sub(rect.left).max(0),
        rect.bottom.saturating_sub(rect.top).max(0),
    );
    let flyout = window.overlay_tracking.lock().unwrap().flyout;
    let mut extent = size;
    if let Some(panel) = flyout {
        let panel = panel as HWND;
        let mut panel_rect = RECT::default();
        if IsWindowVisible(panel) != 0 && GetWindowRect(panel, &mut panel_rect) != 0 {
            let gap = (8. * size.0 as f32 / crate::desktop::OVERLAY_WIDTH).round() as i32;
            extent.1 = extent
                .1
                .saturating_add(gap)
                .saturating_add(panel_rect.bottom.saturating_sub(panel_rect.top).max(0));
        }
    }
    let (x, y) = crate::desktop::overlay_position(
        (origin.x, origin.y, client.right, client.bottom),
        extent,
        (rect.left, rect.top),
    );
    *rect = RECT {
        left: x,
        top: y,
        right: x.saturating_add(size.0),
        bottom: y.saturating_add(size.1),
    };
}
unsafe extern "system" fn follow_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
    let window = &*(data as *const Window);
    if msg == WM_ENTERSIZEMOVE {
        window.overlay_tracking.lock().unwrap().dragging = true;
    }
    if window.overlay_tracking.lock().unwrap().dragging && lp != 0 {
        if msg == WM_MOVING {
            constrain_drag(window, &mut *(lp as *mut RECT));
            return 1;
        }
        if msg == WM_WINDOWPOSCHANGING {
            let position = &mut *(lp as *mut WINDOWPOS);
            if position.flags & SWP_NOMOVE == 0 {
                let mut actual = RECT::default();
                if GetWindowRect(hwnd, &mut actual) != 0 {
                    let (width, height) = if position.flags & SWP_NOSIZE != 0 {
                        (actual.right - actual.left, actual.bottom - actual.top)
                    } else {
                        (position.cx, position.cy)
                    };
                    let mut proposed = RECT {
                        left: position.x,
                        top: position.y,
                        right: position.x.saturating_add(width),
                        bottom: position.y.saturating_add(height),
                    };
                    constrain_drag(window, &mut proposed);
                    position.x = proposed.left;
                    position.y = proposed.top;
                }
            }
        }
    }
    if msg == WM_WINDOWPOSCHANGED || msg == WM_EXITSIZEMOVE {
        let dragging = window.overlay_tracking.lock().unwrap().dragging;
        if dragging {
            let raw = RawWindowHandle::Win32(raw_window_handle::Win32WindowHandle::new(
                std::num::NonZeroIsize::new(hwnd as isize).unwrap(),
            ));
            if let (Some(actual), Some(base)) = (bounds(raw), anchor(window, false, (0, 0))) {
                let mut state = window.overlay_tracking.lock().unwrap();
                state.offset = (actual.x - base.x, actual.y - base.y);
                state.target = Some(actual);
                let panel = state.flyout;
                drop(state);
                if let Some(panel) = panel {
                    let mut target = flyout_anchor(actual);
                    target.visible &= !window
                        .overlay_collapsed
                        .load(std::sync::atomic::Ordering::Acquire);
                    position_hwnd(panel as HWND, target);
                }
            }
        }
        if msg == WM_EXITSIZEMOVE {
            window.overlay_tracking.lock().unwrap().dragging = false;
            follow(window);
        }
    }
    if msg == follow_message() {
        let state = {
            let mut state = window.overlay_tracking.lock().unwrap();
            state.pending = false;
            *state
        };
        if state.bar == Some(hwnd as usize) {
            let collapsed = window
                .overlay_collapsed
                .load(std::sync::atomic::Ordering::Acquire);
            SetLayeredWindowAttributes(
                hwnd,
                0,
                crate::desktop::overlay_opacity(collapsed),
                LWA_ALPHA,
            );
            if let Some(target) = state.target {
                position_hwnd(hwnd, target);
                if let Some(panel) = state.flyout {
                    let mut panel_target = flyout_anchor(target);
                    panel_target.visible &= !window
                        .overlay_collapsed
                        .load(std::sync::atomic::Ordering::Acquire);
                    position_hwnd(panel as HWND, panel_target);
                }
            }
        }
        return 0;
    }
    if msg == WM_NCDESTROY {
        RemovePropW(hwnd, binding_key());
        RemoveWindowSubclass(hwnd, Some(follow_proc), 3);
        let result = DefSubclassProc(hwnd, msg, wp, lp);
        drop(Arc::from_raw(data as *const Window));
        return result;
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
}
pub fn anchor(window: &Window, expanded: bool, offset: (i32, i32)) -> Option<Anchor> {
    unsafe {
        let hwnd = window.handle();
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            return None;
        }
        let mut r = RECT::default();
        if GetClientRect(hwnd, &mut r) == 0 {
            return None;
        }
        let mut p = POINT::default();
        if ClientToScreen(hwnd, &mut p) == 0 {
            return None;
        }
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32 / 96.;
        let compact = window
            .overlay_collapsed
            .load(std::sync::atomic::Ordering::Acquire);
        let (width, height) = crate::desktop::overlay_dimensions(expanded, compact);
        let w = (width * dpi).round() as i32;
        let h = (height * dpi).round() as i32;
        // Both forms share a centred anchor; the same user drag offset is
        // relative to that centre and is clamped inside the video client.
        let (x, y) = crate::desktop::overlay_position(
            (p.x, p.y, r.right, r.bottom),
            (w, h),
            (
                p.x + (r.right - w) / 2 + offset.0,
                p.y + (18. * dpi) as i32 + offset.1,
            ),
        );
        Some(Anchor {
            x,
            y,
            width: w,
            height: h,
            visible: IsWindowVisible(hwnd) != 0
                && IsIconic(hwnd) == 0
                && !window.controls().overlay_hidden,
        })
    }
}
pub fn flyout_anchor(bar: Anchor) -> Anchor {
    let scale = bar.width as f32 / crate::desktop::OVERLAY_WIDTH;
    let (w, h) = crate::desktop::overlay_size(true);
    let width = (w * scale).round() as i32;
    Anchor {
        x: bar.x + bar.width - width,
        y: bar.y + ((crate::desktop::OVERLAY_COLLAPSED + 8.) * scale).round() as i32,
        width,
        height: (h * scale).round() as i32,
        visible: bar.visible,
    }
}
pub fn bounds(raw: RawWindowHandle) -> Option<Anchor> {
    let RawWindowHandle::Win32(raw) = raw else {
        return None;
    };
    unsafe {
        let hwnd = raw.hwnd.get() as HWND;
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r) == 0 {
            return None;
        }
        Some(Anchor {
            x: r.left,
            y: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
            visible: IsWindowVisible(hwnd) != 0,
        })
    }
}
fn may_raise_overlay(owner: HWND, foreground_root: HWND) -> bool {
    !owner.is_null() && owner == foreground_root
}
fn position_hwnd(hwnd: HWND, anchor: Anchor) {
    unsafe {
        if IsWindow(hwnd) == 0 {
            return;
        }
        let raise = anchor.visible
            && may_raise_overlay(
                GetWindow(hwnd, GW_OWNER),
                GetAncestor(GetForegroundWindow(), GA_ROOTOWNER),
            );
        SetWindowPos(
            hwnd,
            HWND_TOP,
            anchor.x,
            anchor.y,
            anchor.width,
            anchor.height,
            SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | if raise { 0 } else { SWP_NOZORDER }
                | if anchor.visible {
                    SWP_SHOWWINDOW
                } else {
                    SWP_HIDEWINDOW
                },
        );
        // Shape updates belong to the owning window thread via material/DPI
        // changes; normal follow movement does not allocate graphics objects.
    }
}
pub struct Session {
    pub window: Arc<Window>,
    pub result: Arc<Mutex<Option<Result<(), String>>>>,
    owner: Option<std::thread::JoinHandle<()>>,
}
impl Session {
    #[cfg(any(test, feature = "ui-preview"))]
    pub(super) fn fixture(window: Arc<Window>) -> Self {
        Self {
            window,
            result: Arc::new(Mutex::new(None)),
            owner: None,
        }
    }

    pub fn start(
        settings: evoparseq_core::config::Settings,
        network: crate::network::Settings,
        turn: crate::network::Service,
        decoder: Option<crate::connection_settings::GpuPreference>,
        zero_copy: bool,
        vrr: bool,
        rtx: u8,
    ) -> anyhow::Result<Self> {
        let (ready, rx) = std::sync::mpsc::sync_channel(1);
        let result = Arc::new(Mutex::new(None));
        let done = result.clone();
        let owner = std::thread::Builder::new()
            .name("evoparseq-video-ui".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> anyhow::Result<()> {
                        let window = Window::create_rtx(decoder, zero_copy, vrr, rtx)?;
                        window.manual_input(settings.defaults.input);
                        window.panel.change(|s| *s = settings.defaults.state());
                        window.panel.configure(evoparseq_core::control::LiveVideo {
                            video: settings.video,
                            slice_rows: settings.slice_rows,
                        })?;
                        let mut count = 1;
                        if ready.send(window.clone()).is_err() {
                            window.close();
                            return Ok(());
                        }
                        let video = window.clone();
                        let worker = std::thread::Builder::new()
                            .name("evoparseq-session".into())
                            .spawn(move || {
                                let outcome =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        crate::session::run(settings, network, turn, video.clone())
                                    }))
                                    .unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!("Session worker failed"))
                                    });
                                video.close();
                                outcome
                            });
                        let worker = match worker {
                            Ok(w) => w,
                            Err(e) => {
                                window.close();
                                return Err(e.into());
                            }
                        };
                        unsafe {
                            // The session worker is already running.
                            crate::loading_windows::start(
                                window.handle(),
                                window
                                    .caption_dark
                                    .load(std::sync::atomic::Ordering::Acquire),
                            );
                            let mut message = std::mem::zeroed();
                            while !window.handle().is_null() {
                                let n = GetMessageW(&mut message, std::ptr::null_mut(), 0, 0);
                                if n <= 0 {
                                    window.request_stop();
                                    break;
                                }
                                TranslateMessage(&message);
                                DispatchMessageW(&message);
                                if message.message == WM_NULL
                                    && !window.closing.load(std::sync::atomic::Ordering::Acquire)
                                {
                                    let next = window.group_size();
                                    if count != next {
                                        if window.show_group(next).is_err() {
                                            window.request_stop();
                                        }
                                        count = next;
                                    }
                                }
                            }
                        }
                        let outcome = worker
                            .join()
                            .map_err(|_| anyhow::anyhow!("Session worker stopped unexpectedly"))?;
                        outcome
                    },
                ))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Video window stopped unexpectedly")));
                *done.lock().unwrap() = Some(outcome.map_err(|e| {
                    e.downcast_ref::<evoparseq_core::config::EncoderIssue>()
                        .map_or_else(|| format!("{e:#}"), ToString::to_string)
                }));
            })?;
        match rx.recv() {
            Ok(window) => Ok(Self {
                window,
                result,
                owner: Some(owner),
            }),
            Err(_) => {
                let _ = owner.join();
                anyhow::bail!("Cannot open the native video surface")
            }
        }
    }
    pub fn finished(&mut self) -> Option<Result<(), String>> {
        let outcome = self.result.lock().unwrap().take()?;
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
        Some(outcome)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.window.request_stop();
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
    }
}
pub async fn log_destination(name: &str) -> anyhow::Result<Option<std::path::PathBuf>> {
    let folder =
        crate::log_export::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Downloads)?;
    Ok(Some(folder.join(name)))
}

/// Open only a validated project release/changelog URL; never an executable.
pub fn open_release_url(url: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        evoparseq_core::updates::allowed_url(url),
        "Untrusted update link"
    );
    let wide: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(result as isize > 32, "Cannot open the update link");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlay_promotion_is_limited_to_the_foreground_owned_group() {
        let owner = 1usize as HWND;
        assert!(may_raise_overlay(owner, owner));
        assert!(!may_raise_overlay(owner, 2usize as HWND));
        assert!(!may_raise_overlay(
            std::ptr::null_mut(),
            std::ptr::null_mut()
        ));
    }
    #[test]
    fn cross_thread_owner_is_detached_before_video_destruction_and_releases_its_arc() {
        use std::{
            ptr::{null, null_mut},
            time::Duration,
        };
        let video = Window::create_native().unwrap();
        let owner = video.clone();
        let (ready, rx) = std::sync::mpsc::channel();
        let (closed, done) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || unsafe {
            let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
            let bar = CreateWindowExW(
                WS_EX_APPWINDOW,
                class.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                100,
                50,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!bar.is_null());
            track(&owner, Some(bar as usize), None);
            ready.send(bar as usize).unwrap();
            let mut message = MSG::default();
            while IsWindow(bar) != 0 && GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            closed.send(()).unwrap();
        });
        let bar = rx.recv_timeout(Duration::from_secs(2)).unwrap() as HWND;
        unsafe {
            assert_eq!(GetWindow(bar, GW_OWNER), video.handle());
        }
        video.close();
        unsafe {
            assert_ne!(
                IsWindow(bar),
                0,
                "Iced-thread window must survive video teardown"
            );
            assert!(GetWindow(bar, GW_OWNER).is_null());
            PostMessageW(bar, WM_CLOSE, 0, 0);
        }
        done.recv_timeout(Duration::from_secs(2)).unwrap();
        thread.join().unwrap();
        assert_eq!(Arc::strong_count(&video), 1);
    }
    #[test]
    fn native_resize_clip_opacity_follow_and_hidden_state_have_real_effects() {
        use raw_window_handle::Win32WindowHandle;
        use std::{
            num::NonZeroIsize,
            ptr::{null, null_mut},
        };
        let video = Window::create_native().unwrap();
        unsafe {
            let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
            let bar = CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                WS_POPUP,
                100,
                100,
                760,
                66,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            let panel = CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                WS_POPUP | WS_VISIBLE,
                100,
                166,
                420,
                370,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!bar.is_null() && !panel.is_null());
            let raw = |h: HWND| {
                RawWindowHandle::Win32(Win32WindowHandle::new(
                    NonZeroIsize::new(h as isize).unwrap(),
                ))
            };
            material(raw(bar), false, true);
            material(raw(panel), true, true);
            let mut color = 0;
            let mut alpha = 0;
            let mut flags = 0;
            assert_ne!(
                GetLayeredWindowAttributes(bar, &mut color, &mut alpha, &mut flags),
                0
            );
            assert_eq!(alpha, 245);
            assert_eq!(flags & LWA_ALPHA, LWA_ALPHA);
            let region = CreateRectRgn(0, 0, 0, 0);
            let mut corners = 0u32;
            let native = DwmGetWindowAttribute(
                bar,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&mut corners as *mut u32).cast(),
                4,
            ) == 0
                && corners == DWMWCP_ROUND as u32;
            if native {
                assert_eq!(GetWindowRgn(bar, region), 0);
            }
            shape(bar, 2. * crate::desktop::OVERLAY_RADIUS, true);
            assert_ne!(GetWindowRgn(bar, region), 0);
            assert_eq!(PtInRegion(region, 0, 0), 0);
            assert_ne!(PtInRegion(region, 380, 33), 0);
            if native {
                assert!(native_corners(bar));
            }
            DeleteObject(region);
            material(raw(video.handle()), true, false);
            let mut r = RECT::default();
            GetWindowRect(video.handle(), &mut r);
            let packed = |x: i32, y: i32| ((y as u16 as usize) << 16 | x as u16 as usize) as isize;
            assert_eq!(
                SendMessageW(
                    video.handle(),
                    WM_NCHITTEST,
                    0,
                    packed(r.left + 2, r.top + 200)
                ),
                HTLEFT as isize
            );
            SendMessageW(video.handle(), WM_NCLBUTTONDBLCLK, HTCAPTION as usize, 0);
            assert_ne!(IsZoomed(video.handle()), 0);
            SendMessageW(video.handle(), WM_NCLBUTTONDBLCLK, HTCAPTION as usize, 0);
            assert_eq!(IsZoomed(video.handle()), 0);
            let references = Arc::strong_count(&video);
            track(&video, Some(bar as usize), Some(panel as usize));
            let original = video.panel.state().input;
            video
                .panel
                .change(|s| s.input = evoparseq_core::control::ABSOLUTE);
            assert!(video.controller_active_for(video.handle()));
            assert!(video.controller_active_for(bar));
            assert!(!video.controller_active_for(panel));
            assert!(!video.controller_active_for(null_mut()));
            video.panel.change(|s| s.input = 0);
            assert!(!video.controller_active_for(bar));
            video
                .panel
                .change(|s| s.input = evoparseq_core::control::RELATIVE);
            assert!(video.controller_active_for(bar));
            assert_eq!(Arc::strong_count(&video), references + 1);
            assert_ne!(
                IsWindowVisible(bar),
                0,
                "first registration must show the overlay without a focus round trip"
            );
            for popup in [bar, panel] {
                assert_eq!(GetWindow(popup, GW_OWNER), video.handle());
                let style = GetWindowLongPtrW(popup, GWL_EXSTYLE);
                assert_eq!(style & WS_EX_APPWINDOW as isize, 0);
                assert_ne!(style & WS_EX_TOOLWINDOW as isize, 0);
                assert_eq!(
                    GetWindowLongPtrW(popup, GWL_EXSTYLE) & WS_EX_TOPMOST as isize,
                    0
                );
            }
            let other = CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                20,
                20,
                300,
                200,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!other.is_null());
            assert!(!video.controller_active_for(other));
            video.panel.change(|s| s.input = original);
            let above = |a: HWND, b: HWND| {
                let mut next = GetWindow(a, GW_HWNDNEXT);
                for _ in 0..1024 {
                    if next == b {
                        return true;
                    }
                    if next.is_null() {
                        return false;
                    }
                    next = GetWindow(next, GW_HWNDNEXT);
                }
                false
            };
            SetWindowPos(
                other,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            assert!(
                above(other, bar) && above(other, video.handle()),
                "unrelated window must cover the entire owned group"
            );
            SetForegroundWindow(video.handle());
            SetWindowPos(
                video.handle(),
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            assert!(
                above(bar, other) && above(video.handle(), other),
                "raising video must raise its overlay group"
            );
            DestroyWindow(other);
            track(&video, Some(bar as usize), Some(panel as usize));
            assert_eq!(Arc::strong_count(&video), references + 1);
            follow(&video);
            let target = video.overlay_tracking.lock().unwrap().target.unwrap();
            let mut actual = RECT::default();
            GetWindowRect(bar, &mut actual);
            assert_eq!((actual.left, actual.top), (target.x, target.y));
            SetWindowPos(
                video.handle(),
                null_mut(),
                200,
                250,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let target = video.overlay_tracking.lock().unwrap().target.unwrap();
            GetWindowRect(bar, &mut actual);
            assert_eq!((actual.left, actual.top), (target.x, target.y));
            assert_ne!(IsWindowVisible(bar), 0);
            let origin = *video.overlay_tracking.lock().unwrap();
            let initial = origin.target.unwrap();
            SendMessageW(bar, WM_ENTERSIZEMOVE, 0, 0);
            SetWindowPos(
                bar,
                null_mut(),
                initial.x + 40,
                initial.y + 30,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            SendMessageW(bar, WM_EXITSIZEMOVE, 0, 0);
            assert_eq!(video.overlay_tracking.lock().unwrap().offset, (40, 30));
            for x in [-300, 50, 400, -100, 200] {
                SetWindowPos(
                    video.handle(),
                    null_mut(),
                    x,
                    100,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                follow(&video);
                assert_eq!(video.overlay_tracking.lock().unwrap().offset, (40, 30));
                let target = video.overlay_tracking.lock().unwrap().target.unwrap();
                GetWindowRect(bar, &mut actual);
                assert_eq!((actual.left, actual.top), (target.x, target.y));
            }
            SetForegroundWindow(panel);
            follow(&video);
            assert_ne!(IsWindowVisible(bar), 0);
            video.toggle_overlay();
            follow(&video);
            assert_ne!(IsWindowVisible(bar), 0);
            assert_eq!(IsWindowVisible(panel), 0);
            GetWindowRect(bar, &mut actual);
            assert_eq!(
                actual.right - actual.left,
                crate::desktop::OVERLAY_MINI as i32
            );
            let mut client_origin = POINT::default();
            ClientToScreen(video.handle(), &mut client_origin);
            let mini = anchor(&video, false, (0, 0)).unwrap();
            let mut client = RECT::default();
            GetClientRect(video.handle(), &mut client);
            assert_eq!(
                mini.x,
                client_origin.x + (client.right - mini.width) / 2,
                "mini controls start centred"
            );
            SendMessageW(bar, WM_ENTERSIZEMOVE, 0, 0);
            let mut proposed = RECT {
                left: client_origin.x - 500,
                top: client_origin.y - 500,
                right: client_origin.x - 300,
                bottom: client_origin.y - 450,
            };
            assert_eq!(
                SendMessageW(bar, WM_MOVING, 0, (&mut proposed as *mut RECT) as isize),
                1
            );
            assert_eq!(
                (proposed.left, proposed.top),
                (client_origin.x, client_origin.y)
            );
            // Simulate renderer/window-mode style restoration during first show.
            // Startup finalization must restore alpha in either initial theme.
            for dark in [true, false] {
                let style = GetWindowLongPtrW(bar, GWL_EXSTYLE);
                SetWindowLongPtrW(
                    bar,
                    GWL_EXSTYLE,
                    (style & !(WS_EX_LAYERED as isize)) | WS_EX_NOREDIRECTIONBITMAP as isize,
                );
                material(raw(bar), dark, true);
                let mut color = 0;
                let mut alpha = 0;
                let mut flags = 0;
                assert_ne!(
                    GetLayeredWindowAttributes(bar, &mut color, &mut alpha, &mut flags),
                    0
                );
                assert_eq!(alpha, crate::desktop::overlay_opacity(true));
                assert_eq!(
                    GetWindowLongPtrW(bar, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP as isize,
                    0
                );
            }
            // Theme changes reapply the material without changing compact alpha.
            material(raw(bar), false, true);
            let mut alpha = 0;
            let mut color = 0;
            let mut flags = 0;
            assert_ne!(
                GetLayeredWindowAttributes(bar, &mut color, &mut alpha, &mut flags),
                0
            );
            assert_eq!(alpha, crate::desktop::overlay_opacity(true));
            SetWindowPos(
                bar,
                null_mut(),
                client_origin.x - 1000,
                client_origin.y - 1000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            GetWindowRect(bar, &mut actual);
            assert_eq!(
                (actual.left, actual.top),
                (client_origin.x, client_origin.y),
                "dragging is constrained before the mouse is released"
            );
            SetWindowPos(
                bar,
                null_mut(),
                client_origin.x,
                actual.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            assert_eq!(
                IsWindowVisible(panel),
                0,
                "collapsed drag must not reveal a tiny flyout"
            );
            SendMessageW(bar, WM_EXITSIZEMOVE, 0, 0);
            video.toggle_overlay();
            follow(&video);
            GetWindowRect(bar, &mut actual);
            assert_eq!(
                actual.left, client_origin.x,
                "expanding must preserve the dragged left edge"
            );
            assert_ne!(IsWindowVisible(bar), 0);
            ShowWindow(video.handle(), SW_MINIMIZE);
            follow(&video);
            assert_eq!(IsWindowVisible(bar), 0);
            ShowWindow(video.handle(), SW_RESTORE);
            follow(&video);
            assert_ne!(IsWindowVisible(bar), 0);
            detach_owner(&video);
            assert!(GetWindow(bar, GW_OWNER).is_null());
            assert!(GetWindow(panel, GW_OWNER).is_null());
            track(&video, Some(bar as usize), Some(panel as usize));
            assert_eq!(video.overlay_tracking.lock().unwrap().bar, None);
            follow(&video);
            DestroyWindow(panel);
            DestroyWindow(bar);
            assert_eq!(Arc::strong_count(&video), references);
        }
        video.close();
    }
    #[test]
    fn flyout_tracks_toolbar_edge_at_physical_dpi_and_preserves_visibility() {
        for scale in [1., 1.5, 2.] {
            let bar = Anchor {
                x: 120,
                y: 80,
                width: (crate::desktop::OVERLAY_WIDTH * scale) as i32,
                height: (crate::desktop::OVERLAY_COLLAPSED * scale) as i32,
                visible: false,
            };
            let panel = flyout_anchor(bar);
            assert_eq!(panel.x + panel.width, bar.x + bar.width);
            assert_eq!(
                panel.y,
                bar.y + ((crate::desktop::OVERLAY_COLLAPSED + 8.) * scale) as i32
            );
            assert_eq!(panel.width, (404. * scale) as i32);
            assert!(!panel.visible);
            assert!(panel.height > bar.height);
        }
    }
    #[test]
    fn restored_geometry_ignores_maximize_and_minimize_and_clips_corners() {
        use raw_window_handle::Win32WindowHandle;
        use std::{
            num::NonZeroIsize,
            ptr::{null, null_mut},
        };
        unsafe {
            let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                WS_POPUP | WS_THICKFRAME,
                100,
                100,
                1320,
                800,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!hwnd.is_null());
            let raw = RawWindowHandle::Win32(Win32WindowHandle::new(
                NonZeroIsize::new(hwnd as isize).unwrap(),
            ));
            material(raw, false, false);
            let mut border = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR as u32,
                (&mut border as *mut u32).cast(),
                4,
            ) == 0
            {
                assert_eq!(
                    border, 0xfffffffe,
                    "native DWM border must be suppressed where supported"
                );
            }
            let normal = restored_size(raw).unwrap();
            let region = CreateRectRgn(0, 0, 0, 0);
            let mut corners = 0u32;
            let native = DwmGetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&mut corners as *mut u32).cast(),
                4,
            ) == 0
                && corners == DWMWCP_ROUND as u32;
            if native {
                assert_eq!(GetWindowRgn(hwnd, region), 0);
            }
            // Exercise the legacy adapter independently of the compositor path.
            windows_sys::Win32::UI::Shell::SetWindowSubclass(hwnd, Some(resize_proc), 1, 0);
            main_shape(hwnd, true, false);
            assert_ne!(GetWindowRgn(hwnd, region), 0);
            assert_eq!(PtInRegion(region, 0, 0), 0);
            assert_ne!(PtInRegion(region, 100, 100), 0);
            let mut rect = RECT::default();
            assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
            for (x, y) in [
                (rect.right - rect.left - 1, 0),
                (0, rect.bottom - rect.top - 1),
                (rect.right - rect.left - 1, rect.bottom - rect.top - 1),
            ] {
                assert_eq!(PtInRegion(region, x, y), 0);
            }
            let mut backdrop = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE as u32,
                (&mut backdrop as *mut u32).cast(),
                4,
            ) == 0
            {
                assert_eq!(
                    backdrop, 1,
                    "no rectangular Mica backing behind the application region"
                );
            }
            windows_sys::Win32::UI::Shell::SetWindowSubclass(
                hwnd,
                Some(resize_proc),
                1,
                usize::from(native),
            );
            main_shape(hwnd, false, native);
            ShowWindow(hwnd, SW_MAXIMIZE);
            assert!(restored_size(raw).is_none());
            assert_eq!(GetWindowRgn(hwnd, region), 0);
            ShowWindow(hwnd, SW_RESTORE);
            assert_eq!(restored_size(raw), Some(normal));
            assert_eq!(GetWindowRgn(hwnd, region) != 0, !native);
            ShowWindow(hwnd, SW_MINIMIZE);
            assert!(restored_size(raw).is_none());
            ShowWindow(hwnd, SW_RESTORE);
            assert_eq!(restored_size(raw), Some(normal));
            DeleteObject(region);
            DestroyWindow(hwnd);
        }
    }
}
