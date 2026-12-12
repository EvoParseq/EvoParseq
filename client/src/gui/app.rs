use super::{platform, view};
use crate::{
    desktop::{self, Appearance, Editor, Page},
    model::{Book, Options},
    network,
};
use anyhow::{Context, Result};
use iced::{window, Subscription, Task, Theme};
use std::{path::PathBuf, sync::Arc, time::Duration};
use zeroize::Zeroizing;
pub struct App {
    pub book: Book,
    pub edit: Editor,
    pub public: String,
    identity: PathBuf,
    path: PathBuf,
    pub main: window::Id,
    pub overlay: Option<window::Id>,
    pub flyout: Option<window::Id>,
    pub expanded: bool,
    pub stats: bool,
    pub active: Option<platform::Session>,
    turn: network::Service,
    quitting: bool,
    starting: bool,
    peer: Option<String>,
    overlay_handle: Option<usize>,
    flyout_handle: Option<usize>,
    bar_offset: (i32, i32),
}
#[derive(Clone)]
pub enum Message {
    Ignore,
    Opened(window::Id),
    Close(window::Id),
    Tick,
    Moved(window::Id),
    BarMoved(platform::Anchor),
    Drag(window::Id),
    Minimize,
    Maximize,
    Navigate(Page),
    Select(usize),
    Add,
    Remove,
    Name(String),
    Key(String),
    Save,
    Appearance(Appearance),
    CopyKey,
    CopyHost,
    Connect,
    ConnectTo(usize),
    Started(Arc<std::sync::Mutex<Option<Result<platform::Session, String>>>>),
    Expand,
    Stats,
    Disconnect,
    Fullscreen,
    Input(String),
    Audio(bool),
    Display(String),
    Route(String),
    Turn(bool),
    KeyId(String),
    Token(Zeroizing<String>),
    Ttl(String),
    Cache(bool),
    Forget(bool),
    Resolution(String),
    ToggleOverlay,
    Fps(String),
    Bitrate(String),
    OverlayHandle(window::Id, usize),
    Manage(usize),
}
impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EvoParseq UI event")
    }
}
pub fn run() -> Result<()> {
    platform::configure_renderer();
    let options = Options::parse(std::env::args_os().skip(1))?;
    let directory =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?)
            .join("EvoParseq");
    std::fs::create_dir_all(&directory)?;
    let identity = options
        .identity
        .unwrap_or_else(|| directory.join("client-identity.dpapi"));
    let public = match std::fs::metadata(&identity) {
        Ok(_) => evoparseq_host::identity::load(&identity)?.public_key(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evoparseq_host::identity::create(&identity)?
        }
        Err(e) => return Err(e.into()),
    }
    .to_hex();
    let _guard = if let Some(log) = options.log {
        if let Ok(existing) = std::fs::canonicalize(&log) {
            anyhow::ensure!(
                existing != std::fs::canonicalize(&identity)?,
                "Diagnostic log must not overwrite the identity"
            );
        }
        crate::event_log::initialize(log, true)?;
        crate::experimental_log::install()?;
        Some(crate::event_log::Guard)
    } else {
        None
    };
    let path = directory.join("evoparseq-hosts.json");
    let book = Book::load(&path)?;
    let boot = move || {
        let (main, open) = window::open(window::Settings {
            size: iced::Size::new(desktop::WIDTH, desktop::HEIGHT),
            min_size: Some(iced::Size::new(1000., 460.)),
            resizable: true,
            decorations: false,
            transparent: true,
            exit_on_close_request: false,
            ..Default::default()
        });
        let app = App {
            edit: Editor::new(&book),
            book: book.clone(),
            public: public.clone(),
            identity: identity.clone(),
            path: path.clone(),
            main,
            overlay: None,
            flyout: None,
            expanded: false,
            stats: false,
            active: None,
            turn: Default::default(),
            quitting: false,
            starting: false,
            peer: None,
            overlay_handle: None,
            flyout_handle: None,
            bar_offset: (0, 0),
        };
        (app, open.map(Message::Opened))
    };
    iced::daemon(boot, App::update, view::view)
        .title(|_: &App, _| String::from("EvoParseq"))
        .subscription(App::subscription)
        .theme(|app: &App, _| match app.book.appearance {
            Appearance::Dark => Theme::Dark,
            Appearance::Light => Theme::Light,
        })
        .style(|app: &App, _| iced::theme::Style {
            background_color: iced::Color::TRANSPARENT,
            text_color: super::style::Palette::new(app.book.appearance).fg,
        })
        .default_font(iced::Font::with_name(crate::desktop::FONT_FAMILY))
        .antialiasing(true)
        .run()
        .map_err(Into::into)
}
impl App {
    #[cfg(test)]
    pub(super) fn path_for_test(&self) -> PathBuf {
        self.path.clone()
    }
    #[cfg(any(test, feature = "ui-preview"))]
    pub(super) fn fixture(directory: PathBuf, book: Book, main: window::Id) -> Self {
        Self {
            edit: Editor::new(&book),
            book,
            public: nostr::prelude::Keys::generate().public_key().to_hex(),
            identity: directory.join("unused.dpapi"),
            path: directory.join("isolated-hosts.json"),
            main,
            overlay: None,
            flyout: None,
            expanded: false,
            stats: false,
            active: None,
            turn: Default::default(),
            quitting: false,
            starting: false,
            peer: None,
            overlay_handle: None,
            flyout_handle: None,
            bar_offset: (0, 0),
        }
    }
    pub fn busy(&self) -> bool {
        self.starting || self.active.is_some()
    }
    pub fn is_active_host(&self, key: &str) -> bool {
        self.busy() && self.peer.as_deref() == Some(key)
    }
    pub fn panel(&self) -> Option<&evoparseq_host::control::Panel> {
        self.active.as_ref().map(|s| &*s.window.panel)
    }
    fn persist(&mut self, next: Book) -> Result<()> {
        next.save(&self.path)?;
        if next.network.invalidates_cache(&self.book.network) {
            self.turn.clear()
        }
        self.book = next;
        Ok(())
    }
    fn error(&mut self, error: impl ToString) {
        self.edit.error = Some(error.to_string());
    }
    fn native_material(&self, id: window::Id) -> Task<Message> {
        let dark = self.book.appearance == Appearance::Dark;
        let overlay = self.overlay == Some(id) || self.flyout == Some(id);
        window::run(id, move |w| {
            if let Ok(handle) = w.window_handle() {
                platform::material(handle.as_raw(), dark, overlay);
            }
        })
        .map(|_| Message::Ignore)
    }
    fn resize_overlay(&mut self) -> Task<Message> {
        if self.expanded || self.stats {
            if self.flyout.is_none() {
                let (w, h) = desktop::overlay_size(true);
                let (id, open) = window::open(window::Settings {
                    size: iced::Size::new(w, h),
                    decorations: false,
                    transparent: true,
                    resizable: false,
                    visible: false,
                    exit_on_close_request: false,
                    ..Default::default()
                });
                self.flyout = Some(id);
                return open.map(Message::Opened);
            }
        } else if let Some(id) = self.flyout.take() {
            self.flyout_handle = None;
            if let Some(active) = &self.active {
                platform::track(&active.window, self.overlay_handle, None, self.bar_offset);
            }
            return window::close(id);
        }
        Task::none()
    }
    fn disconnect(&mut self) {
        if let Some(s) = &self.active {
            s.window.request_stop()
        }
    }
    fn connect(&mut self) -> Result<Task<Message>> {
        anyhow::ensure!(!self.busy(), "A connection is already active");
        let host = self
            .book
            .hosts
            .get(self.edit.selected.context("Select a saved computer")?)
            .context("Computer is no longer available")?;
        let settings = evoparseq_host::config::Settings {
            identity: self.identity.clone(),
            peer: host.public_key.clone(),
            relays: None,
            video: self.book.video,
            route: self.book.network.route.mode().into(),
            permissions: Default::default(),
            slice_rows: 0,
        };
        settings.validate()?;
        self.book.network.validate()?;
        self.peer = Some(settings.peer.clone());
        self.starting = true;
        self.edit.error = None;
        let network = self.book.network.clone();
        let turn = self.turn.clone();
        Ok(Task::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    platform::Session::start(settings, network, turn)
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| format!("{e:#}")));
                Arc::new(std::sync::Mutex::new(Some(result)))
            },
            Message::Started,
        ))
    }
    fn tick(&mut self) -> Task<Message> {
        if let Some(active) = &mut self.active {
            if let Some(result) = active.finished() {
                self.active = None;
                self.peer = None;
                self.bar_offset = (0, 0);
                self.overlay_handle = None;
                self.flyout_handle = None;
                if let Err(e) = result {
                    self.error(e)
                }
                if self.quitting {
                    return iced::exit();
                }
                return Task::batch(
                    [self.overlay.take(), self.flyout.take()]
                        .into_iter()
                        .flatten()
                        .map(window::close),
                );
            }
        }
        let Some(active) = &self.active else {
            if self.quitting && !self.starting {
                return iced::exit();
            }
            return Task::none();
        };
        platform::track(
            &active.window,
            self.overlay_handle,
            self.flyout_handle,
            self.bar_offset,
        );
        Task::none()
    }
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Ignore => {}
            Message::Opened(id) => {
                let material = self.native_material(id);
                if self.overlay == Some(id) || self.flyout == Some(id) {
                    return Task::batch([
                        material,
                        window::run(id, |w| {
                            w.window_handle().ok().and_then(|h| match h.as_raw() {
                                raw_window_handle::RawWindowHandle::Win32(r) => {
                                    Some(r.hwnd.get() as usize)
                                }
                                _ => None,
                            })
                        })
                        .map(move |h| Message::OverlayHandle(id, h.unwrap_or(0))),
                    ]);
                }
                return material;
            }
            Message::OverlayHandle(id, handle) => {
                if self.flyout == Some(id) {
                    self.flyout_handle = Some(handle);
                } else if self.overlay == Some(id) {
                    self.overlay_handle = Some(handle);
                } else {
                    return Task::none();
                }
                return self.tick();
            }
            Message::Close(id) => {
                if self.overlay == Some(id) || self.flyout == Some(id) {
                    self.expanded = false;
                    self.stats = false;
                    return self.resize_overlay();
                }
                self.quitting = true;
                self.disconnect();
                if !self.busy() {
                    return iced::exit();
                }
            }
            Message::Moved(id) if self.overlay == Some(id) => {
                return window::run(id, |w| {
                    w.window_handle()
                        .ok()
                        .and_then(|h| platform::bounds(h.as_raw()))
                })
                .map(|a| a.map_or(Message::Ignore, Message::BarMoved));
            }
            Message::Moved(_) => {}
            Message::BarMoved(anchor) => {
                if let Some(active) = &self.active {
                    let target = active.window.overlay_tracking.lock().unwrap().target;
                    if target.is_some_and(|t| t.x == anchor.x && t.y == anchor.y) {
                        return Task::none();
                    }
                    if let Some(base) = platform::anchor(
                        &active.window,
                        false,
                        self.overlay_handle,
                        self.flyout_handle,
                    ) {
                        self.bar_offset = (anchor.x - base.x, anchor.y - base.y);
                    }
                    platform::track(
                        &active.window,
                        self.overlay_handle,
                        self.flyout_handle,
                        self.bar_offset,
                    );
                }
                return self.tick();
            }
            Message::Tick => return self.tick(),
            Message::Drag(id) => return window::drag(id),
            Message::Minimize => return window::minimize(self.main, true),
            Message::Maximize => return window::toggle_maximize(self.main),
            Message::Navigate(page) => {
                self.edit.page = page;
                self.edit.error = None
            }
            Message::Select(index) => self.edit.selected = Some(index),
            Message::Name(value) => self.edit.name = value,
            Message::Key(value) => self.edit.key = value,
            Message::Add => match self
                .edit
                .add(&self.book)
                .and_then(|next| self.persist(next))
            {
                Ok(()) => {
                    self.edit.selected = self.book.hosts.len().checked_sub(1);
                    self.edit.name.clear();
                    self.edit.key.clear();
                    self.edit.page = Page::Hosts;
                    self.edit.error = None
                }
                Err(e) => self.error(e),
            },
            Message::Remove => {
                if !self.busy() {
                    match self
                        .edit
                        .remove(&self.book)
                        .and_then(|next| self.persist(next))
                    {
                        Ok(()) => {
                            self.edit.selected = None;
                            self.edit.page = Page::Hosts;
                        }
                        Err(e) => self.error(e),
                    }
                }
            }
            Message::Save => {
                if !self.busy() {
                    let next = self.edit.settings(&self.book, |bytes| {
                        Ok(evoparseq_host::identity::protect_secret(bytes)?.to_vec())
                    });
                    match next.and_then(|next| self.persist(next)) {
                        Ok(()) => {
                            self.edit.network = network::Draft::new(&self.book.network);
                            self.edit.error = None
                        }
                        Err(e) => self.error(e),
                    }
                }
            }
            Message::Appearance(theme) => {
                let mut next = self.book.clone();
                next.appearance = theme;
                if let Err(e) = self.persist(next) {
                    self.error(e)
                } else {
                    let mut tasks = vec![self.native_material(self.main)];
                    if let Some(id) = self.overlay {
                        tasks.push(self.native_material(id))
                    }
                    if let Some(id) = self.flyout {
                        tasks.push(self.native_material(id))
                    }
                    return Task::batch(tasks);
                }
            }
            Message::Manage(index) => {
                if self.book.hosts.get(index).is_some() {
                    self.edit.selected = Some(index);
                    self.edit.page = Page::Details;
                    self.edit.error = None;
                } else {
                    self.error("Computer is no longer available");
                }
            }
            Message::CopyKey => return iced::clipboard::write(self.public.clone()),
            Message::CopyHost => {
                if let Some(h) = self.edit.selected.and_then(|i| self.book.hosts.get(i)) {
                    return iced::clipboard::write(h.public_key.clone());
                }
            }
            Message::ConnectTo(index) => {
                self.edit.selected = Some(index);
                return self.update(Message::Connect);
            }
            Message::Connect => match self.connect() {
                Ok(task) => return task,
                Err(e) => self.error(e),
            },
            Message::Started(result) => {
                self.starting = false;
                if let Some(result) = result.lock().unwrap().take() {
                    match result {
                        Ok(session) => {
                            if self.quitting {
                                session.window.request_stop()
                            }
                            self.active = Some(session);
                            self.expanded = false;
                            self.stats = false;
                            let (w, h) = desktop::overlay_size(false);
                            let (id, open) = window::open(window::Settings {
                                size: iced::Size::new(w, h),
                                decorations: false,
                                transparent: true,
                                resizable: false,
                                visible: false,
                                exit_on_close_request: false,
                                ..Default::default()
                            });
                            self.overlay = Some(id);
                            return open.map(Message::Opened);
                        }
                        Err(e) => {
                            self.peer = None;
                            self.error(e)
                        }
                    }
                }
            }
            Message::Expand => {
                self.expanded = !self.expanded;
                self.stats = false;
                return self.resize_overlay();
            }
            Message::Stats => {
                self.stats = !self.stats;
                self.expanded = false;
                return self.resize_overlay();
            }
            Message::Disconnect => self.disconnect(),
            Message::Fullscreen => {
                if let Some(s) = &self.active {
                    s.window.fullscreen()
                }
            }
            Message::Input(label) => {
                if let Some(p) = self.panel() {
                    let allowed = p
                        .stats
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|s| s.permissions[0]);
                    if allowed {
                        if let Some(mode) = desktop::INPUTS
                            .iter()
                            .position(|s| *s == label)
                            .and_then(crate::presentation::input_mode)
                        {
                            p.change(|s| {
                                s.release();
                                s.x = 0;
                                s.y = 0;
                                s.input = mode;
                            })
                        }
                    }
                }
            }
            Message::Audio(value) => {
                if let Some(p) = self.panel() {
                    if p.stats
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|s| s.permissions[1])
                    {
                        p.change(|s| s.audio = value)
                    }
                }
            }
            Message::Display(label) => {
                if let Some(p) = self.panel() {
                    if p.stats
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|s| s.permissions[2])
                    {
                        if let Some(mode) = desktop::DISPLAYS.iter().position(|s| *s == label) {
                            p.change(|s| s.display = mode as u8)
                        }
                    }
                }
            }
            Message::Route(label) => {
                if !self.busy() {
                    if let Some(i) = desktop::ROUTES.iter().position(|s| *s == label) {
                        self.edit.network.route = network::Route::from_index(i).unwrap()
                    }
                }
            }
            Message::Turn(value) => {
                if !self.busy() {
                    self.edit.network.enabled = value
                }
            }
            Message::KeyId(value) => {
                if !self.busy() {
                    self.edit.network.key_id = value
                }
            }
            Message::Token(value) => {
                if !self.busy() {
                    self.edit.network.token = value
                }
            }
            Message::Ttl(value) => {
                if !self.busy() {
                    self.edit.network.ttl = value
                }
            }
            Message::Cache(value) => {
                if !self.busy() {
                    self.edit.network.cache = value
                }
            }
            Message::Forget(value) => {
                if !self.busy() {
                    self.edit.network.forget = value
                }
            }
            Message::ToggleOverlay => {
                if let Some(active) = &self.active {
                    active.window.toggle_overlay();
                }
            }
            Message::Resolution(value) => {
                if !self.busy() {
                    if let Err(e) = self.edit.video.select_resolution(&value) {
                        self.error(e)
                    }
                }
            }
            Message::Fps(value) => {
                if !self.busy() {
                    self.edit.video.fps = value
                }
            }
            Message::Bitrate(value) => {
                if !self.busy() {
                    self.edit.video.bitrate = value
                }
            }
        }
        Task::none()
    }
    pub(super) fn subscription(&self) -> Subscription<Message> {
        let windows = window::close_requests().map(Message::Close);
        if self.busy() || self.quitting {
            Subscription::batch([
                windows,
                window::events().filter_map(|(id, event)| match event {
                    window::Event::Moved(_) => Some(Message::Moved(id)),
                    _ => None,
                }),
                iced::time::every(Duration::from_millis(100)).map(|_| Message::Tick),
            ])
        } else {
            windows
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "evo-iced-controller-{}",
            evoparseq_host::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let app = App::fixture(dir.clone(), Book::default(), window::Id::unique());
        (app, dir)
    }
    #[test]
    fn settings_events_persist_theme_and_keep_tokens_out_of_debug() {
        let (mut app, dir) = fixture();
        for msg in [
            Message::Ignore,
            Message::Navigate(Page::Settings),
            Message::Route("invalid".into()),
            Message::Route(crate::desktop::ROUTES[3].into()),
            Message::Turn(true),
            Message::KeyId("fixture".into()),
            Message::Token(Zeroizing::new("isolated-secret".into())),
            Message::Ttl("120".into()),
            Message::Cache(false),
            Message::Forget(true),
        ] {
            let _ = app.update(msg);
        }
        assert_eq!(
            format!(
                "{:?}",
                Message::Token(Zeroizing::new("must-not-log".into()))
            ),
            "EvoParseq UI event"
        );
        assert!(app.edit.network.enabled);
        assert!(!app.edit.network.cache);
        assert!(app.edit.network.forget);
        let _ = app.update(Message::Turn(false));
        let _ = app.update(Message::Route(crate::desktop::ROUTES[0].into()));
        let _ = app.update(Message::Token(Zeroizing::new(String::new())));
        let _ = app.update(Message::Save);
        assert!(app.edit.error.is_none());
        for theme in Appearance::ALL {
            let _ = app.update(Message::Appearance(theme));
            assert_eq!(Book::load(&app.path).unwrap().appearance, theme);
        }
        app.path = dir.join("absent").join("book.json");
        let previous = app.book.appearance;
        let _ = app.update(Message::Appearance(Appearance::Light));
        assert_eq!(app.book.appearance, previous);
        assert!(app.edit.error.is_some());
        let _ = app.update(Message::Connect);
        assert!(app.edit.error.is_some());
        let _ = app.update(Message::Started(Arc::new(std::sync::Mutex::new(Some(
            Err("fixture failure".into()),
        )))));
        assert_eq!(app.edit.error.as_deref(), Some("fixture failure"));
        let _ = app.update(Message::Tick);
        let _ = app.update(Message::Close(app.main));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn live_controls_require_host_permission_and_release_before_changing_mode() {
        let (mut app, dir) = fixture();
        let window = super::super::video_window::Window::create_native().unwrap();
        let handle = window.clone();
        let session = platform::Session::fixture(window);
        let result = Arc::new(std::sync::Mutex::new(Some(Ok(session))));
        let _ = app.update(Message::Started(result));
        assert!(app.busy());
        let _ = app.update(Message::OverlayHandle(window::Id::unique(), 999));
        assert_ne!(app.overlay_handle, Some(999));
        app.peer = Some("fixture".into());
        assert!(app.is_active_host("fixture"));
        assert!(!app.is_active_host("other"));
        let _ = app.update(Message::Input("Windows absolute".into()));
        let _ = app.update(Message::Audio(true));
        let _ = app.update(Message::Display("Virtual 720p".into()));
        assert_eq!(handle.panel.state(), Default::default());
        *handle.panel.stats.lock().unwrap() = Some(evoparseq_host::control::Stats {
            permissions: [true; 3],
            ..Default::default()
        });
        handle.panel.change(|s| {
            s.key(30, true);
            s.buttons = 1;
        });
        let _ = app.update(Message::Input("Windows absolute".into()));
        assert_eq!(handle.panel.state().input, 3);
        assert_eq!(handle.panel.state().keys, [0; 32]);
        assert_eq!(handle.panel.state().buttons, 0);
        let _ = app.update(Message::Input("bad".into()));
        let _ = app.update(Message::Audio(true));
        assert!(handle.panel.state().audio);
        let _ = app.update(Message::Display("Virtual 720p".into()));
        assert_eq!(handle.panel.state().display, 1);
        let _ = app.update(Message::Display("bad".into()));
        let bar = platform::anchor(&handle, false, None, None).unwrap();
        let _ = app.update(Message::BarMoved(platform::Anchor {
            x: 125,
            y: 110,
            ..bar
        }));
        assert_eq!(app.bar_offset, (125 - bar.x, 110 - bar.y));
        let saved = app.bar_offset;
        let target = platform::Anchor {
            x: 150,
            y: 160,
            ..bar
        };
        handle.overlay_tracking.lock().unwrap().target = Some(target);
        let _ = app.update(Message::BarMoved(target));
        assert_eq!(app.bar_offset, saved);
        let _ = app.update(Message::ToggleOverlay);
        assert!(handle
            .overlay_hidden
            .load(std::sync::atomic::Ordering::Acquire));
        let _ = app.update(Message::ToggleOverlay);
        assert!(!handle
            .overlay_hidden
            .load(std::sync::atomic::Ordering::Acquire));
        let overlay = app.overlay.unwrap();
        let flyout = window::Id::unique();
        app.flyout = Some(flyout);
        for theme in Appearance::ALL {
            app.book.appearance = theme;
            for stats in [false, true] {
                app.expanded = !stats;
                app.stats = stats;
                let _ = super::super::view::view(&app, overlay);
                let _ = super::super::view::view(&app, flyout);
                let _ = super::super::view::overlay_preview(&app);
            }
        }
        app.edit.page = Page::Settings;
        let _ = super::super::view::view(&app, app.main);
        let saved_route = app.edit.network.route;
        let _ = app.update(Message::Route(desktop::ROUTES[3].into()));
        assert_eq!(app.edit.network.route.index(), saved_route.index());
        let before = app.edit.video.fps.clone();
        let _ = app.update(Message::Fps("240".into()));
        assert_eq!(before, app.edit.video.fps);
        for m in [
            Message::Opened(overlay),
            Message::OverlayHandle(overlay, 0),
            Message::Expand,
            Message::Stats,
            Message::Fullscreen,
            Message::Disconnect,
            Message::Close(overlay),
        ] {
            let _ = app.update(m);
        }
        assert!(handle.closing.load(std::sync::atomic::Ordering::Acquire));
        let _ = app.update(Message::Close(app.main));
        *app.active.as_ref().unwrap().result.lock().unwrap() = Some(Err("fixture ended".into()));
        let _ = app.update(Message::Tick);
        assert!(app.active.is_none());
        handle.close();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
