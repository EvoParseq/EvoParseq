//! Ordinary-user tray and pairing form. Every privileged operation goes through
//! the authenticated local controller; this process never opens the host identity.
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
    Graphics::Gdi::COLOR_WINDOW,
    Storage::FileSystem::SYNCHRONIZE,
    System::{LibraryLoader::GetModuleHandleW, Threading::*},
    UI::{
        Controls::{EM_SETLIMITTEXT, EM_SETSEL},
        Input::KeyboardAndMouse::EnableWindow,
        Shell::*,
        WindowsAndMessaging::*,
    },
};
const CALLBACK: u32 = WM_APP + 1;
const TIMER: usize = 1;
const PAIR: usize = 100;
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
#[derive(Clone, Copy)]
struct Adapter {
    call: fn(&Request) -> Result<Reply>,
    start: fn() -> Result<()>,
    install: fn(HWND) -> Result<()>,
    check_update: fn() -> Result<Outcome>,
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
struct State {
    hwnd: HWND,
    public: HWND,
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
    update_status: HWND,
}
impl State {
    fn new(adapter: Adapter, managed: bool) -> Self {
        Self {
            hwnd: null_mut(),
            public: null_mut(),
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
    fn begin_update(&mut self) {
        if self.updates.begin() {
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
    fn refresh(&mut self) {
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
        if self.tooltip != format!("EvoParseq Host — {label}") {
            let _ = self.notify(NIM_MODIFY);
        }
    }
    fn show(&mut self) -> Result<()> {
        let reply = (self.adapter.call)(&Request::PublicKey {})?;
        if let Some(error) = &reply.error {
            anyhow::bail!("{error}");
        }
        unsafe {
            SetWindowTextW(self.public, wide(&reply.public_key).as_ptr());
            SetWindowTextW(self.peer, wide(&reply.peer).as_ptr());
            ShowWindow(self.hwnd, SW_SHOW);
            SetForegroundWindow(self.hwnd);
        }
        self.last = Some(reply);
        Ok(())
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
            CHECK_UPDATE => self.begin_update(),
            DOWNLOAD_UPDATE | CHANGELOG => {
                let url = match (&self.updates.release, action) {
                    (Some(release), DOWNLOAD_UPDATE) => release.download_url.as_str(),
                    (Some(release), _) => release.release_url.as_str(),
                    (None, CHANGELOG) => updates::notes_url(),
                    _ => return Ok(()),
                };
                open_release(self.hwnd, url)?;
            }
            PAIR => self.show()?,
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
            STARTUP => {
                if let Some(current) = self.last.as_ref().and_then(|r| r.startup) {
                    self.apply(Request::Autostart { enabled: !current })?;
                }
            }
            INSTALL => (self.adapter.install)(self.hwnd)?,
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
        Ok(())
    }
    unsafe fn menu(&mut self) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        struct Menu(HMENU);
        impl Drop for Menu {
            fn drop(&mut self) {
                unsafe {
                    DestroyMenu(self.0);
                }
            }
        }
        let _owned = Menu(menu);
        let label = self
            .last
            .as_ref()
            .map_or("Host service status unavailable", Reply::label);
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide(label).as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let connected = self.last.as_ref().is_some_and(|r| r.desired);
        for (id, label, enabled) in [
            (PAIR, "Pairing keys…", self.last.is_some()),
            (CONNECT, "Connect", !connected),
            (DISCONNECT, "Disconnect", connected),
            (RECONNECT, "Reconnect", connected),
        ] {
            AppendMenuW(
                menu,
                MF_STRING | if enabled { 0 } else { MF_GRAYED },
                id,
                wide(label).as_ptr(),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(
            menu,
            MF_STRING | MF_GRAYED,
            0,
            wide(format!("EvoParseq Host {}", updates::version())).as_ptr(),
        );
        AppendMenuW(
            menu,
            MF_STRING | MF_GRAYED,
            0,
            wide(self.updates.status()).as_ptr(),
        );
        for (id, label, enabled) in [
            (
                CHECK_UPDATE,
                updates::CHECK,
                self.updates.phase != updates::Phase::Checking,
            ),
            (
                DOWNLOAD_UPDATE,
                updates::DOWNLOAD,
                self.updates.release.is_some(),
            ),
            (CHANGELOG, updates::CHANGELOG, true),
        ] {
            AppendMenuW(
                menu,
                MF_STRING | if enabled { 0 } else { MF_GRAYED },
                id,
                wide(label).as_ptr(),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let startup = self.last.as_ref().and_then(|r| r.startup);
        AppendMenuW(
            menu,
            MF_STRING
                | if startup == Some(true) { MF_CHECKED } else { 0 }
                | if startup.is_none() { MF_GRAYED } else { 0 },
            STARTUP,
            wide("Start with Windows (before sign-in)").as_ptr(),
        );
        AppendMenuW(
            menu,
            MF_STRING,
            INSTALL,
            wide("Install host service…").as_ptr(),
        );
        if !self.managed {
            AppendMenuW(menu, MF_STRING, QUIT, wide("Close tray").as_ptr());
        }
        let mut point = POINT::default();
        GetCursorPos(&mut point);
        SetForegroundWindow(self.hwnd);
        let selected = TrackPopupMenu(
            menu,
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
    ensure!(updates::allowed_url(url), "Untrusted release URL");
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
    MessageBoxW(hwnd,wide(format!("{error}\n\nOnly public pairing keys belong in this window. Start/install the service if it is unavailable.")).as_ptr(),wide("EvoParseq Host").as_ptr(),MB_OK|MB_ICONERROR);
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
                    NIN_SELECT | WM_LBUTTONDBLCLK => {
                        if let Err(error) = state.show() {
                            show_error(hwnd, &error);
                        }
                    }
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
                }
                _ => {}
            }
            0
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}
unsafe fn form(context: &Context, class: &[u16]) -> Result<HWND> {
    let instance = GetModuleHandleW(null());
    let definition = WNDCLASSW {
        lpfnWndProc: Some(procedure),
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
        wide(format!(
            "EvoParseq Host {} — Pairing & updates",
            updates::version()
        ))
        .as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        760,
        510,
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
    state.render_update();
    Ok(hwnd)
}
pub fn run(stop_event: Option<&str>) -> Result<()> {
    let adapter = Adapter {
        call,
        start: super::service::start,
        install,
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
        context.state.borrow_mut().begin_update();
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
            context.state.borrow_mut().show()?;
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
    #[test]
    fn pairing_form_and_tray_commands_use_isolated_adapters_not_profiles_or_services() {
        let state = State::new(
            Adapter {
                call: fake,
                start: no_privilege,
                install: no_install,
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
        let mut state = context.state.borrow_mut();
        state.refresh();
        assert!(state.last.as_ref().unwrap().desired);
        state.action(PAIR).unwrap();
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
        assert!(open_release(hwnd, "https://untrusted.invalid").is_err());
        for action in [CONNECT, DISCONNECT, RECONNECT, STARTUP, INSTALL] {
            state.action(action).unwrap();
        }
        unsafe {
            SetWindowTextW(state.peer, wide("invalid fixture").as_ptr());
        }
        assert!(state.action(SAVE).is_err());
        let peer = evoparseq_core::secure::Identity::generate()
            .public
            .to_string();
        unsafe {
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
                check_update: || Ok(Outcome::NotPublished),
            },
            true,
        );
        managed.action(QUIT).unwrap();
        assert!(!managed.quit);
    }
}
