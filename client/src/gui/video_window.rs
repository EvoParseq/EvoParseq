//! UI-thread HWND ownership; video workers only read atomics or post messages.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
use crate::{
    connection_settings::{GpuPreference, PresentationMode},
    video_output::Snapshot,
};
use anyhow::{ensure, Result};
use std::{
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{LibraryLoader::*, Threading::GetCurrentThreadId},
    UI::WindowsAndMessaging::*,
};

const FULLSCREEN: u32 = WM_APP + 13;
const READY: u32 = WM_APP + 10;
const UNCOVER_VIDEO: u32 = WM_APP + 17;
const CURSOR_CHANGED: u32 = WM_APP + 12;
const APPEARANCE_CHANGED: u32 = WM_APP + 15;
const OVERLAY_CHANGED: u32 = WM_APP + 14;
const CAPTURE_CHANGED: u32 = WM_APP + 16;
const DESTROY: u32 = WM_APP + 11;
pub struct Window {
    decoder: Option<GpuPreference>,
    pub panel: Arc<evoparseq_core::control::Panel>,
    pub local: Mutex<String>,
    pub overlay_collapsed: AtomicBool,
    pub caption_dark: AtomicBool,
    pub overlay_tracking: Mutex<super::platform::Tracking>,
    automatic_input: AtomicBool,
    activate_click: AtomicBool,
    released_input: Mutex<Option<(crate::session_controls::Capture, bool, u8)>>,
    controls: Mutex<crate::session_controls::Controls>,
    custom_cursor: Mutex<(u32, Option<evoparseq_core::cursor_image::platform::Cursor>)>,
    capture: Mutex<super::input_capture::Capture>,
    cursor_anchor: Mutex<crate::session_controls::CursorAnchor>,
    thread: u32,
    handle: AtomicUsize,
    surface: AtomicUsize,
    pub closing: AtomicBool,
    pub display_stream: AtomicUsize,
    pub video_report: Mutex<Option<Snapshot>>,
    generation: Mutex<u64>,
    ready: AtomicBool,
    fullscreen: AtomicBool,
    placement: Mutex<WINDOWPLACEMENT>,
}
impl Window {
    #[cfg(any(test, feature = "ui-preview"))]
    pub fn create_native() -> Result<Arc<Self>> {
        Self::create_for_gpu(None)
    }
    pub fn create_for_gpu(decoder: Option<GpuPreference>) -> Result<Arc<Self>> {
        // State::default remains the fail-safe released/off state. Only a new
        // product session requests input; host authorization still gates use.
        let panel = Arc::new(evoparseq_core::control::Panel::default());
        panel.change(|s| s.input = evoparseq_core::control::ABSOLUTE);
        let window = Arc::new(Self {
            decoder,
            panel,
            local: Default::default(),
            overlay_collapsed: AtomicBool::new(false),
            caption_dark: AtomicBool::new(true),
            overlay_tracking: Default::default(),
            automatic_input: AtomicBool::new(true),
            activate_click: AtomicBool::new(false),
            released_input: Default::default(),
            controls: Default::default(),
            custom_cursor: Default::default(),
            capture: Default::default(),
            cursor_anchor: Default::default(),
            thread: unsafe { GetCurrentThreadId() },
            handle: AtomicUsize::new(0),
            surface: AtomicUsize::new(0),
            closing: AtomicBool::new(false),
            display_stream: AtomicUsize::new(0),
            video_report: Mutex::new(None),
            generation: Mutex::new(0),
            ready: AtomicBool::new(false),
            fullscreen: AtomicBool::new(false),
            placement: Mutex::new(unsafe { std::mem::zeroed() }),
        });
        unsafe {
            let class = wide("EvoParseq.Video");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: GetModuleHandleW(null()),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hIcon: crate::branding::icon(),
                hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            });
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                wide("EvoParseq — Connecting...").as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1280,
                760,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            ensure!(!hwnd.is_null(), "Cannot create video window");
            window.handle.store(hwnd as usize, Ordering::Release);
            window.panel.clipboard_window(hwnd as usize);
            super::platform::suppress_border(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::into_raw(window.clone()) as isize);
            let surface_class = wide("EvoParseq.VideoSurface");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(surface_proc),
                hInstance: GetModuleHandleW(null()),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: surface_class.as_ptr(),
                ..std::mem::zeroed()
            });
            let surface = CreateWindowExW(
                0,
                surface_class.as_ptr(),
                wide("").as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                0,
                0,
                1280,
                720,
                hwnd,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            if surface.is_null() {
                DestroyWindow(hwnd);
                anyhow::bail!("Cannot create video surface");
            }
            window.surface.store(surface as usize, Ordering::Release);
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
            ShowWindow(hwnd, SW_SHOW);
            layout(&window);
        }
        Ok(window)
    }
    pub(crate) fn controller_active(&self) -> bool {
        !self.closing.load(Ordering::Acquire) && self.panel.state().input!=0 &&
        self.released_input.lock().unwrap().is_none() &&
        // SAFETY: only compare the active top-level HWND, without dereferencing it.
        unsafe{GetForegroundWindow()==self.handle() && !self.handle().is_null()}
    }
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen.load(Ordering::Acquire)
    }
    pub fn appearance(&self, dark: bool) {
        self.caption_dark.store(dark, Ordering::Release);
        unsafe {
            PostMessageW(self.handle(), APPEARANCE_CHANGED, 0, 0);
        }
    }
    pub fn refresh_overlay(&self) {
        unsafe {
            PostMessageW(self.handle(), OVERLAY_CHANGED, 0, 0);
        }
    }
    pub fn toggle_overlay(&self) {
        self.overlay_collapsed.fetch_xor(true, Ordering::AcqRel);
        self.refresh_overlay();
    }
    unsafe fn resume_click(&self) {
        if GetForegroundWindow() != self.handle() || self.panel.state().input == 0 {
            return;
        }
        if self.released_input.lock().unwrap().is_none() {
            return;
        }
        // Restore keyboard focus before consuming the saved policy. SetFocus
        // may synchronously dispatch focus messages.
        windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(self.handle());
        self.panel.release();
        // Mode changes, release and resume serialize on the panel state.
        // Never hold the suspension lock while acquiring another lock or
        // calling Win32 (focus changes can synchronously re-enter this proc).
        let mut restored = None;
        self.panel.change(|s| {
            if s.input != evoparseq_core::control::ABSOLUTE {
                return;
            }
            restored = self.released_input.lock().unwrap().take();
            if let Some((_, automatic, mode)) = restored {
                self.automatic_input.store(automatic, Ordering::Release);
                if mode == evoparseq_core::control::RELATIVE {
                    s.input = mode;
                    s.x = 0;
                    s.y = 0;
                }
            }
        });
        if let Some((capture, automatic, mode)) = restored {
            self.cursor_anchor.lock().unwrap().reset();
            self.controls.lock().unwrap().capture = capture;
            // A game may have opened a menu while capture was suspended.
            // A desktop click itself must never promote Absolute to Relative.
            if automatic && mode == evoparseq_core::control::RELATIVE {
                self.follow_host_input();
            }
            self.capture.lock().unwrap().update(self);
            self.select_cursor();
            self.refresh_overlay();
        }
    }
    // The startup desktop profile can follow game visibility. A deliberate
    // mode selection always overrides cached hints and suspended camera state.
    pub fn initial_input(&self, mode: u8) {
        self.released_input.lock().unwrap().take();
        self.automatic_input
            .store(mode == evoparseq_core::control::ABSOLUTE, Ordering::Release);
    }
    pub fn select_input(&self, mode: u8) {
        self.cursor_anchor.lock().unwrap().reset();
        self.panel.change(|s| {
            self.released_input.lock().unwrap().take();
            self.automatic_input.store(false, Ordering::Release);
            s.release();
            s.x = 0;
            s.y = 0;
            s.input = mode;
        });
    }
    pub fn overlay_input(&self) -> u8 {
        // Ctrl+Shift+G temporarily uses absolute coordinates. Show the mode
        // a click will restore so Absolute remains selectable while released.
        let suspended = *self.released_input.lock().unwrap();
        let current = self.panel.state().input;
        if current == evoparseq_core::control::ABSOLUTE {
            if let Some((_, _, mode)) = suspended {
                return mode;
            }
        }
        current
    }
    fn follow_host_input(&self) {
        if unsafe { GetForegroundWindow() } != self.handle() {
            return;
        }
        let report = self
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| (s.cursor, s.permissions[0]));
        let Some((cursor, allowed)) = report else {
            return;
        };
        let mut changed = false;
        self.panel.change(|s| {
            if let Some(mode) = crate::session_controls::host_input_mode(
                s.input,
                cursor,
                allowed,
                self.automatic_input.load(Ordering::Acquire),
                s.buttons,
            ) {
                s.x = 0;
                s.y = 0;
                s.input = mode;
                changed = true;
            }
        });
        if changed {
            self.refresh_capture();
        }
    }
    pub fn controls(&self) -> crate::session_controls::Controls {
        *self.controls.lock().unwrap()
    }
    pub fn set_controls(&self, value: crate::session_controls::Controls) {
        if value.capture != crate::session_controls::Capture::None {
            self.released_input.lock().unwrap().take();
        }
        self.panel.release();
        *self.controls.lock().unwrap() = value;
        self.refresh_capture();
        self.refresh_overlay();
    }
    pub fn refresh_capture(&self) {
        unsafe {
            PostMessageW(self.handle(), CAPTURE_CHANGED, 0, 0);
        }
    }
    pub fn refresh_cursor(&self) {
        unsafe {
            PostMessageW(self.handle(), CURSOR_CHANGED, 0, 0);
        }
    }
    unsafe fn synchronize_relative_cursor(&self) {
        if GetForegroundWindow() != self.handle() {
            self.cursor_anchor.lock().unwrap().reset();
            return;
        }
        let state = self.panel.state();
        let (cursor, position) = self
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| (s.cursor, s.cursor_position))
            .unwrap_or_default();
        if !self
            .cursor_anchor
            .lock()
            .unwrap()
            .observe(state.input, cursor, state.buttons)
        {
            return;
        }
        let mut current = POINT::default();
        if GetCursorPos(&mut current) == 0
            || WindowFromPoint(current) != self.surface.load(Ordering::Acquire) as HWND
        {
            return;
        }

        let Some([x, y]) = position else { return };
        let report = self.video_report.lock().unwrap();
        let Some(snapshot) = report.as_ref() else {
            return;
        };
        let (Some(w), Some(h)) = (snapshot.width, snapshot.height) else {
            return;
        };
        let mut bounds = RECT::default();
        if GetClientRect(self.handle(), &mut bounds) == 0 {
            return;
        }
        let viewport = crate::viewport::Viewport {
            source: (w, h),
            client: (bounds.right as u32, bounds.bottom as u32),
        };
        let Some((x, y)) = viewport.unmap(
            (u64::from(x) * u64::from(w.saturating_sub(1)) / 65535) as i32,
            (u64::from(y) * u64::from(h.saturating_sub(1)) / 65535) as i32,
        ) else {
            return;
        };
        let mut p = POINT { x, y };
        if ClientToScreen(self.handle(), &mut p) != 0 && SetCursorPos(p.x, p.y) != 0 {
            self.cursor_anchor.lock().unwrap().aligned();
        }
    }
    fn relative_desktop_pointer(&self, state: &evoparseq_core::control::State) -> bool {
        crate::session_controls::relative_desktop_pointer(
            state.input,
            self.panel
                .stats
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|s| s.cursor),
        ) && self.cursor_anchor.lock().unwrap().allows_desktop(
            state.buttons,
            state.desktop_pointer.is_some_and(|[x, y]| x != 0 && y != 0),
        )
    }
    unsafe fn update_desktop_pointer(&self) {
        let state = self.panel.state();
        let target = if self.relative_desktop_pointer(&state) {
            let mut point = POINT::default();
            // Captured drags keep their last mapped event position. Hovering
            // local overlay controls must not move the remote desktop pointer.
            if state.buttons != 0 {
                Some(state.desktop_pointer.unwrap_or([0, 0]))
            } else {
                Some(
                    if GetForegroundWindow() == self.handle()
                        && GetCursorPos(&mut point) != 0
                        && WindowFromPoint(point) == self.surface.load(Ordering::Acquire) as HWND
                    {
                        map_pointer_screen(self, self.handle(), point)
                            .map(|(x, y)| [x, y])
                            .unwrap_or([0, 0])
                    } else {
                        [0, 0]
                    },
                )
            }
        } else {
            None
        };
        self.panel.change(|s| s.desktop_pointer = target);
    }
    unsafe fn select_cursor(&self) {
        if self.released_input.lock().unwrap().is_some() {
            SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
            return;
        }
        if self
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.cursor_embedded == Some(true))
        {
            SetCursor(null_mut());
            return;
        }
        let cursor = self
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| (s.cursor, s.cursor_shape))
            .unwrap_or_default();
        let id = evoparseq_core::cursor::for_input(self.panel.state().input, cursor.0, cursor.1);
        let mut custom = self.custom_cursor.lock().unwrap();
        let image = self.panel.cursor_image.lock().unwrap();
        let expected = self
            .panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|s| s.cursor_revision);
        if self.panel.state().input != 0 && id.is_some() && expected.is_some() {
            if let Some((revision, image)) = image
                .as_ref()
                .filter(|(revision, _)| Some(*revision) == expected)
            {
                if custom.0 != *revision {
                    if let Ok(cursor) =
                        evoparseq_core::cursor_image::platform::Cursor::create(image)
                    {
                        // Never destroy a private cursor while it is selected.
                        SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
                        *custom = (*revision, Some(cursor));
                    }
                }
                if custom.0 == *revision {
                    if let Some(cursor) = &custom.1 {
                        self.capture
                            .lock()
                            .unwrap()
                            .shape(self, cursor.0 as HCURSOR);
                        return;
                    }
                }
            }
        }
        let cursor = id.map_or(null_mut(), |n| {
            LoadCursorW(null_mut(), n as usize as *const u16)
        });
        self.capture.lock().unwrap().shape(self, cursor);
    }
    pub fn handle(&self) -> HWND {
        self.handle.load(Ordering::Acquire) as HWND
    }
    pub fn ensure_video_surface(&self) -> Result<usize> {
        let surface = self.surface.load(Ordering::Acquire);
        ensure!(surface != 0, "Video surface is unavailable");
        Ok(surface)
    }
    pub fn begin_video(&self) -> u64 {
        let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        self.ready.store(false, Ordering::Release);
        *generation = generation.wrapping_add(1);
        *generation
    }
    pub fn finish_video(&self, generation: u64) {
        let mut current = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        if *current == generation {
            *current = current.wrapping_add(1);
            self.ready.store(false, Ordering::Release);
        }
    }
    pub fn set_video_ready_for(&self, generation: u64, ready: bool) {
        let current = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        if *current == generation && self.ready.swap(ready, Ordering::AcqRel) != ready {
            unsafe {
                PostMessageW(self.handle(), READY, usize::from(ready), 0);
            }
        }
    }
    pub fn presentation_mode(&self) -> PresentationMode {
        PresentationMode::LowLatency
    }
    pub fn video_gpu(&self) -> Option<GpuPreference> {
        self.decoder.clone()
    }
    pub fn ai_upscale_quality(&self) -> u8 {
        0
    }
    pub fn uses_reference_recovery_queue(&self) -> bool {
        false
    }
    pub fn zero_copy(&self) -> bool {
        false
    }
    pub fn direct_presentation_allowed(&self) -> bool {
        true
    }
    /// Only call after the decoder has released its resources (or without one).
    pub fn close(&self) {
        self.panel.release();
        self.closing.store(true, Ordering::Release);
        unsafe {
            if GetCurrentThreadId() == self.thread {
                super::platform::detach_owner(self);
                DestroyWindow(self.handle());
            } else {
                PostMessageW(self.handle(), DESTROY, 0, 0);
            }
        }
    }
    pub(crate) fn uncover_video(&self) {
        unsafe {
            PostMessageW(self.handle(), UNCOVER_VIDEO, 0, 0);
        }
    }
    pub(crate) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
    pub fn fullscreen(&self) {
        unsafe {
            PostMessageW(self.handle(), FULLSCREEN, 0, 0);
        }
    }
    pub fn request_stop(&self) {
        self.closing.store(true, Ordering::Release);
    }
    unsafe fn toggle_fullscreen(&self) {
        let active = !self.fullscreen.load(Ordering::Acquire);
        let hwnd = self.handle();
        if active {
            let mut placement = self.placement.lock().unwrap_or_else(|e| e.into_inner());
            placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut *placement) == 0 {
                return;
            }
            let mut monitor: MONITORINFO = std::mem::zeroed();
            monitor.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            ) == 0
            {
                return;
            }
            SetWindowLongPtrW(
                hwnd,
                GWL_STYLE,
                (WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN) as isize,
            );
            self.fullscreen.store(true, Ordering::Release);
            let r = monitor.rcMonitor;
            SetWindowPos(
                hwnd,
                HWND_TOP,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED,
            );
        } else {
            self.fullscreen.store(false, Ordering::Release);
            SetWindowLongPtrW(
                hwnd,
                GWL_STYLE,
                (WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN) as isize,
            );
            SetWindowPlacement(
                hwnd,
                &*self.placement.lock().unwrap_or_else(|e| e.into_inner()),
            );
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
        self.fullscreen.store(active, Ordering::Release);
    }
}
unsafe fn layout(window: &Window) {
    // Keep the last valid video surface while iconic. Resizing the child to
    // 0x0 lets the renderer create a 1-pixel swapchain which may remain visible
    // after restore when the remote desktop is static and sends no new frame.
    if IsIconic(window.handle()) != 0 {
        return;
    }
    let mut r = std::mem::zeroed();
    if GetClientRect(window.handle(), &mut r) == 0 || r.right <= 0 || r.bottom <= 0 {
        return;
    }
    crate::loading_windows::resize(window.handle());
    MoveWindow(
        window.surface.load(Ordering::Acquire) as HWND,
        0,
        0,
        r.right,
        r.bottom,
        1,
    );
}
unsafe fn map_pointer_screen(window: &Window, hwnd: HWND, mut p: POINT) -> Option<(u16, u16)> {
    if ScreenToClient(hwnd, &mut p) == 0 {
        return None;
    }
    if p.x < i16::MIN as i32
        || p.x > i16::MAX as i32
        || p.y < i16::MIN as i32
        || p.y > i16::MAX as i32
    {
        return None;
    }
    let lp = ((p.y as u16 as usize) << 16) | p.x as u16 as usize;
    map_pointer(window, hwnd, WM_MOUSEMOVE, lp as isize, false)
}
unsafe fn map_pointer(
    window: &Window,
    hwnd: HWND,
    msg: u32,
    lp: LPARAM,
    drag: bool,
) -> Option<(u16, u16)> {
    let mut p = POINT {
        x: i32::from(lp as i16),
        y: i32::from((lp >> 16) as i16),
    };
    if msg == WM_MOUSEWHEEL && ScreenToClient(hwnd, &mut p) == 0 {
        return None;
    }
    let mut rect = RECT::default();
    if GetClientRect(hwnd, &mut rect) == 0 {
        return None;
    }
    let report = window.video_report.lock().unwrap();
    let snapshot = report.as_ref()?;
    crate::presentation::absolute_pointer(
        crate::viewport::Viewport {
            source: (snapshot.width?, snapshot.height?),
            client: (rect.right as u32, rect.bottom as u32),
        },
        (p.x.try_into().ok()?, p.y.try_into().ok()?),
        drag,
    )
}

