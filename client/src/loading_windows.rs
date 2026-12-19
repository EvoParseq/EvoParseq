//! Startup only. Tiny-skia renders one opaque logo directly in DIB order.
use crate::startup_logo::{Logo, SIDE};
use crate::stream_loading::{self, Frame};
use windows_sys::Win32::{
    Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::*,
};
const TIMER: usize = 0x4556;

thread_local! {
    static LOGO: std::cell::RefCell<Option<Logo>> = const {std::cell::RefCell::new(None)};
}

fn region(rect: RECT) -> RECT {
    let left = (rect.right + rect.left - SIDE) / 2;
    let top = (rect.bottom + rect.top - SIDE) / 2;
    RECT {
        left,
        top,
        right: left + SIDE,
        bottom: top + SIDE,
    }
}
unsafe fn draw(dc: HDC, area: RECT, frame: Frame) -> bool {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIDE,
            biHeight: -SIDE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    LOGO.with(|slot| {
        let mut logo = slot.borrow_mut();
        let Some(logo) = logo.as_mut() else {
            return false;
        };
        let pixels = logo.render(frame, COLORS.with(|c| c.get().0));
        StretchDIBits(
            dc,
            area.left,
            area.top,
            SIDE,
            SIDE,
            0,
            0,
            SIDE,
            SIDE,
            pixels.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        ) > 0
    })
}
thread_local! {
    static COLORS:std::cell::Cell<(u32,u32)>=std::cell::Cell::new(crate::gui::startup_colors(true));
}
unsafe fn background(dc: HDC, rect: &RECT) {
    let old = SetDCBrushColor(dc, COLORS.with(|c| c.get().0));
    FillRect(dc, rect, GetStockObject(DC_BRUSH) as HBRUSH);
    SetDCBrushColor(dc, old);
}
pub(crate) unsafe fn appearance(parent: HWND, dark: bool) {
    let child = GetDlgItem(parent, TILE);
    if !child.is_null() {
        COLORS.with(|c| c.set(crate::gui::startup_colors(dark)));
        InvalidateRect(child, std::ptr::null(), 0);
    }
}
// Only the logo is dirty on an ordinary animation tick. Labels, the
// background and the font need work only on exposure or a state change.
unsafe fn paint(dc: HDC, rect: RECT, dirty: RECT, frame: Frame) -> bool {
    let area = region(rect);
    let complete = dirty.left < area.left
        || dirty.top < area.top
        || dirty.right > area.right
        || dirty.bottom > area.bottom;
    if complete {
        let saved = SaveDC(dc);
        if saved != 0 {
            ExcludeClipRect(dc, area.left, area.top, area.right, area.bottom);
            background(dc, &rect);
            RestoreDC(dc, saved);
        } else {
            background(dc, &rect);
        }
        label(dc, rect, frame);
    }
    // A partial exposure outside the logo can legitimately blit zero lines.
    if RectVisible(dc, &area) == 0 || draw(dc, area, frame) {
        return true;
    }
    background(dc, &area);
    let side = stream_loading::SIZE as i32;
    let offset = (SIDE - side) / 2;
    DrawIconEx(
        dc,
        area.left + offset,
        area.top + offset,
        crate::branding::icon(),
        side,
        side,
        0,
        std::ptr::null_mut(),
        DI_NORMAL,
    );
    false
}
unsafe fn label(dc: HDC, rect: RECT, frame: Frame) {
    let center_y = (rect.top + rect.bottom) as f32 / 2.;
    let saved = SaveDC(dc);
    let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
    let font = CreateFontW(
        -(stream_loading::FONT_SIZE as i32),
        0,
        0,
        0,
        FW_NORMAL as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        DEFAULT_QUALITY as u32,
        DEFAULT_PITCH as u32,
        face.as_ptr(),
    );
    let old = SelectObject(dc, font);
    SetTextColor(dc, COLORS.with(|c| c.get().1));
    SetBkMode(dc, TRANSPARENT as i32);
    let mut text_rect = RECT {
        left: rect.left,
        top: (center_y + stream_loading::TEXT_OFFSET) as i32,
        right: rect.right,
        bottom: rect.bottom,
    };
    let text: Vec<u16> = frame.text.encode_utf16().collect();
    DrawTextW(
        dc,
        text.as_ptr(),
        text.len() as i32,
        &mut text_rect,
        DT_CENTER | DT_NOPREFIX | DT_WORDBREAK,
    );
    SelectObject(dc, old);
    DeleteObject(font);
    RestoreDC(dc, saved);
}

