//! Native non-client chrome. The decoded video remains a separate client surface.
use super::{style::Palette, video_window::Window};
use crate::desktop::{self, Appearance};
use std::sync::atomic::Ordering;
use windows_sys::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn color(c: iced::Color) -> u32 {
    (c.r * 255.) as u32 | ((c.g * 255.) as u32) << 8 | ((c.b * 255.) as u32) << 16
}
unsafe fn dpi(hwnd: HWND) -> f32 {
    windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32 / 96.
}
pub(super) unsafe fn calculate(window: &Window, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if window.is_fullscreen() || lp == 0 {
        return 0;
    }
    let rect = if wp != 0 {
        &mut (*(lp as *mut NCCALCSIZE_PARAMS)).rgrc[0]
    } else {
        &mut *(lp as *mut RECT)
    };
    let scale = dpi(window.handle());
    let height = (desktop::CAPTION_HEIGHT * scale).round() as i32;
    // Use the proposed geometry, not IsIconic: during restore Windows may
    // calculate the normal client rectangle before clearing the iconic flag.
    if rect.bottom - rect.top > height {
        rect.top += height;
    }
    0
}
pub(super) unsafe fn hit(window: &Window, lp: LPARAM) -> Option<LRESULT> {
    if window.is_fullscreen() {
        return None;
    }
    let mut r = RECT::default();
    if GetWindowRect(window.handle(), &mut r) == 0 {
        return None;
    }
    let scale = dpi(window.handle());
    let point = (
        (i32::from(lp as i16) - r.left) as f32 / scale,
        (i32::from((lp >> 16) as i16) - r.top) as f32 / scale,
    );
    if let Some(edge) = desktop::resize_edge(
        (
            (r.right - r.left) as f32 / scale,
            (r.bottom - r.top) as f32 / scale,
        ),
        point,
        IsZoomed(window.handle()) != 0,
    ) {
        return Some(match edge {
            (-1, -1) => HTTOPLEFT,
            (1, -1) => HTTOPRIGHT,
            (-1, 1) => HTBOTTOMLEFT,
            (1, 1) => HTBOTTOMRIGHT,
            (-1, 0) => HTLEFT,
            (1, 0) => HTRIGHT,
            (0, -1) => HTTOP,
            _ => HTBOTTOM,
        } as LRESULT);
    }
    if point.1 < desktop::CAPTION_HEIGHT {
        return Some(match desktop::caption_button(point) {
            Some(0) => HTCLOSE,
            Some(1) => HTMINBUTTON,
            Some(2) => HTMAXBUTTON,
            _ => HTCAPTION,
        } as LRESULT);
    }
    Some(HTCLIENT as LRESULT)
}
pub(super) unsafe fn paint(window: &Window) {
    if window.is_fullscreen() {
        return;
    }
    let hwnd = window.handle();
    let dc = GetWindowDC(hwnd);
    if dc.is_null() {
        return;
    }
    let saved = SaveDC(dc);
    let scale = dpi(hwnd);
    let px = |n: f32| (n * scale).round() as i32;
    let p = Palette::new(if window.caption_dark.load(Ordering::Acquire) {
        Appearance::Dark
    } else {
        Appearance::Light
    });
    let blend = |a: f32, b: f32| a * p.glass.a + b * (1. - p.glass.a);
    let bg = iced::Color::from_rgb(
        blend(p.glass.r, p.bg.r),
        blend(p.glass.g, p.bg.g),
        blend(p.glass.b, p.bg.b),
    );
    let mut r = RECT::default();
    GetWindowRect(hwnd, &mut r);
    let mut head = RECT {
        left: 0,
        top: 0,
        right: r.right - r.left,
        bottom: px(desktop::CAPTION_HEIGHT),
    };
    let brush = CreateSolidBrush(color(bg));
    if !brush.is_null() {
        FillRect(dc, &head, brush);
        DeleteObject(brush);
    }
    let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
    for (i, c) in desktop::WINDOW_BUTTON_COLORS.iter().enumerate() {
        let brush =
            CreateSolidBrush(u32::from(c[0]) | u32::from(c[1]) << 8 | u32::from(c[2]) << 16);
        if brush.is_null() {
            continue;
        }
        let old = SelectObject(dc, brush);
        let x = 26. + 24. * i as f32;
        Ellipse(
            dc,
            px(x - 5.),
            px(desktop::CAPTION_CENTER - 5.),
            px(x + 5.),
            px(desktop::CAPTION_CENTER + 5.),
        );
        SelectObject(dc, old);
        DeleteObject(brush);
    }
    SelectObject(dc, old_pen);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, color(p.fg));
    let font = CreateFontW(
        -px(16.),
        0,
        0,
        0,
        600,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        wide(desktop::FONT_FAMILY).as_ptr(),
    );
    let old_font = if !font.is_null() {
        SelectObject(dc, font)
    } else {
        std::ptr::null_mut()
    };
    head.left = px(118.);
    let title = wide("EvoParseq");
    DrawTextW(
        dc,
        title.as_ptr(),
        (title.len() - 1) as i32,
        &mut head,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    if !font.is_null() {
        SelectObject(dc, old_font);
        DeleteObject(font);
    }
    RestoreDC(dc, saved);
    ReleaseDC(hwnd, dc);
}
