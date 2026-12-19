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
pub(crate) fn startup_colors(dark: bool) -> (u32, u32) {
    let palette = Palette::new(if dark {
        Appearance::Dark
    } else {
        Appearance::Light
    });
    (color(palette.bg), color(palette.fg))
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
    // These are opaque caption pixels, not video frames. Blend antialiased
    // circle edges into the actual caption background; no pen/native outline.
    let size = px(10.).clamp(1, 128) as u32;
    for (i, c) in desktop::WINDOW_BUTTON_COLORS.iter().enumerate() {
        let pixels = circle_pixels(
            size,
            *c,
            [
                (bg.r * 255.) as u8,
                (bg.g * 255.) as u8,
                (bg.b * 255.) as u8,
            ],
        );
        let bitmap = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        SetDIBitsToDevice(
            dc,
            px(21. + 24. * i as f32),
            px(desktop::CAPTION_CENTER - 5.),
            size,
            size,
            0,
            0,
            0,
            size,
            pixels.as_ptr().cast(),
            &bitmap,
            DIB_RGB_COLORS,
        );
    }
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

/// One-pixel coverage ramp in physical pixels, blended onto the same background
/// as the rest of the non-client area. No transparency key or white matte.
fn circle_pixels(size: u32, foreground: [u8; 3], background: [u8; 3]) -> Vec<u32> {
    let radius = size as f32 / 2.;
    let mut pixels = Vec::with_capacity((size * size) as usize);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - radius;
            let dy = y as f32 + 0.5 - radius;
            let coverage = (radius + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0., 1.);
            let channel = |i: usize| {
                (background[i] as f32 + (foreground[i] as f32 - background[i] as f32) * coverage)
                    .round() as u32
            };
            pixels.push(channel(2) | channel(1) << 8 | channel(0) << 16);
        }
    }
    pixels
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caption_circles_have_symmetric_antialiasing_without_a_white_matte() {
        for size in [10, 15, 20, 30, 128] {
            for background in [[24, 28, 35], [244, 246, 252]] {
                let fg = [255, 95, 87];
                let pixels = circle_pixels(size, fg, background);
                assert_eq!(pixels.len(), (size * size) as usize);
                let rgb = |p: u32| [(p >> 16) as u8, (p >> 8) as u8, p as u8];
                assert_eq!(rgb(pixels[0]), background);
                assert_eq!(rgb(pixels[(size / 2 * size + size / 2) as usize]), fg);
                let mut blended = false;
                for y in 0..size {
                    for x in 0..size {
                        let p = pixels[(y * size + x) as usize];
                        assert_eq!(p, pixels[(y * size + size - 1 - x) as usize]);
                        assert_eq!(p, pixels[((size - 1 - y) * size + x) as usize]);
                        let c = rgb(p);
                        blended |= c != fg && c != background;
                        for i in 0..3 {
                            assert!((fg[i].min(background[i])..=fg[i].max(background[i]))
                                .contains(&c[i]));
                        }
                    }
                }
                assert!(blended);
            }
        }
    }
}