unsafe extern "system" fn surface_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        let hit = SendMessageW(GetParent(hwnd), msg, wp, lp);
        if (HTLEFT as isize..=HTBOTTOMRIGHT as isize).contains(&hit) {
            // The child fills the borderless client area. Let Windows hit-test
            // its same-thread owner for resize handles along the video edges.
            return HTTRANSPARENT as LRESULT;
        }
    }
    if msg == WM_SETCURSOR {
        return SendMessageW(GetParent(hwnd), msg, wp, lp);
    }
    if matches!(
        msg,
        WM_MOUSEMOVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
    ) {
        return SendMessageW(GetParent(hwnd), msg, wp, lp);
    }
    crate::video_surface_windows::proc(hwnd, msg, wp, lp)
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Window;
    if !pointer.is_null() {
        let window = &*pointer;
        match msg {
            WM_NCCALCSIZE => return super::caption::calculate(window, wp, lp),
            WM_NCHITTEST => {
                if crate::session_controls::confine(
                    window.panel.state().input,
                    GetForegroundWindow() == hwnd,
                ) {
                    let mut pt = POINT {
                        x: i32::from(lp as i16),
                        y: i32::from((lp >> 16) as i16),
                    };
                    let mut bounds = RECT::default();
                    if ScreenToClient(hwnd, &mut pt) != 0
                        && GetClientRect(hwnd, &mut bounds) != 0
                        && (0..bounds.right).contains(&pt.x)
                        && (0..bounds.bottom).contains(&pt.y)
                    {
                        return HTCLIENT as isize;
                    }
                }
                if let Some(hit) = super::caption::hit(window, lp) {
                    return hit;
                }
            }
            WM_NCPAINT | APPEARANCE_CHANGED => {
                if msg == APPEARANCE_CHANGED {
                    crate::loading_windows::appearance(
                        hwnd,
                        window.caption_dark.load(Ordering::Acquire),
                    );
                }
                super::caption::paint(window);
                return 0;
            }
            WM_NCACTIVATE => {
                super::caption::paint(window);
                return 1;
            }
            // These are application-painted controls, not themed Win32 buttons.
            // Default NC mouse tracking otherwise draws a native hover frame.
            WM_NCMOUSEMOVE | WM_NCLBUTTONUP | WM_NCLBUTTONDBLCLK
                if matches!(wp as u32, HTCLOSE | HTMINBUTTON | HTMAXBUTTON) =>
            {
                return 0;
            }
            WM_NCMOUSELEAVE => {
                super::caption::paint(window);
                return 0;
            }
            WM_NCLBUTTONDOWN if matches!(wp as u32, HTCLOSE | HTMINBUTTON | HTMAXBUTTON) => {
                match wp as u32 {
                    HTCLOSE => {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    HTMINBUTTON => {
                        ShowWindow(hwnd, SW_MINIMIZE);
                    }
                    _ => {
                        ShowWindow(
                            hwnd,
                            if IsZoomed(hwnd) != 0 {
                                SW_RESTORE
                            } else {
                                SW_MAXIMIZE
                            },
                        );
                    }
                }
                return 0;
            }
            WM_SETCURSOR
                if (lp as u32 & 0xffff) == HTCLIENT
                    && (wp == hwnd as usize || wp == window.surface.load(Ordering::Acquire)) =>
            {
                let mut p = POINT::default();
                let camera_hidden = window
                    .panel
                    .stats
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|s| s.cursor == Some(0));
                if GetCursorPos(&mut p) != 0
                    && (camera_hidden || map_pointer_screen(window, hwnd, p).is_some())
                {
                    window.select_cursor();
                } else {
                    SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
                }
                return 1;
            }
            CURSOR_CHANGED => {
                window.follow_host_input();
                // Restore desktop bounds before the one-time cursor anchor;
                // a camera inset must not clamp a newly visible edge position.
                window.capture.lock().unwrap().cursor_changed(window);
                window.synchronize_relative_cursor();
                window.update_desktop_pointer();
                let mut p = POINT::default();
                if GetForegroundWindow() == hwnd
                    && GetCursorPos(&mut p) != 0
                    && WindowFromPoint(p) == window.surface.load(Ordering::Acquire) as HWND
                    && map_pointer_screen(window, hwnd, p).is_some()
                {
                    window.select_cursor();
                }
                return 0;
            }
            WM_INPUT => {
                super::input_capture::mouse(window, lp);
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            CAPTURE_CHANGED | WM_SETFOCUS => {
                window.refresh_cursor();
                window.capture.lock().unwrap().update(window);
                return 0;
            }
            WM_CLOSE => {
                crate::loading_windows::finish(hwnd);
                window.capture.lock().unwrap().release();
                window.request_stop();
                ShowWindow(hwnd, SW_HIDE);
                return 0;
            }
            WM_SIZE | WM_MOVE => {
                if msg != WM_SIZE || wp != SIZE_MINIMIZED as usize {
                    layout(window);
                }
                window.capture.lock().unwrap().update(window);
                super::platform::follow(window);
            }
            WM_MOUSEACTIVATE => {
                let primary = lp as u32 & 0xffff == HTCLIENT && lp as u32 >> 16 == WM_LBUTTONDOWN;
                let mut point = POINT::default();
                let video = primary
                    && window.released_input.lock().unwrap().is_some()
                    && GetCursorPos(&mut point) != 0
                    && map_pointer_screen(window, hwnd, point).is_some();
                window.activate_click.store(video, Ordering::Release);
                if primary {
                    return MA_ACTIVATE as LRESULT;
                }
            }
            WM_SHOWWINDOW | WM_ACTIVATE | OVERLAY_CHANGED => {
                if msg == WM_ACTIVATE
                    && window.activate_click.swap(false, Ordering::AcqRel)
                    && wp as u32 & 0xffff == WA_CLICKACTIVE
                {
                    window.resume_click();
                }
                if msg == WM_ACTIVATE && wp as u32 & 0xffff != WA_INACTIVE {
                    window.refresh_cursor();
                }
                super::platform::follow(window);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | super::input_capture::SHORTCUT
                if matches!(wp, 0x47 | 0x48 | 0x4d | 0x4f)
                    && (msg == super::input_capture::SHORTCUT
                        || super::input_capture::shortcut(wp, |key| {
                            windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                                key as i32,
                            ) < 0
                        })) =>
            {
                if lp as usize & (1 << 30) == 0 {
                    let switch = if wp == 0x4d {
                        let allowed = window
                            .panel
                            .stats
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|s| s.permissions[0]);
                        let Some(mode) =
                            crate::session_controls::switched(window.panel.state().input, allowed)
                        else {
                            return 0;
                        };
                        if window.released_input.lock().unwrap().is_some() {
                            return 0;
                        }
                        Some(mode)
                    } else {
                        None
                    };
                    window.panel.release();
                    // ReleaseCapture synchronously sends WM_CAPTURECHANGED.
                    // Do not hold a capture or control lock across it.
                    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                        GetCapture, ReleaseCapture,
                    };
                    if GetCapture() == hwnd {
                        ReleaseCapture();
                    }
                    if let Some(mode) = switch {
                        window.select_input(mode);
                        window.refresh_capture();
                        window.refresh_overlay();
                    } else if wp == 0x4f {
                        window.toggle_overlay();
                    } else {
                        let mut controls = window.controls();
                        if wp == 0x48 {
                            controls.overlay_hidden = !controls.overlay_hidden;
                        } else {
                            window.panel.change(|s| {
                                window
                                    .released_input
                                    .lock()
                                    .unwrap()
                                    .get_or_insert_with(|| {
                                        (
                                            controls.capture,
                                            window.automatic_input.swap(false, Ordering::AcqRel),
                                            s.input,
                                        )
                                    });
                                crate::session_controls::release_capture(&mut controls, s)
                            });
                        }
                        window.set_controls(controls);
                    }
                }
                return 0;
            }
            FULLSCREEN => {
                window.toggle_fullscreen();
                return 0;
            }
            WM_KEYDOWN
                if wp == 0x7a
                    && !crate::session_controls::forward_escape(
                        window.controls(),
                        window.panel.state().input,
                    ) =>
            {
                window.toggle_fullscreen();
                return 0;
            }
            WM_KEYDOWN
                if wp == 0x1b
                    && !crate::session_controls::forward_escape(
                        window.controls(),
                        window.panel.state().input,
                    ) =>
            {
                if window.fullscreen.load(Ordering::Acquire) {
                    window.toggle_fullscreen();
                }
                return 0;
            }
            WM_CAPTURECHANGED => {
                window.panel.change(|s| s.buttons = 0);
                window.capture.lock().unwrap().capture_lost(window, lp != 0);
            }
            WM_KILLFOCUS | WM_CANCELMODE => {
                window.activate_click.store(false, Ordering::Release);
                window.cursor_anchor.lock().unwrap().reset();
                window.capture.lock().unwrap().release();
                window.panel.release();
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
                if (wp != 0x7a
                    || crate::session_controls::forward_escape(
                        window.controls(),
                        window.panel.state().input,
                    ))
                    && (wp != 0x1b
                        || crate::session_controls::forward_escape(
                            window.controls(),
                            window.panel.state().input,
                        ))
                    && window.panel.state().input != 0
                    && GetForegroundWindow() == hwnd =>
            {
                let code = ((lp as usize >> 16) & 127) | (((lp as usize >> 24) & 1) << 7);
                if code != 0 {
                    if window.panel.clipboard_key(
                        hwnd as usize,
                        code,
                        matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN),
                        lp as usize & (1 << 30) != 0,
                    ) {
                        return 0;
                    }
                    window
                        .panel
                        .change(|s| s.key(code, matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN)));
                }
                return 0;
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
            | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MOUSEWHEEL
                if window.panel.state().input != 0 && GetForegroundWindow() == hwnd =>
            {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                    GetCapture, ReleaseCapture, SetCapture, SetFocus,
                };
                if msg == WM_MOUSEMOVE
                    && wp & 0x13 != 0
                    && window.panel.state().input == evoparseq_core::control::RELATIVE
                {
                    window.select_cursor();
                }
                if msg == WM_LBUTTONDOWN {
                    window.activate_click.store(false, Ordering::Release);
                    if map_pointer(window, hwnd, msg, lp, false).is_some() {
                        window.resume_click();
                    }
                }
                let state = window.panel.state();
                let absolute = state.input == evoparseq_core::control::ABSOLUTE;
                let desktop = absolute || window.relative_desktop_pointer(&state);
                let down = matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN);
                let mut buttons = (wp as u8 & 3) | ((wp as u8 & 16) >> 2);
                if desktop {
                    let Some((x, y)) = map_pointer(window, hwnd, msg, lp, state.buttons != 0)
                    else {
                        if matches!(msg, WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP) {
                            window.panel.change(|s| s.buttons &= buttons);
                            if window.panel.state().buttons == 0 && GetCapture() == hwnd {
                                ReleaseCapture();
                            }
                        }
                        return 0;
                    };
                    // A drag that began in a black bar must not become a click.
                    if !down {
                        buttons &= state.buttons;
                    }
                    if !absolute {
                        // Explicit desktop input owns the mapped local position;
                        // do not later warp it to a delayed host observation.
                        window.cursor_anchor.lock().unwrap().aligned();
                    }
                    window.panel.change(|s| {
                        if absolute {
                            s.x = x;
                            s.y = y;
                        } else {
                            s.desktop_pointer = Some([x, y]);
                        }
                        if msg != WM_MOUSEWHEEL {
                            s.buttons = buttons;
                        }
                    });
                }
                if down {
                    SetFocus(hwnd);
                    // Repeating SetCapture on the same HWND can synchronously
                    // clear the held buttons via WM_CAPTURECHANGED.
                    if GetCapture() != hwnd {
                        SetCapture(hwnd);
                    }
                    if absolute {
                        window.capture.lock().unwrap().update(window);
                    }
                }
                if msg == WM_MOUSEWHEEL {
                    window.panel.wheel((wp >> 16) as i16);
                } else if state.input == evoparseq_core::control::RELATIVE {
                    window.panel.change(|s| s.buttons = buttons);
                }
                if window.panel.state().buttons == 0 && GetCapture() == hwnd {
                    ReleaseCapture();
                }
                if matches!(msg, WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP) {
                    window.refresh_cursor();
                }
                return 0;
            }
            UNCOVER_VIDEO => {
                crate::loading_windows::finish(hwnd);
                return 0;
            }
            READY => {
                if wp != 0 {
                    crate::loading_windows::finish(hwnd);
                    SetWindowTextW(hwnd, wide("EvoParseq").as_ptr());
                    window.refresh_capture();
                    window.refresh_cursor();
                }
                return 0;
            }
            DESTROY => {
                super::platform::detach_owner(window);
                DestroyWindow(hwnd);
                return 0;
            }
            WM_NCDESTROY => {
                window.capture.lock().unwrap().release();
                SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
                window.custom_cursor.lock().unwrap().1.take();
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                window.handle.store(0, Ordering::Release);
                window.surface.store(0, Ordering::Release);
                drop(Arc::from_raw(pointer));
            }
            _ => {}
        }
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absolute_drag_stops_the_windows_cursor_at_video_edges() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
        struct Restore(Arc<Window>, RECT, POINT);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    self.0.close();
                    ClipCursor(&self.1);
                    SetCursorPos(self.2.x, self.2.y);
                }
            }
        }
        unsafe {
            let mut original = RECT::default();
            let mut point = POINT::default();
            assert_ne!(GetClipCursor(&mut original), 0);
            assert_ne!(GetCursorPos(&mut point), 0);
            let window = Window::create_native().unwrap();
            let _guard = Restore(window.clone(), original, point);
            let hwnd = window.handle();
            SetWindowPos(hwnd, null_mut(), 0, 0, 640, 480, SWP_NOZORDER);
            SetForegroundWindow(hwnd);
            window.initial_input(evoparseq_core::control::ABSOLUTE);
            let mut origin = POINT::default();
            ClientToScreen(hwnd, &mut origin);
            let mut bounds = RECT::default();
            GetClientRect(hwnd, &mut bounds);
            let coords = |x: i32, y: i32| ((y << 16) | x) as isize;
            let center = coords(bounds.right / 2, bounds.bottom / 2);
            let clip = || {
                let mut r = RECT::default();
                assert_ne!(GetClipCursor(&mut r), 0);
                [r.left, r.top, r.right, r.bottom]
            };
            for (width, height) in [(1920, 1080), (600, 900)] {
                *window.video_report.lock().unwrap() = Some(Snapshot {
                    width: Some(width),
                    height: Some(height),
                    ..Default::default()
                });
                let [l, t, r, b] = crate::viewport::Viewport {
                    source: (width, height),
                    client: (bounds.right as u32, bounds.bottom as u32),
                }
                .rect()
                .unwrap();
                let before = clip();
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, center);
                assert_eq!(GetCapture(), hwnd);
                assert_eq!(
                    clip(),
                    [origin.x + l, origin.y + t, origin.x + r, origin.y + b]
                );
                let mut actual = POINT::default();
                SetCursorPos(origin.x + l - 100, origin.y + t - 100);
                GetCursorPos(&mut actual);
                assert_eq!((actual.x, actual.y), (origin.x + l, origin.y + t));
                SetCursorPos(origin.x + r + 100, origin.y + b + 100);
                GetCursorPos(&mut actual);
                assert_eq!((actual.x, actual.y), (origin.x + r - 1, origin.y + b - 1));
                SendMessageW(hwnd, WM_MOUSEMOVE, 1, coords(r - 1, b - 1));
                let edge = window.panel.state();
                SendMessageW(hwnd, WM_MOUSEMOVE, 1, coords(r - 2, b - 2));
                let back = window.panel.state();
                assert!(back.x < edge.x && back.y < edge.y);
                SendMessageW(hwnd, WM_RBUTTONDOWN, 3, center);
                assert_eq!(window.panel.state().buttons, 3);
                SendMessageW(hwnd, WM_LBUTTONUP, 2, center);
                assert_eq!(window.panel.state().buttons, 2);
                assert_eq!(GetCapture(), hwnd);
                assert_eq!(clip()[0], origin.x + l);
                SendMessageW(hwnd, WM_RBUTTONUP, 0, center);
                assert_eq!(clip(), before);
                GetCursorPos(&mut actual);
                assert_eq!((actual.x, actual.y), (origin.x + r - 1, origin.y + b - 1));
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, center);
                ReleaseCapture();
                assert_eq!(clip(), before);
                assert_eq!(window.panel.state().buttons, 0);
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, center);
                SendMessageW(hwnd, WM_CANCELMODE, 0, 0);
                assert_eq!(clip(), before);
            }
        }
    }

    #[test]
    fn native_video_surface_generation_fullscreen_and_close_keep_ui_ownership() {
        unsafe {
            let window = Window::create_native().unwrap();
            let hwnd = window.handle();
            assert!(!hwnd.is_null());
            assert!(window.ensure_video_surface().unwrap() != 0);
            let scale = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as f32 / 96.;
            let mut outer = RECT::default();
            GetWindowRect(hwnd, &mut outer);
            let mut origin = POINT::default();
            ClientToScreen(hwnd, &mut origin);
            assert_eq!(
                origin.y - outer.top,
                (crate::desktop::CAPTION_HEIGHT * scale).round() as i32
            );
            assert_eq!(origin.x, outer.left);
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client);
            assert_eq!(client.right, outer.right - outer.left);
            assert_eq!(origin.y + client.bottom, outer.bottom);
            let mut short = RECT {
                left: 0,
                top: 0,
                right: 160,
                bottom: 20,
            };
            SendMessageW(hwnd, WM_NCCALCSIZE, 0, (&mut short as *mut RECT) as isize);
            assert_eq!((short.top, short.bottom), (0, 20));
            for (x, expected) in [
                (26., HTCLOSE),
                (50., HTMINBUTTON),
                (74., HTMAXBUTTON),
                (160., HTCAPTION),
            ] {
                let x = outer.left + (x * scale) as i32;
                let y = outer.top + (crate::desktop::CAPTION_CENTER * scale).round() as i32;
                let point = (((y as u16 as usize) << 16) | x as u16 as usize) as isize;
                assert_eq!(
                    SendMessageW(hwnd, WM_NCHITTEST, 0, point),
                    expected as isize
                );
            }
            for button in [HTCLOSE, HTMINBUTTON, HTMAXBUTTON] {
                for message in [WM_NCMOUSEMOVE, WM_NCLBUTTONUP, WM_NCLBUTTONDBLCLK] {
                    assert_eq!(SendMessageW(hwnd, message, button as usize, 0), 0);
                    assert_ne!(IsWindow(hwnd), 0);
                    assert_eq!(IsIconic(hwnd), 0);
                    assert_eq!(IsZoomed(hwnd), 0);
                }
            }
            SendMessageW(hwnd, WM_NCMOUSELEAVE, 0, 0);
            for dark in [false, true] {
                window.appearance(dark);
                SendMessageW(hwnd, APPEARANCE_CHANGED, 0, 0);
                assert_eq!(window.caption_dark.load(Ordering::Acquire), dark);
            }
            let video_surface = window.ensure_video_surface().unwrap() as HWND;
            let mut before_minimize = RECT::default();
            GetClientRect(video_surface, &mut before_minimize);
            SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTMINBUTTON as usize, 0);
            assert_ne!(IsIconic(hwnd), 0);
            let mut proposed = NCCALCSIZE_PARAMS {
                rgrc: [
                    RECT {
                        left: 0,
                        top: 0,
                        right: 320,
                        bottom: 200,
                    },
                    RECT::default(),
                    RECT::default(),
                ],
                ..std::mem::zeroed()
            };
            SendMessageW(
                hwnd,
                WM_NCCALCSIZE,
                1,
                (&mut proposed as *mut NCCALCSIZE_PARAMS) as isize,
            );
            assert_eq!(
                proposed.rgrc[0].top,
                (crate::desktop::CAPTION_HEIGHT * scale).round() as i32
            );
            assert_eq!(
                (
                    proposed.rgrc[0].left,
                    proposed.rgrc[0].right,
                    proposed.rgrc[0].bottom
                ),
                (0, 320, 200)
            );
            SendMessageW(hwnd, WM_SIZE, SIZE_MINIMIZED as usize, 0);
            let mut while_minimized = RECT::default();
            GetClientRect(video_surface, &mut while_minimized);
            assert_eq!(
                (while_minimized.right, while_minimized.bottom),
                (before_minimize.right, before_minimize.bottom)
            );
            ShowWindow(hwnd, SW_RESTORE);
            let mut restored = RECT::default();
            GetClientRect(video_surface, &mut restored);
            assert_eq!(
                (restored.right, restored.bottom),
                (before_minimize.right, before_minimize.bottom)
            );
            GetWindowRect(hwnd, &mut outer);
            origin = POINT::default();
            ClientToScreen(hwnd, &mut origin);
            let point = (((origin.y + 80) as u16 as usize) << 16 | (outer.left + 1) as u16 as usize)
                as isize;
            assert_eq!(
                SendMessageW(video_surface, WM_NCHITTEST, 0, point),
                HTTRANSPARENT as isize
            );
            assert_eq!(SendMessageW(hwnd, WM_NCHITTEST, 0, point), HTLEFT as isize);
            SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTMAXBUTTON as usize, 0);
            assert_ne!(IsZoomed(hwnd), 0);
            SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTMAXBUTTON as usize, 0);
            assert_eq!(IsZoomed(hwnd), 0);
            let surface = window.ensure_video_surface().unwrap() as HWND;
            assert_eq!(SendMessageW(surface, WM_ERASEBKGND, 0, 0), 1);
            InvalidateRect(surface, null(), 0);
            UpdateWindow(surface);
            assert_eq!(GetUpdateRect(surface, null_mut(), 0), 0);
            assert_eq!(window.presentation_mode(), PresentationMode::LowLatency);
            assert!(window.video_gpu().is_none());
            assert_eq!(window.ai_upscale_quality(), 0);
            assert!(!window.zero_copy());
            assert!(window.direct_presentation_allowed());
            assert!(!window.uses_reference_recovery_queue());
            assert!(map_pointer(&window, hwnd, WM_MOUSEMOVE, 0, false).is_none());
            *window.video_report.lock().unwrap() = Some(Snapshot {
                width: Some(1920),
                height: Some(1080),
                ..Default::default()
            });
            assert_eq!(
                map_pointer(&window, hwnd, WM_MOUSEMOVE, 0, true),
                Some((1, 1))
            );
            let saved_cursor = GetCursor();
            window
                .panel
                .change(|s| s.input = evoparseq_core::control::ABSOLUTE);
            for shape in [Some(0), Some(8), Some(9), None] {
                *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                    cursor: shape,
                    ..Default::default()
                });
                window.select_cursor();
                let expected = evoparseq_core::cursor::for_input(
                    evoparseq_core::control::ABSOLUTE,
                    shape,
                    None,
                )
                .map_or(null_mut(), |n| {
                    LoadCursorW(null_mut(), n as usize as *const u16)
                });
                assert_eq!(GetCursor(), expected);
            }
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(0),
                cursor_shape: Some(8),
                ..Default::default()
            });
            window.select_cursor();
            assert_eq!(
                GetCursor(),
                LoadCursorW(null_mut(), 32644usize as *const u16)
            );
            window
                .panel
                .change(|s| s.input = evoparseq_core::control::RELATIVE);
            window.select_cursor();
            assert!(GetCursor().is_null());
            window.panel.change(|s| s.input = 0);
            window.select_cursor();
            assert_eq!(GetCursor(), LoadCursorW(null_mut(), IDC_ARROW));
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor_embedded: Some(true),
                ..Default::default()
            });
            window.select_cursor();
            assert!(GetCursor().is_null());
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor_embedded: Some(false),
                ..Default::default()
            });
            window.select_cursor();
            assert!(!GetCursor().is_null());
            // Keep both tested viewport edges on the runner's desktop: Windows
            // clamps SetCursorPos when a restored window extends off-screen.
            assert_ne!(
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    GetSystemMetrics(SM_CXSCREEN).min(800),
                    GetSystemMetrics(SM_CYSCREEN).min(600),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                ),
                0
            );
            let mut original_position = POINT::default();
            GetCursorPos(&mut original_position);
            SetForegroundWindow(hwnd);
            window.initial_input(evoparseq_core::control::ABSOLUTE);
            window
                .panel
                .change(|s| s.input = evoparseq_core::control::ABSOLUTE);
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(0),
                permissions: [true, false, false],
                ..Default::default()
            });
            SendMessageW(hwnd, WM_SETFOCUS, 0, 0);
            let mut message = MSG::default();
            assert_ne!(
                PeekMessageW(
                    &mut message,
                    hwnd,
                    CURSOR_CHANGED,
                    CURSOR_CHANGED,
                    PM_REMOVE
                ),
                0
            );
            DispatchMessageW(&message);
            assert_eq!(
                window.panel.state().input,
                evoparseq_core::control::RELATIVE
            );
            window.panel.change(|s| s.buttons = 1);
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(15),
                permissions: [true, false, false],
                ..Default::default()
            });
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            // Return from automatic camera mode only after the held button is up.
            assert_eq!(
                window.panel.state().input,
                evoparseq_core::control::RELATIVE
            );
            assert_eq!(window.panel.state().buttons, 1);
            assert!(evoparseq_core::control::State::decode(&window.panel.state().encode()).is_ok());
            SendMessageW(hwnd, WM_LBUTTONUP, 0, 0);
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            assert_eq!(
                window.panel.state().input,
                evoparseq_core::control::ABSOLUTE
            );
            assert!(evoparseq_core::control::State::decode(&window.panel.state().encode()).is_ok());
            window.select_input(evoparseq_core::control::RELATIVE);
            window
                .panel
                .change(|s| s.input = evoparseq_core::control::RELATIVE);
            let mut bounds = RECT::default();
            GetClientRect(hwnd, &mut bounds);
            let viewport = crate::viewport::Viewport {
                source: (1920, 1080),
                client: (bounds.right as u32, bounds.bottom as u32),
            };
            for (position, pixel) in [([0, 0], (0, 0)), ([65535, 65535], (1919, 1079))] {
                window.cursor_anchor.lock().unwrap().reset();
                let mut inside = POINT {
                    x: bounds.right / 2,
                    y: bounds.bottom / 2,
                };
                ClientToScreen(hwnd, &mut inside);
                SetCursorPos(inside.x, inside.y);
                *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                    cursor: Some(15),
                    cursor_position: Some(position),
                    cursor_embedded: Some(false),
                    permissions: [true, false, false],
                    ..Default::default()
                });
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                let (x, y) = viewport.unmap(pixel.0, pixel.1).unwrap();
                let mut expected = POINT { x, y };
                ClientToScreen(hwnd, &mut expected);
                let mut actual = POINT::default();
                GetCursorPos(&mut actual);
                assert_eq!((actual.x, actual.y), (expected.x, expected.y));
                // A later delayed report must not drag the local cursor backwards.
                SetCursorPos(inside.x, inside.y);
                window
                    .panel
                    .stats
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .cursor_position = Some([32767, 32767]);
                let counters = (window.panel.state().x, window.panel.state().y);
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                GetCursorPos(&mut actual);
                assert_eq!((actual.x, actual.y), (inside.x, inside.y));
                assert_eq!((window.panel.state().x, window.panel.state().y), counters);
                let mapped = map_pointer_screen(&window, hwnd, inside).unwrap();
                let local = window.panel.state();
                let sent = evoparseq_core::control::State::decode(&local.encode()).unwrap();
                assert_eq!(sent.input, evoparseq_core::control::ABSOLUTE);
                assert_eq!((sent.x, sent.y), mapped);
                // Raw camera counters stay cumulative and no local warp occurred.
                *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                    cursor: Some(0),
                    permissions: [true, false, false],
                    ..Default::default()
                });
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                assert_eq!(window.panel.state().desktop_pointer, None);
                assert_eq!(
                    window.panel.state().wire_state().input,
                    evoparseq_core::control::RELATIVE
                );
                assert_eq!(
                    window.panel.state().input,
                    evoparseq_core::control::RELATIVE
                );
            }
            // Clicking back into absolute mode restores no persistent clip,
            // even if the host still hides its cursor.
            for hint in [Some(1), None, Some(15), Some(0)] {
                window.select_input(3);
                window.controls.lock().unwrap().capture = crate::session_controls::Capture::None;
                window.panel.change(|s| s.input = 3);
                *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                    cursor: hint,
                    permissions: [true, false, false],
                    ..Default::default()
                });
                SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x47, 0);
                SendMessageW(hwnd, CAPTURE_CHANGED, 0, 0);
                let centre = (((bounds.bottom / 2) as usize) << 16) | (bounds.right / 2) as usize;
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, centre as isize);
                SendMessageW(hwnd, WM_LBUTTONUP, 0, centre as isize);
                assert!(!window.controls().capture.mouse());
                assert_eq!(window.panel.state().input, 3);
                assert!(window.released_input.lock().unwrap().is_none());
                assert!(window.capture.lock().unwrap().clip_inactive());
                SendMessageW(hwnd, WM_CANCELMODE, 0, 0);
                assert!(window.capture.lock().unwrap().clip_inactive());
            }
            window.controls.lock().unwrap().capture = crate::session_controls::Capture::None;
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(0),
                permissions: [true, false, false],
                ..Default::default()
            });
            window.select_input(4);
            SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x47, 0);
            assert_eq!(window.panel.state().input, 3);
            assert_eq!(window.overlay_input(), 4);
            window.initial_input(3);
            assert_eq!(window.overlay_input(), 3);
            assert!(window.released_input.lock().unwrap().is_none());
            window.select_input(4);
            SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x47, 0);
            assert_eq!(window.overlay_input(), 4);
            window.select_input(3);
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            let centre = (((bounds.bottom / 2) as usize) << 16) | (bounds.right / 2) as usize;
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, centre as isize);
            SendMessageW(hwnd, WM_LBUTTONUP, 0, centre as isize);
            assert_eq!(window.overlay_input(), 3);
            assert_eq!(window.panel.state().input, 3);
            assert!(window.capture.lock().unwrap().clip_inactive());
            window.select_input(4);
            for expected in [3, 4] {
                SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x4d, 0);
                assert_eq!(window.panel.state().input, expected);
                SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x4d, 1 << 30);
                assert_eq!(window.panel.state().input, expected);
            }
            for preference in [3, 4] {
                window.initial_input(preference);
                window.panel.change(|s| s.input = preference);
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                assert_eq!(window.panel.state().input, 4);
                SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x47, 0);
                assert_eq!(window.panel.state().input, 3);
                SendMessageW(hwnd, OVERLAY_CHANGED, 0, 0);
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                assert!(window.released_input.lock().unwrap().is_some());
                assert_eq!(window.panel.state().input, 3);
                SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
                let centre = (((bounds.bottom / 2) as usize) << 16) | (bounds.right / 2) as usize;
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, centre as isize);
                assert_eq!(window.panel.state().input, 4);
                assert!(GetCursor().is_null());
                SendMessageW(hwnd, WM_LBUTTONUP, 0, centre as isize);
            }
            // If a menu opened while released, automatic mode returns to
            // free desktop pointing. Explicit Relative stays captured.
            for preference in [3, 4] {
                window.initial_input(preference);
                window.panel.change(|s| s.input = preference);
                window.panel.stats.lock().unwrap().as_mut().unwrap().cursor = Some(0);
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                assert_eq!(window.panel.state().input, 4);
                SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x47, 0);
                window.panel.stats.lock().unwrap().as_mut().unwrap().cursor = Some(1);
                SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
                let centre = (((bounds.bottom / 2) as usize) << 16) | (bounds.right / 2) as usize;
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, centre as isize);
                SendMessageW(hwnd, WM_LBUTTONUP, 0, centre as isize);
                assert_eq!(window.panel.state().input, preference);
                assert_eq!(
                    window.capture.lock().unwrap().clip_inactive(),
                    preference == 3
                );
            }
            window.panel.stats.lock().unwrap().as_mut().unwrap().cursor = Some(0);
            for capture in [
                crate::session_controls::Capture::Keyboard,
                crate::session_controls::Capture::Both,
            ] {
                window.controls.lock().unwrap().capture = capture;
                SendMessageW(hwnd, super::super::input_capture::SHORTCUT, 0x47, 0);
                assert!(!window.controls().capture.keyboard());
                SendMessageW(hwnd, WM_KILLFOCUS, 0, 0);
                SendMessageW(hwnd, WM_SETFOCUS, 0, 0);
                assert_eq!(
                    window.controls().capture,
                    crate::session_controls::Capture::None
                );
                assert!(window.released_input.lock().unwrap().is_some());
                let mut center = POINT {
                    x: bounds.right / 2,
                    y: bounds.bottom / 2,
                };
                ClientToScreen(hwnd, &mut center);
                SetCursorPos(center.x, center.y);
                assert_eq!(
                    SendMessageW(
                        hwnd,
                        WM_MOUSEACTIVATE,
                        0,
                        ((WM_LBUTTONDOWN << 16) | HTCLIENT) as isize
                    ),
                    MA_ACTIVATE as isize
                );
                SendMessageW(hwnd, WM_ACTIVATE, WA_CLICKACTIVE as usize, 0);
                assert!(window.released_input.lock().unwrap().is_none());
                assert_eq!(window.controls().capture, capture);
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, (100 << 16) | 100);
                assert_eq!(window.controls().capture, capture);
                SendMessageW(hwnd, WM_LBUTTONUP, 0, (100 << 16) | 100);
            }
            window.controls.lock().unwrap().capture = crate::session_controls::Capture::None;
            window.refresh_capture();
            window.capture.lock().unwrap().release();
            // Mouse capture preference cannot override absolute mode.
            let mut previous_clip = RECT::default();
            GetClipCursor(&mut previous_clip);
            for input in [
                evoparseq_core::control::ABSOLUTE,
                evoparseq_core::control::RELATIVE,
            ] {
                window.panel.change(|s| {
                    s.input = input;
                    s.buttons = 0;
                });
                window.controls.lock().unwrap().capture = crate::session_controls::Capture::Mouse;
                window.capture.lock().unwrap().update(&window);
                let mut clip = RECT::default();
                assert_ne!(GetClipCursor(&mut clip), 0);
                let mut origin = POINT::default();
                ClientToScreen(hwnd, &mut origin);
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client);
                if input == evoparseq_core::control::ABSOLUTE {
                    assert!(window.capture.lock().unwrap().clip_inactive());
                    assert_eq!(
                        (clip.left, clip.top, clip.right, clip.bottom),
                        (
                            previous_clip.left,
                            previous_clip.top,
                            previous_clip.right,
                            previous_clip.bottom
                        )
                    );
                    continue;
                }
                assert!(clip.left > origin.x && clip.right < origin.x + client.right);
                assert!(clip.top >= origin.y && clip.bottom <= origin.y + client.bottom);
                SetCursorPos(clip.left - 100, clip.top - 100);
                let mut actual = POINT::default();
                GetCursorPos(&mut actual);
                let point = ((actual.y as u16 as usize) << 16) | actual.x as u16 as usize;
                assert_eq!(
                    SendMessageW(hwnd, WM_NCHITTEST, 0, point as isize),
                    HTCLIENT as isize
                );
                window.capture.lock().unwrap().release();
            }
            ClipCursor(&previous_clip);
            window.controls.lock().unwrap().capture = crate::session_controls::Capture::None;
            // Hidden camera cursors stay hidden over letterboxing too.
            let mut camera_point = POINT {
                x: bounds.right / 2,
                y: (viewport.rect().unwrap()[1] / 2).max(8),
            };
            ClientToScreen(hwnd, &mut camera_point);
            SetCursorPos(camera_point.x, camera_point.y);
            SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
            SendMessageW(
                hwnd,
                WM_SETCURSOR,
                window.surface.load(Ordering::Acquire),
                HTCLIENT as isize,
            );
            assert!(GetCursor().is_null());
            // Showing a menu while a camera button is held must not release it
            // through an invalid absolute target before the deferred anchor.
            window.panel.change(|s| {
                s.buttons = 1;
                s.desktop_pointer = None;
            });
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(1),
                cursor_position: Some([32767, 32767]),
                permissions: [true, false, false],
                ..Default::default()
            });
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            let held = window.panel.state().wire_state();
            assert_eq!(
                (held.input, held.buttons),
                (evoparseq_core::control::RELATIVE, 1)
            );
            let point = ((bounds.bottom as usize / 2) << 16) | (bounds.right as usize / 2);
            SendMessageW(hwnd, WM_LBUTTONUP, 0, point as isize);
            assert_eq!(window.panel.state().buttons, 0);
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            assert_eq!(
                window.panel.state().wire_state().input,
                evoparseq_core::control::ABSOLUTE
            );
            // A new desktop drag remains mapped if no host position was available
            // to complete the initial one-time anchor before the user acted.
            window.cursor_anchor.lock().unwrap().reset();
            window.panel.change(|s| s.desktop_pointer = None);
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(1),
                permissions: [true, false, false],
                ..Default::default()
            });
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            let first = ((bounds.bottom as usize / 2) << 16) | (bounds.right as usize / 2);
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, first as isize);
            let down = window.panel.state().wire_state();
            let next = first + 10;
            SendMessageW(hwnd, WM_MOUSEMOVE, 1, next as isize);
            let dragged = window.panel.state().wire_state();
            assert_eq!(
                (dragged.input, dragged.buttons),
                (evoparseq_core::control::ABSOLUTE, 1)
            );
            assert_ne!(dragged.x, down.x);
            SendMessageW(hwnd, CURSOR_CHANGED, 0, 0);
            assert_eq!(window.panel.state().wire_state().x, dragged.x);
            SendMessageW(hwnd, WM_LBUTTONUP, 0, next as isize);
            assert_eq!(window.panel.state().buttons, 0);
            // Visible desktop pointing retains access to the full video edge.
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(1),
                permissions: [true, false, false],
                ..Default::default()
            });
            window.capture.lock().unwrap().cursor_changed(&window);
            let mut visible_clip = RECT::default();
            GetClipCursor(&mut visible_clip);
            let mut origin = POINT::default();
            ClientToScreen(hwnd, &mut origin);
            let [left, _, right, _] = viewport.rect().unwrap();
            assert_eq!(visible_clip.left, origin.x + left);
            window.select_cursor();
            GetClipCursor(&mut visible_clip);
            assert_eq!(visible_clip.right, origin.x + right);
            for (x, expected) in [(left, 1), (right - 1, u16::MAX)] {
                let lp = (((bounds.bottom / 2) as usize) << 16) | x as usize;
                assert_eq!(
                    map_pointer(&window, hwnd, WM_MOUSEMOVE, lp as isize, false)
                        .unwrap()
                        .0,
                    expected
                );
            }
            window.capture.lock().unwrap().release();
            // Local chrome/overlay hover is outside the remote pointer surface.
            let mut outer = RECT::default();
            GetWindowRect(hwnd, &mut outer);
            SetCursorPos(outer.left + 5, outer.top + 5);
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(1),
                permissions: [true, false, false],
                ..Default::default()
            });
            window.panel.change(|s| {
                s.buttons = 0;
                s.desktop_pointer = Some([12345, 23456]);
            });
            window.update_desktop_pointer();
            assert_eq!(window.panel.state().desktop_pointer, Some([0, 0]));
            // During a held drag, only actual mapped mouse events advance its target.
            window.panel.change(|s| {
                s.buttons = 1;
                s.desktop_pointer = Some([12345, 23456]);
            });
            window.update_desktop_pointer();
            assert_eq!(window.panel.state().desktop_pointer, Some([12345, 23456]));
            *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
                cursor: Some(0),
                permissions: [true, false, false],
                ..Default::default()
            });
            window.update_desktop_pointer();
            assert_eq!(window.panel.state().desktop_pointer, None);
            window.panel.release();
            SetCursorPos(original_position.x, original_position.y);
            SetCursor(saved_cursor);
            window
                .panel
                .change(|s| s.input = evoparseq_core::control::RELATIVE);
            SetForegroundWindow(hwnd);
            windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);
            SendMessageW(hwnd, WM_KEYDOWN, 65, 30 << 16);
            assert!(window.panel.state().pressed(30));
            SendMessageW(hwnd, WM_KILLFOCUS, 0, 0);
            assert!(!window.panel.state().pressed(30));
            window.panel.change(|s| s.input = 0);
            let generation = window.begin_video();
            window.set_video_ready_for(generation, true);
            assert!(window.ready());
            window.finish_video(generation);
            window.set_video_ready_for(generation, true);
            assert!(!window.ready());
            SendMessageW(hwnd, WM_KEYDOWN, 0x7a, 0);
            assert!(window.fullscreen.load(Ordering::Acquire));
            SendMessageW(hwnd, WM_KEYDOWN, 0x1b, 0);
            assert!(!window.fullscreen.load(Ordering::Acquire));
            SendMessageW(hwnd, WM_KEYDOWN, 0x1b, 0);
            assert!(!window.closing.load(Ordering::Acquire));
            SendMessageW(hwnd, WM_SIZE, 0, 0);
            SendMessageW(hwnd, WM_MOVE, 0, 0);
            SendMessageW(hwnd, WM_CLOSE, 0, 0);
            assert!(window.closing.load(Ordering::Acquire));
            assert_ne!(IsWindow(hwnd), 0, "closing must retain the decoder surface");
            window.close();
            assert_eq!(IsWindow(hwnd), 0);
            assert!(window.ensure_video_surface().is_err());
        }
    }
}
