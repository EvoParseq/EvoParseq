//! Startup-only GDI+ image rendering; no decoder surfaces or video pixels.
use crate::stream_loading::{self, Frame};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Gdi::*, GdiPlus as gdip},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::*,
};
pub const TIMER: usize = 0x4556;

struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    size: (i32, i32),
}
impl Canvas {
    unsafe fn new(reference: HDC, width: i32, height: i32) -> Option<Self> {
        let dc = CreateCompatibleDC(reference);
        if dc.is_null() {
            return None;
        }
        let bitmap = CreateCompatibleBitmap(reference, width, height);
        if bitmap.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bitmap);
        if old.is_null() {
            DeleteObject(bitmap);
            DeleteDC(dc);
            return None;
        }
        Some(Self {
            dc,
            bitmap,
            old,
            size: (width, height),
        })
    }
}
impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

// Thread-local graphics remain on the existing window UI thread. The guard
// surrounds its message loop, replacing GDI+'s optional background thread with
// the documented notification hook on that same loop.
thread_local! {
    static RENDERER: std::cell::RefCell<Option<Renderer>> = const { std::cell::RefCell::new(None) };
    static PAINT_CANVAS: std::cell::RefCell<Option<Canvas>> = const { std::cell::RefCell::new(None) };
}
pub struct Runtime(std::marker::PhantomData<std::rc::Rc<()>>);
impl Runtime {
    pub fn start() -> Self {
        RENDERER.with(|slot| *slot.borrow_mut() = unsafe { Renderer::new() });
        Self(std::marker::PhantomData)
    }
    pub fn available(&self) -> bool {
        RENDERER.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|renderer| !renderer.image.is_null())
        })
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        PAINT_CANVAS.with(|slot| drop(slot.borrow_mut().take()));
        RENDERER.with(|slot| drop(slot.borrow_mut().take()));
    }
}
struct Renderer {
    token: usize,
    hook: Option<usize>,
    image: *mut gdip::GpImage,
    icon: HICON,
    size: (u32, u32),
}
impl Renderer {
    fn unavailable(stage: &'static str, status: i32) -> Option<Self> {
        crate::event_log::record(
            "WARN",
            "startup_logo_renderer_unavailable",
            serde_json::json!({"stage":stage,"status":status}),
        );
        #[cfg(test)]
        eprintln!("Startup graphics unavailable: {stage}, status {status}");
        None
    }
    unsafe fn new() -> Option<Self> {
        let input = gdip::GdiplusStartupInput {
            GdiplusVersion: 1,
            SuppressBackgroundThread: 1,
            SuppressExternalCodecs: 1,
            ..Default::default()
        };
        let mut token = 0;
        let mut output = gdip::GdiplusStartupOutput::default();
        let status = gdip::GdiplusStartup(&mut token, &input, &mut output);
        if status != gdip::Ok {
            return Self::unavailable("startup", status);
        }
        let mut hook = 0;
        let status = gdip::GdiplusNotificationHook(&mut hook);
        let hook = if status == gdip::Ok {
            Some(hook)
        } else {
            // Other Windows components may have initialized the process-wide
            // GDI+ engine with its standard notification mechanism already.
            // Release our suppressed lease and use the supported normal mode;
            // do not infer that a failed hook means graphics are unavailable.
            gdip::GdiplusShutdown(token);
            crate::event_log::record(
                "INFO",
                "startup_logo_notification_fallback",
                serde_json::json!({"hook_status":status}),
            );
            let normal = gdip::GdiplusStartupInput {
                SuppressBackgroundThread: 0,
                ..input
            };
            let status = gdip::GdiplusStartup(&mut token, &normal, &mut output);
            if status != gdip::Ok {
                return Self::unavailable("notification_fallback_startup", status);
            }
            None
        };
        let mut renderer = Self {
            token,
            hook,
            image: std::ptr::null_mut(),
            icon: std::ptr::null_mut(),
            size: (0, 0),
        };
        // 256 px is the embedded icon's full supported Win32 size. Retain the
        // image once per window rather than decoding/resampling a 96 px icon
        // on every animation frame.
        renderer.icon = LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            std::ptr::without_provenance(1),
            IMAGE_ICON,
            256,
            256,
            0,
        ) as HICON;
        let mut bitmap = std::ptr::null_mut();
        let status = gdip::GdipCreateBitmapFromHICON(renderer.icon, &mut bitmap);
        if status != gdip::Ok {
            return Self::unavailable("icon_bitmap", status);
        }
        renderer.image = bitmap.cast();
        if gdip::GdipGetImageWidth(renderer.image, &mut renderer.size.0) != gdip::Ok
            || gdip::GdipGetImageHeight(renderer.image, &mut renderer.size.1) != gdip::Ok
            || renderer.size.0 == 0
            || renderer.size.1 == 0
        {
            return Self::unavailable("image_dimensions", -1);
        }
        Some(renderer)
    }
    unsafe fn retire_image(&mut self) {
        if !self.image.is_null() {
            gdip::GdipDisposeImage(self.image);
            self.image = std::ptr::null_mut();
        }
        if !self.icon.is_null() {
            DestroyIcon(self.icon);
            self.icon = std::ptr::null_mut();
        }
    }
    unsafe fn draw(&self, dc: HDC, center: [f32; 2], frame: Frame) -> bool {
        if self.image.is_null() {
            return false;
        }
        let mut raw = std::ptr::null_mut();
        if gdip::GdipCreateFromHDC(dc, &mut raw) != gdip::Ok {
            return false;
        }
        let graphics = Graphics(raw);
        let configured =
            gdip::GdipSetInterpolationMode(graphics.0, gdip::InterpolationModeHighQualityBicubic)
                == gdip::Ok
                && gdip::GdipSetPixelOffsetMode(graphics.0, gdip::PixelOffsetModeHighQuality)
                    == gdip::Ok
                && gdip::GdipSetSmoothingMode(graphics.0, gdip::SmoothingModeAntiAlias) == gdip::Ok;
        if !configured {
            return false;
        }
        let points = frame
            .corners(center)
            .map(|[x, y]| gdip::PointF { X: x, Y: y });
        gdip::GdipDrawImagePointsRect(
            graphics.0,
            self.image,
            points.as_ptr(),
            3,
            0.,
            0.,
            self.size.0 as f32,
            self.size.1 as f32,
            gdip::UnitPixel,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
        ) == gdip::Ok
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            self.retire_image();
            if let Some(hook) = self.hook {
                gdip::GdiplusNotificationUnhook(hook);
            }
            gdip::GdiplusShutdown(self.token);
        }
    }
}
struct Graphics(*mut gdip::GpGraphics);
impl Drop for Graphics {
    fn drop(&mut self) {
        unsafe {
            gdip::GdipDeleteGraphics(self.0);
        }
    }
}