// One startup tile per stream UI thread. Its own paint DC is independent
// of the decoder's swapchain. The tile is never a top-level window.
thread_local! {
    static STARTUP: std::cell::RefCell<Option<stream_loading::Loading>> = const { std::cell::RefCell::new(None) };
}
const TILE: i32 = 0x4556;

pub(crate) unsafe fn start(parent: HWND, dark: bool) {
    let class = windows_sys::w!("EvoParseq.StartupTile");
    let instance = GetModuleHandleW(std::ptr::null());
    RegisterClassW(&WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(tile_proc),
        hInstance: instance,
        lpszClassName: class,
        ..std::mem::zeroed()
    });
    let child = CreateWindowExW(
        WS_EX_NOACTIVATE,
        class,
        std::ptr::null(),
        WS_CHILD | WS_DISABLED | WS_CLIPSIBLINGS,
        0,
        0,
        0,
        0,
        parent,
        TILE as usize as HMENU,
        instance,
        std::ptr::null(),
    );
    if child.is_null() {
        return;
    }
    let logo = Logo::new();
    let available = logo.is_some();
    LOGO.with(|s| s.replace(logo));
    let mut loading = stream_loading::Loading::new(std::time::Instant::now());
    if !available || SetTimer(child, TIMER, 10, None) == 0 {
        loading.disable_animation();
    }
    STARTUP.with(|s| s.replace(Some(loading)));
    appearance(parent, dark);
    resize(parent);
    ShowWindow(child, SW_SHOWNOACTIVATE);
}

pub(crate) unsafe fn resize(parent: HWND) {
    let child = GetDlgItem(parent, TILE);
    let mut rect = RECT::default();
    if !child.is_null() && GetClientRect(parent, &mut rect) != 0 {
        SetWindowPos(
            child,
            HWND_TOP,
            0,
            0,
            rect.right,
            rect.bottom,
            SWP_NOACTIVATE,
        );
    }
}

pub(crate) unsafe fn finish(parent: HWND) {
    let child = GetDlgItem(parent, TILE);
    if !child.is_null() {
        DestroyWindow(child);
    }
}

