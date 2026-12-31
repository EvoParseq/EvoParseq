//! Ordinary-user tray and pairing form. Log export uses a separate UAC helper.
use super::{
    controller::{Reply, Request},
    platform::{check, wide, Handle},
};
use anyhow::{ensure, Result};
use evoparseq_core::updates::{self, Component, Outcome};
use std::{
    cell::{Cell, RefCell},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::{
        BeginPaint, DrawTextW, EndPaint, FillRect, GetStockObject, InvalidateRect, BLACK_BRUSH,
        COLOR_WINDOW, DT_CALCRECT, DT_CENTER, DT_WORDBREAK, PAINTSTRUCT, WHITE_BRUSH,
    },
    Storage::FileSystem::SYNCHRONIZE,
    System::{LibraryLoader::GetModuleHandleW, Threading::*},
    UI::{
        Controls::{BST_CHECKED, BST_INDETERMINATE, BST_UNCHECKED, EM_SETLIMITTEXT, EM_SETSEL},
        Input::KeyboardAndMouse::EnableWindow,
        Shell::*,
        WindowsAndMessaging::*,
    },
};
const CALLBACK: u32 = WM_APP + 1;
const TIMER: usize = 1;
const SETTINGS: usize = 100;
const QR: usize = 115;
const COPY: usize = 101;
const CONNECT: usize = 102;
const DISCONNECT: usize = 103;
const RECONNECT: usize = 104;
const STARTUP: usize = 105;
const INSTALL: usize = 106;
const QUIT: usize = 107;
const SAVE: usize = 108;
const CHECK_UPDATE: usize = 109;
const DOWNLOAD_UPDATE: usize = 110;
const CHANGELOG: usize = 111;
const VDD: usize = 112;
const SPECTATOR: usize = 117;
const PORT_MAPPING: usize = 114;
const EXPORT: usize = 116;
const DIAGNOSTICS: usize = 113;
const VDD_URL: &str =
    "https://github.com/RamazanKara/Rubylight/tree/v8.1.6/rust/drivers/rubylight-vdisplay";