/// Release the cached branding image after initial video, keeping notification
/// hook/shutdown paired with the lifetime of the existing UI message loop.
pub fn video_started() {
    PAINT_CANVAS.with(|slot| drop(slot.borrow_mut().take()));
    RENDERER.with(|slot| {
        if let Some(renderer) = slot.borrow_mut().as_mut() {
            unsafe {
                renderer.retire_image();
            }
        }
    });
}
unsafe fn logo(dc: HDC, center: [f32; 2], frame: Frame) -> bool {
    let drawn = RENDERER.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|renderer| renderer.draw(dc, center, frame))
    });
    if !drawn {
        // Cosmetic graphics failure must not prevent connecting or presenting.
        let size = stream_loading::SIZE as i32;
        DrawIconEx(
            dc,
            center[0] as i32 - size / 2,
            center[1] as i32 - size / 2,
            crate::branding::icon(),
            size,
            size,
            0,
            std::ptr::null_mut(),
            DI_NORMAL,
        );
    }
    drawn
}
/// Bounded local UI tile: never a decoded-frame surface or whole-screen buffer.
/// Its full width accommodates every current startup label at the shared font.
pub fn region(rect: RECT) -> RECT {
    let x = (rect.left + rect.right) / 2;
    let y = (rect.top + rect.bottom) / 2;
    RECT {
        left: (x - 320).max(rect.left),
        top: (y - 160).max(rect.top),
        right: (x + 320).min(rect.right),
        bottom: (y + 160).min(rect.bottom),
    }
}
/// Compose the black background, smooth logo and text off-screen, then perform
/// one visible tile blit. Reuse its bounded bitmap until resize/first video/end.
pub unsafe fn paint(dc: HDC, rect: RECT, frame: Frame) -> bool {
    let tile = region(rect);
    let size = (tile.right - tile.left, tile.bottom - tile.top);
    if size.0 <= 0 || size.1 <= 0 {
        return true;
    }
    let saved = SaveDC(dc);
    if saved != 0 {
        ExcludeClipRect(dc, tile.left, tile.top, tile.right, tile.bottom);
        FillRect(dc, &rect, GetStockObject(BLACK_BRUSH) as HBRUSH);
        RestoreDC(dc, saved);
        let committed = PAINT_CANVAS.with(|slot| {
            let mut cached = slot.borrow_mut();
            if cached.as_ref().is_none_or(|canvas| canvas.size != size) {
                *cached = Canvas::new(dc, size.0, size.1);
            }
            let Some(canvas) = cached.as_ref() else {
                return false;
            };
            let local = RECT {
                left: 0,
                top: 0,
                right: size.0,
                bottom: size.1,
            };
            FillRect(canvas.dc, &local, GetStockObject(BLACK_BRUSH) as HBRUSH);
            let layout = RECT {
                left: rect.left - tile.left,
                top: rect.top - tile.top,
                right: rect.right - tile.left,
                bottom: rect.bottom - tile.top,
            };
            contents(canvas.dc, layout, frame);
            BitBlt(
                dc, tile.left, tile.top, size.0, size.1, canvas.dc, 0, 0, SRCCOPY,
            ) != 0
        });
        if committed {
            return true;
        }
    }
    // Allocation/blit failure is cosmetic. The caller stops animation and
    // schedules one explicit static unavailable message, never a repaint loop.
    FillRect(dc, &rect, GetStockObject(BLACK_BRUSH) as HBRUSH);
    contents(dc, rect, frame);
    false
}
unsafe fn contents(dc: HDC, rect: RECT, frame: Frame) {
    let center = [
        (rect.left + rect.right) as f32 / 2.,
        (rect.top + rect.bottom) as f32 / 2.,
    ];
    logo(dc, center, frame);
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
    SetTextColor(dc, 0x00ffffff);
    SetBkMode(dc, TRANSPARENT as i32);
    let mut text_rect = RECT {
        left: rect.left,
        top: (center[1] + stream_loading::TEXT_OFFSET) as i32,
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

pub(crate) unsafe fn start(parent: HWND) -> Option<Runtime> {
    let class = windows_sys::w!("EvoParseq.StartupTile");
    let instance = GetModuleHandleW(std::ptr::null());
    RegisterClassW(&WNDCLASSW {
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
        return None;
    }
    let runtime = Runtime::start();
    let mut loading = stream_loading::Loading::new(std::time::Instant::now());
    if !runtime.available() || SetTimer(child, TIMER, stream_loading::FRAME_MS as u32, None) == 0 {
        loading.disable_animation();
    }
    STARTUP.with(|s| s.replace(Some(loading)));
    resize(parent);
    ShowWindow(child, SW_SHOWNOACTIVATE);
    Some(runtime)
}

pub(crate) unsafe fn resize(parent: HWND) {
    let child = GetDlgItem(parent, TILE);
    let mut rect = RECT::default();
    if !child.is_null() && GetClientRect(parent, &mut rect) != 0 {
        let area = region(rect);
        SetWindowPos(
            child,
            HWND_TOP,
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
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
            if IsIconic(GetParent(hwnd)) == 0 && IsWindowVisible(hwnd) != 0 {
                InvalidateRect(hwnd, std::ptr::null(), 0);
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
                    let buffered = paint(dc, rect, frame);
                    if !frame.animated || !buffered {
                        KillTimer(hwnd, TIMER);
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
            video_started();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tile_tracks_client_and_retires_permanently_after_first_video() {
        let window = crate::gui::video_window::Window::create_native().unwrap();
        unsafe {
            let parent = window.handle();
            let _runtime = start(parent).unwrap();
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
            assert_eq!(at.x, region(client).left);
            assert_eq!(at.y, region(client).top);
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
    fn buffered_tile_matches_complete_composition_and_reuses_bounded_storage() {
        let _runtime = Runtime::start();
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let target = Canvas::new(screen, 900, 700).unwrap();
            let reference = Canvas::new(screen, 900, 700).unwrap();
            ReleaseDC(std::ptr::null_mut(), screen);
            let start = std::time::Instant::now();
            let loading = stream_loading::Loading::new(start);
            let mut unavailable = stream_loading::Loading::new(start);
            unavailable.disable_animation();
            let frames = [
                loading.frame(start).unwrap(),
                loading
                    .frame(start + std::time::Duration::from_millis(1500))
                    .unwrap(),
                loading.frame(start + stream_loading::MAX_WAIT).unwrap(),
                unavailable.frame(start).unwrap(),
            ];
            for (width, height) in [(900, 700), (400, 240)] {
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                };
                let mut cached = None;
                for frame in frames {
                    FillRect(reference.dc, &rect, GetStockObject(BLACK_BRUSH) as HBRUSH);
                    contents(reference.dc, rect, frame);
                    assert!(paint(target.dc, rect, frame));
                    for y in (0..height).step_by(8) {
                        for x in (0..width).step_by(8) {
                            let expected = GetPixel(reference.dc, x, y);
                            let actual = GetPixel(target.dc, x, y);
                            for shift in [0, 8, 16] {
                                assert!(
                                    ((expected >> shift) & 255).abs_diff((actual >> shift) & 255)
                                        <= 2,
                                    "Buffered composition differs at ({x},{y})"
                                );
                            }
                        }
                    }
                    let (bitmap, size) = PAINT_CANVAS.with(|slot| {
                        let borrow = slot.borrow();
                        let canvas = borrow.as_ref().unwrap();
                        (canvas.bitmap as usize, canvas.size)
                    });
                    assert!(size.0 <= 640 && size.1 <= 320);
                    if let Some(previous) = cached {
                        assert_eq!(bitmap, previous);
                    }
                    cached = Some(bitmap);
                }
            }
            SetPixelV(target.dc, 5, 5, 0x0000ff);
            assert!(paint(target.dc, RECT::default(), frames[0]));
            assert_eq!(GetPixel(target.dc, 5, 5), 0x0000ff);
            video_started();
            assert!(PAINT_CANVAS.with(|slot| slot.borrow().is_none()));
        }
    }
    #[test]
    fn existing_default_notification_engine_is_supported() {
        // A fresh test process establishes the default engine first, independent
        // of other GUI fixtures' initialization order. No account/profile/session.
        const FIXTURE: &str = "EVOPARSEQ_TEST_GDIPLUS_DEFAULT_ENGINE";
        if std::env::var_os(FIXTURE).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "loading_windows::tests::existing_default_notification_engine_is_supported",
                    "--nocapture",
                ])
                .env(FIXTURE, "1")
                .status()
                .unwrap();
            assert!(
                status.success(),
                "Existing default GDI+ engine must remain usable"
            );
            return;
        }
        struct Engine(usize);
        impl Drop for Engine {
            fn drop(&mut self) {
                unsafe {
                    gdip::GdiplusShutdown(self.0);
                }
            }
        }
        unsafe {
            let normal = gdip::GdiplusStartupInput {
                GdiplusVersion: 1,
                SuppressExternalCodecs: 1,
                ..Default::default()
            };
            let mut token = 0;
            let mut output = gdip::GdiplusStartupOutput::default();
            assert_eq!(
                gdip::GdiplusStartup(&mut token, &normal, &mut output),
                gdip::Ok
            );
            let _existing = Engine(token);
            let runtime = Runtime::start();
            assert!(runtime.available());
            assert!(RENDERER.with(|slot| slot.borrow().as_ref().unwrap().hook.is_none()));
            let screen = GetDC(std::ptr::null_mut());
            let canvas = Canvas::new(screen, 200, 200).unwrap();
            ReleaseDC(std::ptr::null_mut(), screen);
            let frame = stream_loading::Loading::new(std::time::Instant::now())
                .frame(std::time::Instant::now())
                .unwrap();
            assert!(logo(canvas.dc, [100., 100.], frame));
            video_started();
            assert!(!runtime.available());
        }
    }
    #[test]
    fn startup_logo_raster_is_centered_rotated_and_resources_can_be_reused() {
        // Reproduce the real launcher-first order: LR_SHARED may otherwise
        // hide a small icon in its cache before the startup renderer exists.
        unsafe {
            crate::branding::icon();
            crate::branding::launcher_icon();
        }
        let _runtime = Runtime::start();
        // Offline logo-only fixture; never reads a live decoded frame.
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let canvas = Canvas::new(screen, 480, 400).unwrap();
            ReleaseDC(std::ptr::null_mut(), screen);
            let start = std::time::Instant::now();
            let loading = stream_loading::Loading::new(start);
            let rect = RECT {
                left: 0,
                top: 0,
                right: 480,
                bottom: 400,
            };
            let cached = RENDERER.with(|slot| {
                let borrow = slot.borrow();
                let renderer = borrow.as_ref().unwrap();
                assert_eq!(renderer.size, (256, 256));
                renderer.image as usize
            });
            let mut signatures = Vec::new();
            for elapsed in [0, 1500, 3000, 120000] {
                FillRect(canvas.dc, &rect, GetStockObject(BLACK_BRUSH) as HBRUSH);
                let frame = loading
                    .frame(start + std::time::Duration::from_millis(elapsed))
                    .unwrap();
                assert!(logo(canvas.dc, [240., 200.], frame));
                assert!(paint(canvas.dc, rect, frame));
                assert_eq!(GetPixel(canvas.dc, 20, 20), 0);
                let mut colored = 0;
                let mut signature = 0u64;
                for y in (120..280).step_by(4) {
                    for x in (160..320).step_by(4) {
                        let pixel = GetPixel(canvas.dc, x, y);
                        if pixel != 0 {
                            colored += 1;
                        }
                        signature = signature.wrapping_mul(31).wrapping_add(pixel as u64);
                    }
                }
                assert!(colored > 20, "Embedded logo must be visible at the centre");
                signatures.push(signature);
            }
            assert_ne!(signatures[0], signatures[1]);
            assert_ne!(signatures[1], signatures[2]);
            let frame = Frame {
                angle: 0.,
                scale: 1.,
                ..loading.frame(start).unwrap()
            };
            let samples: Vec<_> = [0.1, 0.2]
                .into_iter()
                .map(|offset| {
                    FillRect(canvas.dc, &rect, GetStockObject(BLACK_BRUSH) as HBRUSH);
                    assert!(logo(canvas.dc, [240. + offset, 200. + offset], frame));
                    (180..300)
                        .map(|x| GetPixel(canvas.dc, x, 200))
                        .collect::<Vec<_>>()
                })
                .collect();
            assert_ne!(
                samples[0], samples[1],
                "Subpixel geometry must retain fractional-pixel sampling"
            );
            assert_eq!(
                RENDERER.with(|slot| slot.borrow().as_ref().unwrap().image as usize),
                cached
            );
            video_started();
            assert!(!logo(
                canvas.dc,
                [240., 200.],
                loading.frame(start).unwrap()
            ));
            video_started(); // Idempotent release; Runtime still owns its hook.
        }
    }
}