unsafe extern "system" fn tile_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_ERASEBKGND => 1,
        WM_TIMER if wp == TIMER => {
            let mut bounds = RECT::default();
            if IsIconic(GetParent(hwnd)) == 0
                && IsWindowVisible(hwnd) != 0
                && GetClientRect(hwnd, &mut bounds) != 0
                && STARTUP.with(|s| {
                    s.borrow_mut()
                        .as_mut()
                        .is_some_and(|l| l.tick(std::time::Instant::now()))
                })
            {
                InvalidateRect(hwnd, &region(bounds), 0);
            }
            0
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rect = RECT::default();
            let frame = STARTUP.with(|s| {
                s.borrow()
                    .as_ref()
                    .and_then(|l| l.frame(std::time::Instant::now()))
            });
            if !dc.is_null() && GetClientRect(hwnd, &mut rect) != 0 {
                if let Some(frame) = frame {
                    let buffered = paint(dc, rect, ps.rcPaint, frame);
                    if !frame.animated || !buffered {
                        let stopped = KillTimer(hwnd, TIMER);
                        if !frame.animated && stopped != 0 {
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        }
                    }
                    if frame.animated && !buffered {
                        STARTUP.with(|s| {
                            if let Some(l) = s.borrow_mut().as_mut() {
                                l.disable_animation();
                            }
                        });
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER);
            if let Some(mut loading) = STARTUP.with(|s| s.take()) {
                loading.finish();
            }
            LOGO.with(|s| s.take());
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct RestorePalette((u32, u32));
    impl Drop for RestorePalette {
        fn drop(&mut self) {
            COLORS.with(|c| c.set(self.0));
        }
    }

    #[test]
    fn tile_tracks_client_and_retires_permanently_after_first_video() {
        let _palette = RestorePalette(COLORS.with(|c| c.get()));
        let window = crate::gui::video_window::Window::create_native().unwrap();
        unsafe {
            let parent = window.handle();
            start(parent, false);
            assert_eq!(COLORS.with(|c| c.get()), crate::gui::startup_colors(false));
            appearance(parent, true);
            assert_eq!(COLORS.with(|c| c.get()), crate::gui::startup_colors(true));
            let tile = GetDlgItem(parent, TILE);
            assert!(!tile.is_null());
            assert_eq!(GetParent(tile), parent);
            SendMessageW(tile, WM_TIMER, TIMER, 0);
            UpdateWindow(tile);
            assert_eq!(SendMessageW(tile, WM_ERASEBKGND, 0, 0), 1);
            let mut client = RECT::default();
            let mut bounds = RECT::default();
            GetClientRect(parent, &mut client);
            GetWindowRect(tile, &mut bounds);
            let mut at = POINT {
                x: bounds.left,
                y: bounds.top,
            };
            ScreenToClient(parent, &mut at);
            assert_eq!((at.x, at.y), (0, 0));
            assert_eq!(bounds.right - bounds.left, client.right);
            assert_eq!(bounds.bottom - bounds.top, client.bottom);
            let generation = window.begin_video();
            window.set_video_ready_for(generation, true);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, parent, WM_APP, WM_APP + 32, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
            assert!(GetDlgItem(parent, TILE).is_null());
            window.finish_video(generation);
            resize(parent);
            assert!(GetDlgItem(parent, TILE).is_null());
            finish(parent);
            window.close();
        }
    }

    #[test]
    fn raster_blit_respects_both_window_palettes() {
        let _palette = RestorePalette(COLORS.with(|c| c.get()));
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, 640, 400);
            ReleaseDC(std::ptr::null_mut(), screen);
            let old = SelectObject(dc, bitmap);
            let rect = RECT {
                left: 0,
                top: 0,
                right: 640,
                bottom: 400,
            };
            let now = std::time::Instant::now();
            let loading = stream_loading::Loading::new(now);
            LOGO.with(|s| s.replace(Logo::new()));
            for dark in [true, false] {
                let colors = crate::gui::startup_colors(dark);
                COLORS.with(|c| c.set(colors));
                let frame = loading.frame(now).unwrap();
                assert!(paint(dc, rect, rect, frame));
                assert_eq!(GetPixel(dc, 5, 5), colors.0);
                assert_eq!(GetPixel(dc, 241, 121), colors.0);
                assert_eq!(
                    GetPixel(dc, 320, 200),
                    crate::branding::colorref([230, 247, 255])
                );
                assert!(paint(dc, rect, region(rect), frame));
            }
            LOGO.with(|s| s.take());
            // Synthetic bitmap only. The clipped update must change the exposed
            // corner without touching the marker in the centre of the icon.
            let marker = 0x00ff00ff;
            assert_ne!(SetPixelV(dc, 320, 200, marker), 0);
            assert_ne!(SetPixelV(dc, 5, 5, marker), 0);
            let frame = loading.frame(now).unwrap();
            let saved = SaveDC(dc);
            assert_ne!(saved, 0);
            IntersectClipRect(dc, 0, 0, 20, 20);
            let painted = paint(dc, rect, rect, frame);
            let restored = RestoreDC(dc, saved);
            assert_ne!(restored, 0);
            assert!(painted);
            assert_eq!(GetPixel(dc, 320, 200), marker);
            assert_eq!(GetPixel(dc, 5, 5), COLORS.with(|c| c.get().0));
            assert!(!paint(dc, rect, rect, loading.frame(now).unwrap()));
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
        }
    }
}