#[derive(Clone, Copy)]
struct Adapter {
    call: fn(&Request) -> Result<Reply>,
    start: fn() -> Result<()>,
    install: fn(HWND) -> Result<()>,
    check_update: fn() -> Result<Outcome>,
    installed: fn() -> Result<bool>,
}
fn call(request: &Request) -> Result<Reply> {
    super::ipc::call(request, Duration::from_millis(500))
}
fn install(hwnd: HWND) -> Result<()> {
    unsafe {
        let source = std::env::current_exe()?.with_file_name("evoparseq-host.exe");
        let owner = super::ipc::current_sid()?;
        let args = format!("install-gui {owner}");
        let result = ShellExecuteW(
            hwnd,
            wide("runas").as_ptr(),
            wide(source).as_ptr(),
            wide(args).as_ptr(),
            null(),
            SW_SHOWNORMAL,
        );
        ensure!(result as isize > 32, "Service installation was not started");
        Ok(())
    }
}
struct Menu(HMENU);
impl Drop for Menu {
    fn drop(&mut self) {
        unsafe {
            DestroyMenu(self.0);
        }
    }
}
struct State {
    hwnd: HWND,
    public: HWND,
    qr_window: HWND,
    peer: HWND,
    status: HWND,
    last: Option<Reply>,
    tooltip: String,
    taskbar: u32,
    quit: bool,
    managed: bool,
    adapter: Adapter,
    updates: updates::State,
    update_job: Option<std::thread::JoinHandle<Result<Outcome>>>,
    export_job: Option<std::thread::JoinHandle<Result<std::path::PathBuf>>>,
    update_status: HWND,
}
impl State {
    fn new(adapter: Adapter, managed: bool) -> Self {
        Self {
            hwnd: null_mut(),
            public: null_mut(),
            qr_window: null_mut(),
            peer: null_mut(),
            status: null_mut(),
            last: None,
            tooltip: String::new(),
            taskbar: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
            quit: false,
            managed,
            adapter,
            updates: Default::default(),
            update_job: None,
            export_job: None,
            update_status: null_mut(),
        }
    }
    fn notify(&mut self, operation: u32) -> Result<()> {
        unsafe {
            let label = self
                .last
                .as_ref()
                .map_or("Host service status unavailable", Reply::label);
            let mut data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP,
                uCallbackMessage: CALLBACK,
                hIcon: LoadIconW(GetModuleHandleW(null()), 1usize as _),
                ..Default::default()
            };
            if data.hIcon.is_null() {
                data.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
            }
            let text = format!("EvoParseq Host — {label}");
            for (to, from) in data.szTip.iter_mut().take(127).zip(text.encode_utf16()) {
                *to = from;
            }
            check(Shell_NotifyIconW(operation, &data))?;
            if operation == NIM_ADD {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                check(Shell_NotifyIconW(NIM_SETVERSION, &data))?;
            }
            self.tooltip = text;
            Ok(())
        }
    }
    fn begin_update(&mut self, startup: bool) {
        if self.updates.begin(startup) {
            match std::thread::Builder::new()
                .name("release-metadata".into())
                .spawn(self.adapter.check_update)
            {
                Ok(job) => self.update_job = Some(job),
                Err(error) => self.updates.finish(Err(error.into())),
            }
        }
        self.render_update();
    }
    fn render_update(&self) {
        let service = self
            .last
            .as_ref()
            .map(|r| r.product_version.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or("N/A");
        let available = self
            .updates
            .release
            .as_ref()
            .map(|r| format!(" — {} available", r.version))
            .unwrap_or_default();
        let text = format!(
            "Host service {service} · Tray {}{available}\r\n{}",
            updates::version(),
            self.updates.summary()
        );
        unsafe {
            EnableWindow(
                GetDlgItem(self.hwnd, CHECK_UPDATE as i32),
                (self.updates.phase != updates::Phase::Checking) as i32,
            );
            EnableWindow(
                GetDlgItem(self.hwnd, DOWNLOAD_UPDATE as i32),
                self.updates.release.is_some() as i32,
            );
            SetWindowTextW(self.update_status, wide(text).as_ptr());
        }
    }
    fn begin_export(&mut self, job: fn() -> Result<std::path::PathBuf>) -> Result<()> {
        if self.export_job.is_none() {
            self.export_job = Some(
                std::thread::Builder::new()
                    .name("log-export".into())
                    .spawn(job)?,
            );
            unsafe {
                EnableWindow(GetDlgItem(self.hwnd, EXPORT as i32), 0);
            }
        }
        Ok(())
    }
    fn finish_export(&mut self) -> Option<Result<std::path::PathBuf>> {
        if !self.export_job.as_ref()?.is_finished() {
            return None;
        }
        let result = self
            .export_job
            .take()?
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Log export stopped")));
        unsafe {
            EnableWindow(GetDlgItem(self.hwnd, EXPORT as i32), 1);
        }
        Some(result)
    }
    fn refresh(&mut self) {
        if let Some(result) = self.finish_export() {
            unsafe {
                match result {
                    Ok(folder) => {
                        MessageBoxW(
                            self.hwnd,
                            wide(format!("Logs saved to {}", folder.display())).as_ptr(),
                            wide("EvoParseq Host").as_ptr(),
                            MB_OK | MB_ICONINFORMATION,
                        );
                    }
                    Err(error) => show_error(self.hwnd, &error),
                }
            }
        }
        if self
            .update_job
            .as_ref()
            .is_some_and(|job| job.is_finished())
        {
            if let Some(job) = self.update_job.take() {
                self.updates.finish(
                    job.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Update check stopped"))),
                );
            }
        }
        self.last = (self.adapter.call)(&Request::Status {}).ok();
        let label = self
            .last
            .as_ref()
            .map_or("Host service status unavailable", Reply::label);
        unsafe {
            SetWindowTextW(self.status, wide(label).as_ptr());
        }
        self.render_update();
        self.render_settings();
        if self.tooltip != format!("EvoParseq Host — {label}") {
            let _ = self.notify(NIM_MODIFY);
        }
    }
    fn render_settings(&self) {
        unsafe {
            for handle in [
                self.public,
                self.peer,
                GetDlgItem(self.hwnd, COPY as i32),
                GetDlgItem(self.hwnd, QR as i32),
                GetDlgItem(self.hwnd, SAVE as i32),
            ] {
                EnableWindow(handle, self.last.is_some() as i32);
            }
            for (id, value) in [
                (SPECTATOR, self.last.as_ref().and_then(|r| r.spectator)),
                (STARTUP, self.last.as_ref().and_then(|r| r.startup)),
                (
                    PORT_MAPPING,
                    self.last.as_ref().and_then(|r| r.port_mapping),
                ),
                (DIAGNOSTICS, self.last.as_ref().and_then(|r| r.diagnostics)),
            ] {
                let control = GetDlgItem(self.hwnd, id as i32);
                EnableWindow(control, value.is_some() as i32);
                SendMessageW(
                    control,
                    BM_SETCHECK,
                    match value {
                        Some(true) => BST_CHECKED,
                        Some(false) => BST_UNCHECKED,
                        None => BST_INDETERMINATE,
                    } as usize,
                    0,
                );
            }
        }
    }
    fn show(&mut self) {
        self.last = (self.adapter.call)(&Request::PublicKey {})
            .ok()
            .filter(|r| r.error.is_none());
        unsafe {
            SetWindowTextW(
                self.public,
                wide(self.last.as_ref().map_or("", |r| r.public_key.as_str())).as_ptr(),
            );
            SetWindowTextW(
                self.peer,
                wide(self.last.as_ref().map_or("", |r| r.peer.as_str())).as_ptr(),
            );
            SetWindowTextW(
                self.status,
                wide(
                    self.last
                        .as_ref()
                        .map_or("Host service status unavailable", Reply::label),
                )
                .as_ptr(),
            );
            ShowWindow(self.hwnd, SW_SHOW);
            SetForegroundWindow(self.hwnd);
        }
        self.render_settings();
        self.render_update();
    }
    fn apply(&mut self, request: Request) -> Result<()> {
        let reply = (self.adapter.call)(&request)?;
        if let Some(error) = &reply.error {
            anyhow::bail!("{error}");
        }
        self.last = Some(reply);
        let _ = self.notify(NIM_MODIFY);
        Ok(())
    }
    fn action(&mut self, action: usize) -> Result<()> {
        match action {
            EXPORT => self.begin_export(super::export::download)?,
            VDD => open_release(self.hwnd, VDD_URL)?,
            CHECK_UPDATE => self.begin_update(false),
            DOWNLOAD_UPDATE | CHANGELOG => {
                let url = match (&self.updates.release, action) {
                    (Some(release), DOWNLOAD_UPDATE) => release.download_url.as_str(),
                    (Some(release), _) => release.release_url.as_str(),
                    (None, CHANGELOG) => updates::notes_url(),
                    _ => return Ok(()),
                };
                open_release(self.hwnd, url)?;
            }
            SETTINGS => self.show(),
            QR => unsafe {
                let mut text = [0u16; 514];
                let n = GetWindowTextW(self.public, text.as_mut_ptr(), text.len() as i32);
                ensure!(n > 0, "Host public key unavailable");
                ensure!(n <= 512, "Host public key exceeds the pairing limit");
                let qr = evoparseq_core::pairing_qr::PairingQr::new(&String::from_utf16(
                    &text[..n as usize],
                )?)?;
                QR_IMAGE.replace(Some(qr));
                InvalidateRect(self.qr_window, null(), 1);
                ShowWindow(self.qr_window, SW_SHOW);
                SetForegroundWindow(self.qr_window);
            },
            COPY => unsafe {
                SendMessageW(self.public, EM_SETSEL, 0, -1);
                SendMessageW(self.public, WM_COPY, 0, 0);
            },
            CONNECT | RECONNECT => {
                (self.adapter.start)()?;
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let request = if action == CONNECT {
                        Request::Connect {}
                    } else {
                        Request::Reconnect {}
                    };
                    match self.apply(request) {
                        Ok(()) => break,
                        Err(_) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(50))
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            DISCONNECT => self.apply(Request::Disconnect {})?,
            SPECTATOR => {
                if let Some(current) = self.last.as_ref().and_then(|r| r.spectator) {
                    self.apply(Request::Spectator { enabled: !current })?;
                }
            }
            PORT_MAPPING => {
                if let Some(current) = self.last.as_ref().and_then(|r| r.port_mapping) {
                    self.apply(Request::PortMapping { enabled: !current })?;
                }
            }
            DIAGNOSTICS => {
                if let Some(current) = self.last.as_ref().and_then(|r| r.diagnostics) {
                    self.apply(Request::Diagnostics { enabled: !current })?;
                }
            }
            STARTUP => {
                if let Some(current) = self.last.as_ref().and_then(|r| r.startup) {
                    self.apply(Request::Autostart { enabled: !current })?;
                }
            }
            INSTALL => {
                ensure!(
                    matches!((self.adapter.installed)(), Ok(false)),
                    "Host service is installed, or installation status is unavailable"
                );
                (self.adapter.install)(self.hwnd)?;
            }
            QUIT if !self.managed => self.quit = true,
            SAVE => {
                let mut key = [0u16; 3073];
                let len = unsafe { GetWindowTextW(self.peer, key.as_mut_ptr(), key.len() as i32) };
                ensure!(len >= 0, "Cannot read client public key");
                let key = String::from_utf16(&key[..len as usize])?;
                let key = super::lifecycle::parse_peers(&key)?.join("\r\n");
                self.apply(Request::Pair { key })?;
                unsafe {
                    SetWindowTextW(self.status, wide("Permitted client keys saved.").as_ptr());
                }
            }
            _ => {}
        }
        self.render_settings();
        Ok(())
    }
    fn menu_items(&self) -> Result<Menu> {
        unsafe {
            let raw = CreatePopupMenu();
            ensure!(!raw.is_null(), "Cannot create host menu");
            let menu = Menu(raw);
            let installed = (self.adapter.installed)().ok();
            let connected = self.last.as_ref().is_some_and(|r| r.desired);
            let label = self
                .last
                .as_ref()
                .map_or("Host service status unavailable", Reply::label);
            let version = format!("EvoParseq Host {}", updates::version());
            let disabled = |enabled| {
                if enabled {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                }
            };
            for (id, flags, text) in [
                (SETTINGS, MF_STRING, "Settings…"),
                (0, MF_STRING | MF_GRAYED, version.as_str()),
                (0, MF_SEPARATOR, ""),
                (0, MF_STRING | MF_GRAYED, label),
                (
                    CONNECT,
                    disabled(!connected && (self.last.is_some() || installed == Some(true))),
                    "Connect",
                ),
                (DISCONNECT, disabled(connected), "Disconnect"),
                (RECONNECT, disabled(connected), "Reconnect"),
                (0, MF_SEPARATOR, ""),
                (
                    INSTALL,
                    disabled(installed == Some(false)),
                    "Install host service…",
                ),
            ] {
                let text = wide(text);
                check(AppendMenuW(
                    menu.0,
                    flags,
                    id,
                    if flags == MF_SEPARATOR {
                        null()
                    } else {
                        text.as_ptr()
                    },
                ))?;
            }
            Ok(menu)
        }
    }
    unsafe fn menu(&mut self) {
        let menu = match self.menu_items() {
            Ok(menu) => menu,
            Err(error) => {
                show_error(self.hwnd, &error);
                return;
            }
        };
        let mut point = POINT::default();
        GetCursorPos(&mut point);
        SetForegroundWindow(self.hwnd);
        let selected = TrackPopupMenu(
            menu.0,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            self.hwnd,
            null(),
        );
        PostMessageW(self.hwnd, WM_NULL, 0, 0);
        if selected != 0 {
            if let Err(error) = self.action(selected as usize) {
                show_error(self.hwnd, &error);
            }
        }
    }
}
fn open_release(hwnd: HWND, url: &str) -> Result<()> {
    ensure!(
        url == VDD_URL || updates::allowed_url(url),
        "Untrusted release URL"
    );
    let result = unsafe {
        ShellExecuteW(
            hwnd,
            wide("open").as_ptr(),
            wide(url).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    ensure!(result as isize > 32, "Could not open release page");
    Ok(())
}
unsafe fn show_error(hwnd: HWND, error: &anyhow::Error) {
    MessageBoxW(
        hwnd,
        wide(error.to_string()).as_ptr(),
        wide("EvoParseq Host").as_ptr(),
        MB_OK | MB_ICONERROR,
    );
}
struct Context {
    state: RefCell<State>,
    restore_icon: Cell<bool>,
    quit: Cell<bool>,
    taskbar: u32,
}
impl Context {
    fn done(&self) -> bool {
        self.quit.get() || self.state.borrow().quit
    }
}
unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(lparam as *const CREATESTRUCTW);
        let context = create.lpCreateParams.cast::<Context>();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, context as isize);
        (*context).state.borrow_mut().hwnd = hwnd;
    }
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context;
    if pointer.is_null() {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    let context = &*pointer;
    if context.taskbar != 0 && message == context.taskbar {
        context.restore_icon.set(true);
        return 0;
    }
    match message {
        WM_CLOSE => {
            if let Ok(state) = context.state.try_borrow() {
                ShowWindow(state.qr_window, SW_HIDE);
            }
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                context.quit.set(true);
            }
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        CALLBACK | WM_TIMER | WM_COMMAND => {
            // Native menus/dialogs can pump nested window messages. Never create
            // aliased mutable Rust references or recursively change UI state.
            let Ok(mut state) = context.state.try_borrow_mut() else {
                return 0;
            };
            match message {
                CALLBACK => match (lparam as u32) & 0xffff {
                    WM_CONTEXTMENU | WM_RBUTTONUP => state.menu(),
                    NIN_BALLOONUSERCLICK | NIN_SELECT | WM_LBUTTONDBLCLK => state.show(),
                    _ => {}
                },
                WM_COMMAND if (wparam >> 16) == BN_CLICKED as usize => {
                    if let Err(error) = state.action(wparam & 0xffff) {
                        show_error(hwnd, &error);
                    }
                }
                WM_TIMER if wparam == TIMER => {
                    if context.restore_icon.replace(false) && state.notify(NIM_ADD).is_err() {
                        context.restore_icon.set(true);
                    }
                    state.refresh();
                    if let Some(notice) = state.updates.notice() {
                        state.updates.dismiss();
                        let mut data = NOTIFYICONDATAW {
                            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                            hWnd: hwnd,
                            uID: 1,
                            uFlags: NIF_INFO,
                            dwInfoFlags: NIIF_INFO,
                            ..Default::default()
                        };
                        for (to, from) in data
                            .szInfoTitle
                            .iter_mut()
                            .zip("EvoParseq Host - Update available".encode_utf16())
                        {
                            *to = from;
                        }
                        for (to, from) in data.szInfo.iter_mut().take(255).zip(
                            format!("{notice} Open Settings to review and download.")
                                .encode_utf16(),
                        ) {
                            *to = from;
                        }
                        Shell_NotifyIconW(NIM_MODIFY, &data);
                    }
                }
                _ => {}
            }
            0
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}
// One tray per UI thread. Painting never borrows the controller during a synchronous window message.
thread_local! {static QR_IMAGE:RefCell<Option<evoparseq_core::pairing_qr::PairingQr>>=const{RefCell::new(None)};}
unsafe extern "system" fn qr_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let mut area = RECT::default();
            GetClientRect(hwnd, &mut area);
            FillRect(dc, &area, GetStockObject(WHITE_BRUSH) as _);
            let mut hint = wide(evoparseq_core::pairing_qr::HINT);
            let flags = DT_CENTER | DT_WORDBREAK;
            let mut measure = RECT {
                right: (area.right - 24).max(1),
                ..Default::default()
            };
            let height = DrawTextW(dc, hint.as_mut_ptr(), -1, &mut measure, flags | DT_CALCRECT);
            let mut caption = RECT {
                left: 12,
                right: area.right - 12,
                top: (area.bottom - height - 12).max(0),
                bottom: area.bottom,
            };
            DrawTextW(dc, hint.as_mut_ptr(), -1, &mut caption, flags);
            area.bottom = (caption.top - 8).max(0);
            QR_IMAGE.with_borrow(|image| {
                if let Some(qr) = image {
                    let side = qr.side as i32;
                    let unit = (area.right.min(area.bottom) / side).max(1);
                    let ox = (area.right - side * unit) / 2;
                    let oy = (area.bottom - side * unit) / 2;
                    let black = GetStockObject(BLACK_BRUSH);
                    for &(x, y, len) in &qr.runs {
                        let left = ox + x as i32 * unit;
                        let top = oy + y as i32 * unit;
                        FillRect(
                            dc,
                            &RECT {
                                left,
                                top,
                                right: left + len as i32 * unit,
                                bottom: top + unit,
                            },
                            black as _,
                        );
                    }
                }
            });
            EndPaint(hwnd, &paint);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn form(context: &Context, class: &[u16]) -> Result<HWND> {
    let instance = GetModuleHandleW(null());
    let definition = WNDCLASSW {
        lpfnWndProc: Some(procedure),
        hIcon: LoadIconW(instance, 1usize as _),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as usize as _,
        ..Default::default()
    };
    ensure!(
        RegisterClassW(&definition) != 0,
        "Host tray window registration failed"
    );
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW,
        class.as_ptr(),
        wide(format!("EvoParseq Host {} — Settings", updates::version())).as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        760,
        647,
        null_mut(),
        null_mut(),
        instance,
        (context as *const Context).cast(),
    );
    ensure!(!hwnd.is_null(), "Host pairing window creation failed");
    let mut state = context.state.borrow_mut();
    let child = |kind: &str, text: &str, style: u32, x, y, w, h, id: usize| {
        CreateWindowExW(
            0,
            wide(kind).as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            x,
            y,
            w,
            h,
            hwnd,
            id as HMENU,
            instance,
            null(),
        )
    };
    child(
        "STATIC",
        "Host public pairing key — copy this to your client",
        0,
        20,
        20,
        700,
        22,
        0,
    );
    state.public = child(
        "EDIT",
        "",
        WS_BORDER | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_READONLY as u32 | WS_VSCROLL,
        20,
        45,
        700,
        65,
        0,
    );
    child(
        "BUTTON",
        "Copy host key",
        BS_PUSHBUTTON as u32,
        20,
        117,
        140,
        28,
        COPY,
    );
    let qr_class = wide("EvoParseqHostPublicKeyQr");
    let qr_def = WNDCLASSW {
        lpfnWndProc: Some(qr_proc),
        lpszClassName: qr_class.as_ptr(),
        ..definition
    };
    ensure!(
        RegisterClassW(&qr_def) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
        "QR registration failed"
    );
    state.qr_window = CreateWindowExW(
        0,
        qr_class.as_ptr(),
        wide("EvoParseq Host - Email public key").as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        480,
        584,
        hwnd,
        null_mut(),
        instance,
        null(),
    );
    ensure!(!state.qr_window.is_null(), "Cannot open QR window");
    child(
        "BUTTON",
        evoparseq_core::pairing_qr::SHOW,
        BS_PUSHBUTTON as u32,
        175,
        117,
        155,
        28,
        QR,
    );
    child(
        "STATIC",
        "Permitted client public keys (one per line; one active session)",
        0,
        20,
        157,
        700,
        22,
        0,
    );
    state.peer = child(
        "EDIT",
        "",
        WS_BORDER | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | WS_VSCROLL,
        20,
        183,
        700,
        65,
        0,
    );
    SendMessageW(state.peer, EM_SETLIMITTEXT, 3072, 0);
    child(
        "BUTTON",
        "Save service and connection logs",
        BS_3STATE as u32,
        20,
        259,
        305,
        30,
        DIAGNOSTICS,
    );
    child(
        "BUTTON",
        crate::log_export::LABEL,
        BS_PUSHBUTTON as u32,
        330,
        259,
        205,
        30,
        EXPORT,
    );
    child(
        "BUTTON",
        "Save client keys",
        BS_DEFPUSHBUTTON as u32,
        550,
        259,
        170,
        30,
        SAVE,
    );
    state.status = child(
        "STATIC",
        "Connecting to host service…",
        0,
        20,
        299,
        700,
        22,
        0,
    );
    state.update_status = child("STATIC", "", 0, 20, 330, 700, 48, 0);
    for (x, w, id, label) in [
        (20, 180, CHECK_UPDATE, updates::CHECK),
        (215, 220, DOWNLOAD_UPDATE, updates::DOWNLOAD),
        (450, 160, CHANGELOG, updates::CHANGELOG),
    ] {
        child("BUTTON", label, BS_PUSHBUTTON as u32, x, 390, w, 30, id);
    }
    child("STATIC", updates::MANUAL, 0, 20, 435, 700, 22, 0);
    child(
        "BUTTON",
        "Start with Windows (before sign-in)",
        BS_3STATE as u32,
        20,
        475,
        320,
        30,
        STARTUP,
    );
    child(
        "BUTTON",
        "Rubylight VDD help…",
        BS_PUSHBUTTON as u32,
        350,
        475,
        185,
        30,
        VDD,
    );
    child(
        "BUTTON",
        "Allow paired clients to request temporary UDP ports on this router (PCP / NAT-PMP)",
        BS_3STATE as u32,
        20,
        514,
        700,
        30,
        PORT_MAPPING,
    );
    child(
        "BUTTON",
        "Spectator mode — disable remote keyboard, mouse and controllers",
        BS_3STATE as u32,
        20,
        553,
        700,
        30,
        SPECTATOR,
    );
    if !state.managed {
        child(
            "BUTTON",
            "Close tray",
            BS_PUSHBUTTON as u32,
            550,
            475,
            170,
            30,
            QUIT,
        );
    }
    state.render_update();
    state.render_settings();
    Ok(hwnd)
}
pub fn run(stop_event: Option<&str>) -> Result<()> {
    let adapter = Adapter {
        call,
        start: super::service::start,
        install,
        installed: super::service::installed,
        check_update: || evoparseq_core::update_http::check(Component::Host),
    };
    let sid = super::ipc::current_sid()?;
    let mutex_name = format!("Local\\EvoParseq.Host.Tray.{sid}");
    let mutex = unsafe { CreateMutexW(null(), 0, wide(mutex_name).as_ptr()) };
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let _single = Handle::new(mutex)?;
    if already {
        return Ok(());
    }
    let stop = if let Some(name) = stop_event {
        super::lifecycle::validate_event_name(name)?;
        Some(Handle::new(unsafe {
            OpenEventW(SYNCHRONIZE, 0, wide(name).as_ptr())
        })?)
    } else {
        None
    };
    let state = State::new(adapter, stop.is_some());
    let context = Box::new(Context {
        taskbar: state.taskbar,
        state: RefCell::new(state),
        restore_icon: Cell::new(false),
        quit: Cell::new(false),
    });
    let class = wide("EvoParseq.Host.Tray.v1");
    let hwnd = unsafe { form(&context, &class)? };
    let result: Result<()> = (|| {
        context.state.borrow_mut().refresh();
        context.state.borrow_mut().begin_update(true);
        if context.state.borrow_mut().notify(NIM_ADD).is_err() {
            context.restore_icon.set(true);
        }
        unsafe {
            SetTimer(hwnd, TIMER, 1000, None);
        }
        let unpaired = context
            .state
            .borrow()
            .last
            .as_ref()
            .is_some_and(|r| !r.configured);
        if unpaired {
            context.state.borrow_mut().show();
        }
        let handles = stop.as_ref().map(|h| h.0).into_iter().collect::<Vec<_>>();
        while !context.done() {
            let wait = unsafe {
                MsgWaitForMultipleObjectsEx(
                    handles.len() as u32,
                    handles.as_ptr(),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if !handles.is_empty() && wait == WAIT_OBJECT_0 {
                break;
            }
            ensure!(wait != WAIT_FAILED, "Host tray message wait failed");
            let mut message = MSG::default();
            while unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if message.message == WM_QUIT {
                    context.quit.set(true);
                    break;
                }
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        Ok(())
    })();
    unsafe {
        KillTimer(hwnd, TIMER);
        let _ = context.state.borrow_mut().notify(NIM_DELETE);
        DestroyWindow(hwnd);
        UnregisterClassW(class.as_ptr(), GetModuleHandleW(null()));
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    use evoparseq_core::host_status::Signaling;
    fn fake(request: &Request) -> Result<Reply> {
        Ok(Reply {
            product_version: evoparseq_core::updates::version().into(),
            version: 1,
            signaling: Signaling::Connected,
            session_active: false,
            configured: true,
            desired: !matches!(request, Request::Disconnect {}),
            startup: Some(!matches!(request, Request::Autostart { enabled: false })),
            spectator: Some(matches!(request, Request::Spectator { enabled: true })),
            port_mapping: Some(matches!(request, Request::PortMapping { enabled: true })),
            diagnostics: Some(matches!(request, Request::Diagnostics { enabled: true })),
            known: true,
            public_key: "public fixture only".into(),
            peer: String::new(),
            error: None,
        })
    }
    fn no_privilege() -> Result<()> {
        Ok(())
    }
    fn no_install(_: HWND) -> Result<()> {
        Ok(())
    }
    fn unavailable(_: &Request) -> Result<Reply> {
        anyhow::bail!("isolated unavailable controller")
    }
    #[test]
    fn compact_menu_keeps_settings_offline_and_install_requires_confirmed_absence() {
        type InstallationProbe = fn() -> Result<bool>;
        let cases: [(InstallationProbe, bool); 3] = [
            (|| Ok(false), true),
            (|| Ok(true), false),
            (|| Err(anyhow::anyhow!("isolated SCM access error")), false),
        ];
        for (installed, enabled) in cases {
            let mut state = State::new(
                Adapter {
                    call: unavailable,
                    start: no_privilege,
                    install: |_| panic!("disabled installer must not run"),
                    check_update: || Ok(Outcome::NotPublished),
                    installed,
                },
                false,
            );
            let menu = state.menu_items().unwrap();
            unsafe {
                let commands = (0..GetMenuItemCount(menu.0))
                    .map(|i| GetMenuItemID(menu.0, i))
                    .filter(|id| *id != 0 && *id != u32::MAX)
                    .collect::<Vec<_>>();
                assert_eq!(
                    commands,
                    vec![
                        SETTINGS as u32,
                        CONNECT as u32,
                        DISCONNECT as u32,
                        RECONNECT as u32,
                        INSTALL as u32
                    ]
                );
                assert_eq!(
                    GetMenuState(menu.0, INSTALL as u32, MF_BYCOMMAND) & MF_GRAYED == 0,
                    enabled
                );
                assert_eq!(
                    GetMenuState(menu.0, SETTINGS as u32, MF_BYCOMMAND) & MF_GRAYED,
                    0
                );
                let mut title = [0u16; 256];
                let len = GetMenuStringW(
                    menu.0,
                    1,
                    title.as_mut_ptr(),
                    title.len() as i32,
                    MF_BYPOSITION,
                );
                assert!(String::from_utf16(&title[..len as usize])
                    .unwrap()
                    .contains(env!("CARGO_PKG_VERSION")));
            }
            if !enabled {
                assert!(state.action(INSTALL).is_err());
            }
        }
    }
    #[test]
    fn pairing_form_and_tray_commands_use_isolated_adapters_not_profiles_or_services() {
        let state = State::new(
            Adapter {
                call: fake,
                start: no_privilege,
                install: no_install,
                installed: || Ok(false),
                check_update: || Ok(Outcome::NotPublished),
            },
            false,
        );
        let class = wide(format!(
            "EvoParseq.Tray.Test.{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        let context = Context {
            taskbar: state.taskbar,
            state: RefCell::new(state),
            restore_icon: Cell::new(false),
            quit: Cell::new(false),
        };
        let hwnd = unsafe { form(&context, &class) }.unwrap();
        // No icon is registered for this fixture, so the shell cannot display a real notification.
        {
            let mut state = context.state.borrow_mut();
            assert!(state.updates.begin(true));
            state
                .updates
                .finish(Ok(Outcome::Available(updates::Available {
                    version: "2.0.0".into(),
                    notes: "Fixture".into(),
                    download_url: String::new(),
                    release_url: String::new(),
                })));
            assert!(state.updates.notice().is_some());
        }
        unsafe {
            SendMessageW(hwnd, WM_TIMER, TIMER, 0);
        }
        assert!(context.state.borrow().updates.notice().is_none());
        assert!(context.state.borrow().updates.release.is_some());
        unsafe {
            SendMessageW(hwnd, CALLBACK, 0, NIN_BALLOONUSERCLICK as isize);
            assert_ne!(IsWindowVisible(hwnd), 0);
        }
        context.state.borrow_mut().updates = Default::default();
        let mut state = context.state.borrow_mut();
        state.refresh();
        assert!(state.last.as_ref().unwrap().desired);
        state.begin_export(|| Ok("fixture".into())).unwrap();
        state.action(EXPORT).unwrap();
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(result) = state.finish_export() {
                assert_eq!(result.unwrap(), std::path::PathBuf::from("fixture"));
                break;
            }
            assert!(Instant::now() < limit);
            std::thread::yield_now();
        }
        assert!(state.export_job.is_none());
        state.adapter.call = unavailable;
        state.action(SETTINGS).unwrap();
        assert!(state.last.is_none());
        unsafe {
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert_eq!(
                windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(GetDlgItem(
                    hwnd,
                    SAVE as i32
                )),
                0
            );
        }
        state.adapter.call = fake;
        state.action(SETTINGS).unwrap();
        assert_eq!(updates::version(), env!("CARGO_PKG_VERSION"));
        state.action(CHECK_UPDATE).unwrap();
        state.action(CHECK_UPDATE).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.updates.phase == updates::Phase::Checking && Instant::now() < deadline {
            state.refresh();
            std::thread::yield_now();
        }
        assert_eq!(state.updates.phase, updates::Phase::NotPublished);
        assert!(state.update_job.is_none());
        state.updates.finish(Ok(Outcome::Available(updates::Available {
            version:"2.0.0".into(),notes:"Fixture notes".into(),
            download_url:"https://github.com/EvoParseq/EvoParseq/releases/download/v2.0.0/EvoParseq-Host-v2.0.0-win64.msi".into(),
            release_url:"https://github.com/EvoParseq/EvoParseq/releases/tag/v2.0.0".into(),
        })));
        state.render_update();
        let mut text = [0u16; 512];
        let len =
            unsafe { GetWindowTextW(state.update_status, text.as_mut_ptr(), text.len() as i32) };
        assert!(String::from_utf16(&text[..len as usize])
            .unwrap()
            .contains("2.0.0 available"));
        state
            .updates
            .finish(Err(anyhow::anyhow!("isolated fixture")));
        state.render_update();
        state.action(DOWNLOAD_UPDATE).unwrap();
        assert!(!unsafe { GetDlgItem(hwnd, VDD as i32) }.is_null());
        assert!(open_release(hwnd, "https://untrusted.invalid").is_err());
        for expected in [BST_CHECKED, BST_UNCHECKED] {
            state.action(SPECTATOR).unwrap();
            assert_eq!(
                unsafe { SendMessageW(GetDlgItem(hwnd, SPECTATOR as i32), BM_GETCHECK, 0, 0) },
                expected as isize
            );
        }
        for expected in [BST_CHECKED, BST_UNCHECKED] {
            state.action(PORT_MAPPING).unwrap();
            assert_eq!(
                unsafe { SendMessageW(GetDlgItem(hwnd, PORT_MAPPING as i32), BM_GETCHECK, 0, 0) },
                expected as isize
            );
        }
        for expected in [BST_CHECKED, BST_UNCHECKED] {
            state.action(DIAGNOSTICS).unwrap();
            assert_eq!(
                unsafe { SendMessageW(GetDlgItem(hwnd, DIAGNOSTICS as i32), BM_GETCHECK, 0, 0) },
                expected as isize
            );
        }
        for action in [CONNECT, DISCONNECT, RECONNECT, STARTUP, INSTALL] {
            state.action(action).unwrap();
        }
        unsafe {
            assert_eq!(
                SendMessageW(GetDlgItem(hwnd, STARTUP as i32), BM_GETCHECK, 0, 0),
                BST_UNCHECKED as isize
            );
        }
        state.action(STARTUP).unwrap();
        unsafe {
            assert_eq!(
                SendMessageW(GetDlgItem(hwnd, STARTUP as i32), BM_GETCHECK, 0, 0),
                BST_CHECKED as isize
            );
        }
        unsafe {
            SetWindowTextW(state.peer, wide("invalid fixture").as_ptr());
        }
        assert!(state.action(SAVE).is_err());
        let peer = evoparseq_core::secure::Identity::generate()
            .public
            .to_string();
        unsafe {
            SetWindowTextW(state.public, wide(&peer).as_ptr());
            state.action(QR).unwrap();
            assert!(QR_IMAGE.with_borrow(Option::is_some));
            SendMessageW(state.qr_window, WM_PAINT, 0, 0);
            SendMessageW(state.qr_window, WM_CLOSE, 0, 0);
            SetWindowTextW(state.peer, wide(peer).as_ptr());
        }
        state.action(SAVE).unwrap();
        state.action(QUIT).unwrap();
        assert!(state.quit);
        unsafe {
            SendMessageW(hwnd, WM_CLOSE, 0, 0);
            SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0);
            SendMessageW(hwnd, WM_ENDSESSION, 0, 0);
            assert!(
                !context.quit.get(),
                "cancelled sign-out must preserve the tray"
            );
            SendMessageW(hwnd, WM_ENDSESSION, 1, 0);
            assert!(context.quit.get());
            DestroyWindow(hwnd);
            UnregisterClassW(class.as_ptr(), GetModuleHandleW(null()));
        }
        let mut managed = State::new(
            Adapter {
                call: fake,
                start: no_privilege,
                install: no_install,
                installed: || Ok(false),
                check_update: || Ok(Outcome::NotPublished),
            },
            true,
        );
        managed.action(QUIT).unwrap();
        assert!(!managed.quit);
    }
}
