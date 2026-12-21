//! Foreground-only documented Win32 raw mouse and keyboard capture.
use super::video_window::Window;
use std::{
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::ClientToScreen,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::*, WindowsAndMessaging::*},
};

static TARGET: AtomicUsize = AtomicUsize::new(0);
pub const SHORTCUT: u32 = WM_APP + 17;
static DOWN: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];

#[derive(Default)]
pub struct Capture {
    raw: bool,
    camera: bool,
    image: Option<evoparseq_core::cursor_image::Image>,
    edge: Option<([i32; 4], evoparseq_core::cursor_image::platform::Cursor)>,
    last_cursor: usize,
    clipped: Option<[i32; 4]>,
    absolute_drag: bool,
    hook: usize,
}
impl Capture {
    pub unsafe fn capture_lost(&mut self, window: &Window, transferred: bool) {
        if self.absolute_drag {
            if transferred || KeyboardAndMouse::GetFocus() != window.handle() {
                self.release_clip();
            } else {
                // WM_CAPTURECHANGED runs after the final button has been cleared.
                // Restore the configured confinement without taking capture again.
                self.update(window);
            }
        }
    }
    unsafe fn release_clip(&mut self) {
        self.absolute_drag = false;
        if self.clipped.is_some() {
            ClipCursor(null());
            self.clipped = None;
        }
    }
    pub unsafe fn release(&mut self) {
        self.release_clip();
        if self.raw {
            let device = RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 2,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: null_mut(),
            };
            RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32);
            self.raw = false;
        }
        for key in &DOWN {
            key.store(false, Ordering::Relaxed);
        }
        if self.hook != 0 {
            TARGET.store(0, Ordering::Release);
            UnhookWindowsHookEx(self.hook as HHOOK);
            self.hook = 0;
        }
    }
    // Only the cursor bitmap is cropped. Keep the hotspot free to reach every pixel.
    pub unsafe fn shape(&mut self, window: &Window, cursor: HCURSOR) {
        if cursor.is_null() || !self.raw || self.camera || self.clipped.is_none() {
            SetCursor(cursor);
            return;
        }
        if self.last_cursor != cursor as usize {
            SetCursor(cursor);
            self.last_cursor = cursor as usize;
            self.edge = None;
            self.image = evoparseq_core::cursor_image::platform::capture().ok();
        }
        let mut pos = POINT::default();
        let mut bounds = RECT::default();
        if let Some(image) = &self.image {
            if GetCursorPos(&mut pos) != 0
                && windows_sys::Win32::Graphics::Gdi::ScreenToClient(window.handle(), &mut pos) != 0
                && GetClientRect(window.handle(), &mut bounds) != 0
            {
                let x = pos.x - i32::from(image.hotspot.0);
                let y = pos.y - i32::from(image.hotspot.1);
                let clip = [
                    (-x).max(0),
                    (-y).max(0),
                    (bounds.right - x).min(image.width.into()),
                    (bounds.bottom - y).min(image.height.into()),
                ];
                if clip != [0, 0, image.width.into(), image.height.into()] {
                    if self.edge.as_ref().is_none_or(|(last, _)| *last != clip) {
                        let masked = crate::session_controls::mask_cursor(image, clip);
                        if let Ok(next) =
                            evoparseq_core::cursor_image::platform::Cursor::create(&masked)
                        {
                            SetCursor(next.0 as HCURSOR);
                            self.edge = Some((clip, next));
                            return;
                        }
                    } else if let Some((_, cached)) = &self.edge {
                        SetCursor(cached.0 as HCURSOR);
                        return;
                    }
                }
            }
        }
        SetCursor(cursor);
    }
    pub unsafe fn cursor_changed(&mut self, window: &Window) {
        let hidden = window
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.cursor == Some(0));
        if hidden != self.camera {
            self.update(window);
        }
    }
    pub unsafe fn update(&mut self, window: &Window) {
        self.camera = window
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.cursor == Some(0));
        let hwnd = window.handle();
        let focused = GetForegroundWindow() == hwnd
            && !window.closing.load(Ordering::Acquire)
            && IsIconic(hwnd) == 0;
        let state = window.panel.state();
        let mode = state.input;
        if !focused || mode == 0 {
            self.release();
            return;
        }
        let controls = window.controls();
        let relative = crate::session_controls::relative(mode);
        if relative != self.raw {
            let device = RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 2,
                dwFlags: if relative { 0 } else { RIDEV_REMOVE },
                hwndTarget: if relative { hwnd } else { null_mut() },
            };
            if RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 {
                self.raw = relative;
            } else {
                log::warn!("raw_mouse_registration_failed error={}", GetLastError());
            }
        }
        self.absolute_drag = mode == evoparseq_core::control::ABSOLUTE
            && state.buttons != 0
            && KeyboardAndMouse::GetCapture() == hwnd;
        if self.absolute_drag
            || crate::session_controls::confine(
                controls,
                mode,
                focused,
                window.camera_capture(self.camera),
            )
        {
            let mut client = RECT::default();
            let mut origin = POINT::default();
            let target = if GetClientRect(hwnd, &mut client) != 0
                && ClientToScreen(hwnd, &mut origin) != 0
            {
                let inset = if !self.camera || window.is_fullscreen() || IsZoomed(hwnd) != 0 {
                    0
                } else {
                    (crate::desktop::RESIZE_BORDER
                        * windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32
                        / 96.)
                        .ceil() as i32
                };
                crate::session_controls::capture_rect((client.right, client.bottom), inset).map(
                    |bounds| {
                        let video = if self.absolute_drag || (relative && !self.camera) {
                            window.video_report.lock().unwrap().as_ref().and_then(|s| {
                                (crate::viewport::Viewport {
                                    source: (s.width?, s.height?),
                                    client: (client.right as u32, client.bottom as u32),
                                })
                                .rect()
                            })
                        } else {
                            None
                        };
                        let [l, t, r, b] = crate::session_controls::pointer_bounds(
                            bounds,
                            video,
                            self.absolute_drag,
                        );
                        [l + origin.x, t + origin.y, r + origin.x, b + origin.y]
                    },
                )
            } else {
                None
            };
            if target != self.clipped {
                if let Some([left, top, right, bottom]) = target {
                    let rect = RECT {
                        left,
                        top,
                        right,
                        bottom,
                    };
                    if ClipCursor(&rect) != 0 {
                        self.clipped = target;
                    } else {
                        log::warn!("mouse_confinement_failed error={}", GetLastError());
                        if self.clipped.take().is_some() {
                            ClipCursor(null());
                        }
                    }
                } else if self.clipped.is_some() {
                    ClipCursor(null());
                    self.clipped = None;
                }
            }
        } else if self.clipped.is_some() {
            ClipCursor(null());
            self.clipped = None;
        }
        if controls.capture.keyboard() && self.hook == 0 {
            for key in &DOWN {
                key.store(false, Ordering::Relaxed);
            }
            let hook =
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), GetModuleHandleW(null()), 0);
            if !hook.is_null() {
                self.hook = hook as usize;
                TARGET.store(hwnd as usize, Ordering::Release);
            } else {
                log::warn!("keyboard_capture_failed error={}", GetLastError());
            }
        } else if !controls.capture.keyboard() && self.hook != 0 {
            TARGET.store(0, Ordering::Release);
            UnhookWindowsHookEx(self.hook as HHOOK);
            self.hook = 0;
        }
    }
}
pub fn shortcut(key: usize, held: impl Fn(usize) -> bool) -> bool {
    matches!(key, 0x47 | 0x48 | 0x4f)
        && !held(0xa5)
        && [0x11, 0xa2, 0xa3].into_iter().any(&held)
        && [0x10, 0xa0, 0xa1].into_iter().any(held)
}
#[test]
fn altgr_is_not_a_release_chord() {
    assert!(!shortcut(0x4d, |k| matches!(k, 0xa3 | 0xa1)));
    assert!(!shortcut(0x4d, |k| matches!(k, 0xa3 | 0xa4)));
    assert!(!shortcut(0x4d, |k| matches!(k, 0xa2 | 0xa5 | 0xa1)));
    assert!(!shortcut(0x47, |k| matches!(k, 0xa2 | 0xa5)));
    assert!(!shortcut(0x47, |k| matches!(k, 0xa2 | 0xa4)));
    assert!(shortcut(0x47, |k| matches!(k, 0xa3 | 0xa1)));
    assert!(shortcut(0x47, |k| matches!(k, 0x11 | 0x10)));
    assert!(!shortcut(0x48, |k| matches!(k, 0xa2 | 0xa4)));
}
unsafe extern "system" fn keyboard(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let hwnd = TARGET.load(Ordering::Acquire) as HWND;
    if code == HC_ACTION as i32 && !hwnd.is_null() && GetForegroundWindow() == hwnd {
        let key = &*(lp as *const KBDLLHOOKSTRUCT);
        if key.scanCode > 0 && key.scanCode <= 127 && key.vkCode < 256 {
            let down = matches!(wp as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let repeated = DOWN[key.vkCode as usize].swap(down, Ordering::Relaxed) && down;
            let data = (1usize
                | ((key.scanCode as usize) << 16)
                | (usize::from(key.flags & LLKHF_EXTENDED != 0) << 24)
                | (usize::from(repeated) << 30)
                | (usize::from(!down) << 31)) as isize;
            if down
                && shortcut(key.vkCode as usize, |k| DOWN[k].load(Ordering::Relaxed))
                && PostMessageW(hwnd, SHORTCUT, key.vkCode as usize, data) != 0
            {
                return 1;
            }
            // Posting never waits or takes application locks in the hook.
            if PostMessageW(
                hwnd,
                if down { WM_KEYDOWN } else { WM_KEYUP },
                key.vkCode as usize,
                data,
            ) != 0
            {
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}
pub unsafe fn mouse(window: &Window, lp: LPARAM) {
    if GetForegroundWindow() != window.handle()
        || !crate::session_controls::relative(window.panel.state().input)
    {
        return;
    }
    let mut raw: RAWINPUT = std::mem::zeroed();
    let mut size = size_of::<RAWINPUT>() as u32;
    if GetRawInputData(
        lp as HRAWINPUT,
        RID_INPUT,
        (&mut raw as *mut RAWINPUT).cast(),
        &mut size,
        size_of::<RAWINPUTHEADER>() as u32,
    ) == u32::MAX
        || raw.header.dwType != RIM_TYPEMOUSE
    {
        return;
    }
    let mouse = raw.data.mouse;
    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
        return;
    }
    window.panel.change(|s| {
        s.x =
            s.x.wrapping_add_signed(mouse.lLastX.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
        s.y =
            s.y.wrapping_add_signed(mouse.lLastY.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
    });
}
