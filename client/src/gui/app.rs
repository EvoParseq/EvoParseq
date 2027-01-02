use super::{platform, view};
#[cfg(target_os = "linux")]
use crate::identity;
use crate::{
    desktop::{self, Appearance, Editor, Page},
    model::{Book, Options},
    network,
};
use anyhow::{Context, Result};
#[cfg(windows)]
use evoparseq_core::identity;
use iced::{window, Subscription, Task, Theme};
use std::{path::PathBuf, sync::Arc, time::Duration};
use zeroize::Zeroizing;
async fn export_client_logs(source: PathBuf) -> String {
    match export_snapshot(source, platform::log_destination).await {
        Ok(Some(path)) => format!("Logs saved to {}", path.display()),
        Ok(None) => "Download cancelled.".into(),
        Err(e) => format!("Could not download logs. {e}"),
    }
}

async fn export_snapshot(
    source: PathBuf,
    destination: impl AsyncFnOnce(&str) -> Result<Option<PathBuf>>,
) -> Result<Option<PathBuf>> {
    let bytes = tokio::task::spawn_blocking(move || crate::log_export::snapshot(&source)).await??;
    anyhow::ensure!(
        !bytes.is_empty(),
        "No diagnostic records yet. Enable logging and start a session."
    );
    let name = format!(
        "EvoParseq-client-{}.jsonl",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
    );
    let Some(path) = destination(&name).await? else {
        return Ok(None);
    };
    let dest = path.clone();
    tokio::task::spawn_blocking(move || crate::log_export::save(&dest, &bytes)).await??;
    Ok(Some(path))
}

pub struct App {
    #[cfg(any(windows, target_os = "linux"))]
    pub scan_support: network::ScanSupport,
    pub updates: evoparseq_core::updates::State,
    pub book: Book,
    pub edit: Editor,
    monitor_poll: Option<std::time::Instant>,
    pub live_video: desktop::VideoDraft,
    pub live_slice_rows: u32,
    pub public: String,
    pub pairing_qr: Option<evoparseq_core::pairing_qr::PairingQr>,
    pub log_path: PathBuf,
    pub exporting: bool,
    pub export_status: String,
    logging_initialized: bool,
    identity: PathBuf,
    path: PathBuf,
    pub main: window::Id,
    pub overlay: Option<window::Id>,
    #[cfg(target_os = "linux")]
    compact: bool,
    #[cfg(target_os = "linux")]
    pub layout: crate::stream_layout::Layout,
    #[cfg(target_os = "linux")]
    dragging: bool,
    pub flyout: Option<window::Id>,
    pub expanded: bool,
    pub stats: bool,
    pub engines: [bool; 2],
    pub active: Option<platform::Session>,
    turn: network::Service,
    quitting: bool,
    starting: bool,
    peer: Option<String>,
    overlay_handle: Option<usize>,
    flyout_handle: Option<usize>,
    size_changed: Option<std::time::Instant>,
    learned_gpus: bool,
    pub presence: Vec<evoparseq_core::presence::Entry>,
    monitor_enabled: bool,
    #[cfg(windows)]
    rate_sampler: crate::video_rates::RateSampler,
    pub throughput: Option<crate::video_output::Throughput>,
}
#[derive(Clone)]
pub enum Message {
    #[cfg(any(windows, test))]
    Ignore,
    CheckUpdates(bool),
    UpdatesChecked(Result<evoparseq_core::updates::Outcome, String>),
    DismissUpdate,
    OpenUpdate(bool),
    DownloadLogs,
    LogsSaved(String),
    Logging(bool),
    Presence(Vec<evoparseq_core::presence::Entry>),
    Opened(window::Id),
    Close(window::Id),
    Tick,
    #[cfg(target_os = "linux")]
    AnimateStartup,
    Drag(window::Id),
    Minimize(window::Id),
    Maximize(window::Id),
    #[cfg(target_os = "linux")]
    Resize(window::Id, window::Direction),
    #[cfg(target_os = "linux")]
    StreamScale(window::Id, f32),
    #[cfg(target_os = "linux")]
    MoveWindow(window::Id),

    #[cfg(target_os = "linux")]
    OverlayMotion(window::Id, Option<iced::Point>),
    Navigate(Page),
    Select(usize),
    Add,
    Remove,
    Name(String),
    Key(String),
    Save,
    Appearance(Appearance),
    CopyKey,
    ToggleQr,
    CopyHost,
    Connect,
    ConnectTo(usize),
    Started(Arc<std::sync::Mutex<Option<Result<platform::Session, String>>>>),
    Expand,
    Stats,
    Engines(crate::presentation::Side),
    Disconnect,
    Fullscreen,
    Input(String),
    Audio(bool),
    Display(String),
    Route(String),
    Tailcat(bool),
    PortMapping(bool),
    #[cfg(any(windows, target_os = "linux"))]
    ScanSupport(network::ScanSupport),
    #[cfg(any(windows, target_os = "linux"))]
    PauseBgscan(bool),
    Turn(bool),
    KeyId(String),
    Token(Zeroizing<String>),
    Ttl(String),
    Cache(bool),
    Forget(bool),
    Resolution(usize, String),
    ToggleOverlay,
    Fps(String),
    Bitrate(String),
    OverlayHandle(window::Id, usize),
    Manage(usize),
    Resized(window::Id, iced::Size),
    RememberSize(Option<desktop::WindowSize>),
    Encoder(desktop::GpuChoice),
    Decoder(desktop::GpuChoice),
    EditDisplay(usize),
    LiveDisplay(usize),
    MonitorPixels(window::Id, usize, (u32, u32)),
    LiveResolution(usize, String),
    Volume(u8),
    Mute(bool),
    FixedFps(bool),
    LiveFps(String),
    LiveBitrate(String),
    SliceRows(String),
    LiveSliceRows(String),
    DefaultInput(String),
    DefaultCapture(crate::session_controls::Capture),
    Capture(crate::session_controls::Capture),
    DefaultOverlayHidden(bool),
    DefaultDisplay(String),
    DefaultAudio(bool),
    Hdr(bool),
    TenBit(bool),
    ZeroCopy(bool),
    Vrr(bool),
    FullChroma(bool),
    VideoCodec(String),
    DefaultCodec(String),
    AudioCodec(String),
}
impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EvoParseq UI event")
    }
}
#[cfg(target_os = "linux")]
fn stream_settings() -> window::Settings {
    window::Settings {
        size: crate::stream_layout::Layout::default().size,
        min_size: Some(iced::Size::new(
            desktop::OVERLAY_WIDTH + 12.,
            desktop::CAPTION_HEIGHT + desktop::OVERLAY_COLLAPSED + desktop::OVERLAY_EXPANDED + 24.,
        )),
        transparent: true,
        decorations: false,
        resizable: true,
        exit_on_close_request: false,
        ..Default::default()
    }
}
#[cfg(windows)]
fn overlay_settings(w: f32, h: f32) -> window::Settings {
    let mut settings = window::Settings {
        size: iced::Size::new(w, h),
        decorations: false,
        transparent: true,
        resizable: false,
        visible: false,
        exit_on_close_request: false,
        ..Default::default()
    };
    #[cfg(windows)]
    {
        settings.platform_specific.skip_taskbar = true;
    }
    settings
}
pub fn run() -> Result<()> {
    platform::configure_renderer();
    let options = Options::parse(std::env::args_os().skip(1))?;
    #[cfg(windows)]
    let directory =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?)
            .join("EvoParseq");
    #[cfg(target_os = "linux")]
    let directory = platform::data_directory()?;
    std::fs::create_dir_all(&directory)?;
    let identity = options.identity.unwrap_or_else(|| {
        directory.join(if cfg!(windows) {
            "client-identity-p384.dpapi"
        } else {
            "client-identity-p384.portal"
        })
    });
    match std::fs::metadata(&identity) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            identity::create(&identity)?;
        }
        Err(e) => return Err(e.into()),
    };
    let public = identity::public_pairing_key(&identity)?;
    let path = directory.join("evoparseq-hosts.json");
    let book = Book::load(&path)?;
    #[cfg(target_os = "linux")]
    let book = {
        let mut loaded = book;
        platform::normalize_video(&mut loaded.video);
        loaded
    };
    let enable_logging = options.log.is_some() || book.logging;
    let log_path = options
        .log
        .unwrap_or_else(|| directory.join("client-connection.jsonl"));
    if let Ok(existing) = std::fs::canonicalize(&log_path) {
        anyhow::ensure!(
            existing != std::fs::canonicalize(&identity)?,
            "Diagnostic log must not overwrite the identity"
        );
    }
    crate::logging::install()?;
    let mut logging_initialized = false;
    crate::logging::configure(&log_path, enable_logging, &mut logging_initialized)?;
    let _guard = crate::event_log::Guard;
    #[cfg(target_os = "linux")]
    crate::bgscan::recover_pending();
    let boot = move || {
        let (main, open) = window::open(window::Settings {
            size: iced::Size::new(book.window_size.width, book.window_size.height),
            min_size: Some(iced::Size::new(1000., 460.)),
            resizable: true,
            decorations: false,
            transparent: cfg!(target_os = "linux"),
            exit_on_close_request: false,
            ..Default::default()
        });
        let app = App {
            #[cfg(any(windows, target_os = "linux"))]
            scan_support: Default::default(),
            updates: Default::default(),
            edit: Editor::new(&book),
            monitor_poll: None,
            live_video: desktop::VideoDraft::new(&book),
            live_slice_rows: book.slice_rows,
            book: book.clone(),
            pairing_qr: None,
            public: public.clone(),
            log_path: log_path.clone(),
            exporting: false,
            export_status: String::new(),
            logging_initialized,
            identity: identity.clone(),
            path: path.clone(),
            main,
            overlay: None,
            #[cfg(target_os = "linux")]
            compact: false,
            #[cfg(target_os = "linux")]
            layout: Default::default(),
            #[cfg(target_os = "linux")]
            dragging: false,
            flyout: None,
            expanded: false,
            stats: false,
            engines: [false; 2],
            active: None,
            #[cfg(windows)]
            turn: Default::default(),
            #[cfg(target_os = "linux")]
            turn: network::Service::with_storage(identity::token),
            quitting: false,
            starting: false,
            peer: None,
            overlay_handle: None,
            flyout_handle: None,
            size_changed: None,
            learned_gpus: false,
            presence: Vec::new(),
            #[cfg(windows)]
            rate_sampler: Default::default(),
            throughput: None,
            monitor_enabled: true,
        };
        (
            app,
            Task::batch([
                open.map(Message::Opened),
                Task::done(Message::CheckUpdates(true)),
            ]),
        )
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
fn presence_stream(
    data: &(PathBuf, Vec<String>),
) -> impl iced::futures::Stream<Item = Message> + use<> {
    let (path, keys) = data.clone();
    iced::stream::channel(1, async move |mut output| {
        let peers = keys
            .iter()
            .filter_map(|key| evoparseq_core::secure::Peer::parse(key).ok())
            .collect::<Vec<_>>();
        loop {
            if let Ok(identity) = identity::load_secure(&path) {
                let result =
                    evoparseq_core::presence::monitor(identity, peers.clone(), |entries| {
                        output.try_send(Message::Presence(entries)).is_ok()
                    })
                    .await;
                if result.is_err() {
                    let _ = output.try_send(Message::Presence(Vec::new()));
                }
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    })
}
impl App {
    #[cfg(all(test, windows))]
    pub(super) fn path_for_test(&self) -> PathBuf {
        self.path.clone()
    }
    #[cfg(any(test, all(windows, feature = "ui-preview")))]
    pub(super) fn fixture(directory: PathBuf, book: Book, main: window::Id) -> Self {
        Self {
            #[cfg(any(windows, target_os = "linux"))]
            scan_support: Default::default(),
            updates: Default::default(),
            edit: Editor::new(&book),
            monitor_poll: None,
            live_video: desktop::VideoDraft::new(&book),
            live_slice_rows: book.slice_rows,
            book,
            pairing_qr: None,
            public: evoparseq_core::secure::Identity::generate()
                .public
                .to_string(),
            identity: directory.join("unused.dpapi"),
            log_path: directory.join("connection.jsonl"),
            exporting: false,
            export_status: String::new(),
            logging_initialized: false,
            path: directory.join("isolated-hosts.json"),
            main,
            overlay: None,
            #[cfg(target_os = "linux")]
            compact: false,
            #[cfg(target_os = "linux")]
            layout: Default::default(),
            #[cfg(target_os = "linux")]
            dragging: false,
            flyout: None,
            expanded: false,
            stats: false,
            engines: [false; 2],
            active: None,
            turn: Default::default(),
            quitting: false,
            starting: false,
            peer: None,
            overlay_handle: None,
            flyout_handle: None,
            size_changed: None,
            learned_gpus: false,
            presence: Vec::new(),
            #[cfg(windows)]
            rate_sampler: Default::default(),
            throughput: None,
            monitor_enabled: false,
        }
    }
    pub fn busy(&self) -> bool {
        self.starting || self.active.is_some()
    }
    pub fn is_active_host(&self, key: &str) -> bool {
        self.busy() && self.peer.as_deref() == Some(key)
    }
    pub fn panel(&self) -> Option<&evoparseq_core::control::Panel> {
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
        self.edit.settings_saved = false;
        self.edit.error = Some(error.to_string());
    }
    #[cfg(windows)]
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
    #[cfg(target_os = "linux")]
    fn native_material(&self, _: window::Id) -> Task<Message> {
        Task::none()
    }
    #[cfg(target_os = "linux")]
    fn resize_overlay(&mut self) -> Task<Message> {
        use std::sync::atomic::Ordering;
        let (Some(active), Some(id)) = (&self.active, self.overlay) else {
            return Task::none();
        };
        let w = &active.window;
        let hidden = w.controls().overlay_hidden;
        self.compact = w.overlay_collapsed.load(Ordering::Acquire);
        if hidden || self.compact {
            self.stats = false;
            self.expanded = false;
        }
        if hidden {
            self.dragging = false;
        }
        let fullscreen = w.fullscreen_requested.load(Ordering::Acquire);
        let change = fullscreen != self.layout.fullscreen;
        self.layout.fullscreen = fullscreen;
        self.layout
            .arrange(hidden, self.compact, self.expanded || self.stats);
        let mut current = w.layout.lock().unwrap();
        if *current != self.layout {
            *current = self.layout;
            w.wake.notify_one();
        }
        if change {
            window::set_mode(
                id,
                if fullscreen {
                    window::Mode::Fullscreen
                } else {
                    window::Mode::Windowed
                },
            )
        } else {
            Task::none()
        }
    }
    #[cfg(windows)]
    fn resize_overlay(&mut self) -> Task<Message> {
        if self.expanded || self.stats {
            if self.flyout.is_none() {
                let (w, h) = desktop::overlay_size(true);
                let (id, open) = window::open(overlay_settings(w, h));
                self.flyout = Some(id);
                return open.map(Message::Opened);
            }
        } else if let Some(id) = self.flyout.take() {
            self.flyout_handle = None;
            #[cfg(windows)]
            if let Some(active) = &self.active {
                platform::track(&active.window, self.overlay_handle, None);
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
        let settings = evoparseq_core::config::Settings {
            defaults: self.book.defaults,
            encoder: host.encoder.clone(),
            identity: self.identity.clone(),
            peer: host.public_key.clone(),
            peers: Vec::new(),
            relays: None,
            video: self.book.video,
            route: self.book.network.route.mode().into(),
            permissions: Default::default(),
            slice_rows: self.book.slice_rows,
        };
        settings.validate()?;
        anyhow::ensure!(
            !self.book.zero_copy
                || desktop::VideoDraft::from_video(settings.video).direct_surface_candidate(),
            crate::presentation::ZERO_COPY_UNAVAILABLE
        );
        if settings.video.evohevc {
            anyhow::ensure!(
                settings
                    .encoder
                    .as_ref()
                    .is_none_or(|gpu| gpu.vendor_id == 0x10de),
                "Select an NVIDIA host GPU for EvoHEVC."
            );
            anyhow::ensure!(
                self.book
                    .decoder
                    .as_ref()
                    .is_none_or(|gpu| desktop::compute_decoder(gpu.vendor_id).is_some()),
                "Select Automatic, Intel or AMD as the decoder GPU for EvoHEVC."
            );
        }
        self.book.network.validate()?;
        self.peer = Some(settings.peer.clone());
        self.starting = true;
        #[cfg(windows)]
        {
            self.rate_sampler = Default::default();
        }
        self.throughput = None;
        self.edit.error = None;
        let zero_copy = self.book.zero_copy;
        let vrr = self.book.vrr;
        let decoder = self.book.decoder.clone();
        let network = self.book.network.clone();
        let turn = self.turn.clone();
        Ok(Task::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    platform::Session::start(settings, network, turn, decoder, zero_copy, vrr)
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| format!("{e:#}")));
                Arc::new(std::sync::Mutex::new(Some(result)))
            },
            Message::Started,
        ))
    }
    #[cfg(target_os = "linux")]
    pub(super) fn secondary(&self, id: window::Id) -> Option<&Arc<platform::Window>> {
        self.active.as_ref()?.secondary(id)
    }
    fn monitor_tasks(&mut self) -> Task<Message> {
        let (Some(active), Some(root)) = (&self.active, self.overlay) else {
            return Task::none();
        };
        let count = active.window.panel.active_display_count();
        if !(0..count).any(|i| self.live_video.follows(i))
            || self
                .monitor_poll
                .is_some_and(|t| t.elapsed() < Duration::from_millis(750))
        {
            return Task::none();
        }
        self.monitor_poll = Some(std::time::Instant::now());
        Task::batch((0..count).filter(|&i| self.live_video.follows(i)).map(|i| {
            #[cfg(windows)]
            {
                active
                    .window
                    .monitor_pixels(i)
                    .map_or_else(Task::none, |size| {
                        Task::done(Message::MonitorPixels(root, i, size))
                    })
            }
            #[cfg(target_os = "linux")]
            {
                let Some(id) = std::iter::once(root).chain(active.ids()).nth(i) else {
                    return Task::none();
                };
                window::monitor_size(id).then(move |size| {
                    let Some(size) = size else {
                        return Task::none();
                    };
                    window::scale_factor(id).map(move |scale| {
                        Message::MonitorPixels(
                            id,
                            i,
                            (
                                (size.width * scale).round() as u32,
                                (size.height * scale).round() as u32,
                            ),
                        )
                    })
                })
            }
        }))
    }
    fn tick(&mut self) -> Task<Message> {
        let monitor_tasks = self.monitor_tasks();
        if self
            .size_changed
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(500))
        {
            self.save_size();
        }
        if let Some(active) = &mut self.active {
            #[cfg(target_os = "linux")]
            active
                .load
                .sample(std::time::Instant::now(), &active.window.panel.client_load);
            if active.window.panel.take_capture_revocation() {
                let mut controls = active.window.controls();
                controls.capture = crate::session_controls::Capture::None;
                active.window.set_controls(controls);
            }
            self.live_video
                .reconcile(&mut self.live_slice_rows, &active.window.panel);
            if let Some(report) = active.window.video_report.lock().unwrap().as_ref() {
                #[cfg(target_os = "linux")]
                {
                    self.throughput = report.throughput;
                }
                #[cfg(windows)]
                if let Some(rate) = self.rate_sampler.sample(std::time::Instant::now(), report) {
                    self.throughput = Some(rate);
                }
            }
            if !self.learned_gpus {
                let gpus = active.window.panel.gpus.lock().unwrap().clone();
                if let Some(gpus) = gpus {
                    self.learned_gpus = true;
                    if let Some(i) = self
                        .book
                        .hosts
                        .iter()
                        .position(|h| self.peer.as_deref() == Some(&h.public_key))
                    {
                        let gpus: Vec<_> = gpus.into_iter().take(16).collect();
                        if self.book.hosts[i].gpus != gpus {
                            let mut next = self.book.clone();
                            next.hosts[i].gpus = gpus;
                            // The list is public host metadata, not a local-GPU guess.
                            if let Err(error) = next.save(&self.path) {
                                self.edit.error = Some(error.to_string());
                            } else {
                                self.book = next;
                            }
                        }
                    }
                }
            }
            if let Some(result) = active.finished() {
                #[cfg(target_os = "linux")]
                let children = Task::batch(active.ids().map(window::close));
                self.active = None;
                #[cfg(target_os = "linux")]
                {
                    self.dragging = false;
                }
                self.peer = None;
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
                        .map(window::close)
                        .chain([
                            #[cfg(target_os = "linux")]
                            children,
                        ]),
                );
            }
        }
        let Some(_active) = &self.active else {
            if self.quitting && !self.starting {
                return iced::exit();
            }
            return Task::none();
        };
        let regions = if self.stats {
            super::regions::refresh(&_active.window.panel)
        } else {
            Task::none()
        };
        #[cfg(target_os = "linux")]
        {
            let session = self.active.as_mut().unwrap();
            let mut opening = Vec::new();
            let mut closing = Vec::new();
            if let Err(e) = session.reconcile(
                || {
                    let (id, task) = window::open(stream_settings());
                    opening.push(task.map(Message::Opened));
                    id
                },
                |id| closing.push(window::close(id)),
            ) {
                self.error(e);
            }
            return Task::batch(opening.into_iter().chain(closing).chain([
                self.resize_overlay(),
                regions,
                monitor_tasks,
            ]));
        }
        #[cfg(windows)]
        {
            platform::track(&_active.window, self.overlay_handle, self.flyout_handle);
            Task::batch([regions, monitor_tasks])
        }
    }
    pub fn update(&mut self, message: Message) -> Task<Message> {
        if matches!(
            &message,
            Message::Route(_)
                | Message::Tailcat(_)
                | Message::PortMapping(_)
                | Message::Turn(_)
                | Message::KeyId(_)
                | Message::Token(_)
                | Message::Ttl(_)
                | Message::Cache(_)
                | Message::Forget(_)
                | Message::Resolution(_, _)
                | Message::Fps(_)
                | Message::Bitrate(_)
                | Message::SliceRows(_)
                | Message::DefaultCapture(_)
                | Message::DefaultOverlayHidden(_)
                | Message::DefaultInput(_)
                | Message::DefaultDisplay(_)
                | Message::DefaultAudio(_)
                | Message::Hdr(_)
                | Message::TenBit(_)
                | Message::ZeroCopy(_)
                | Message::Vrr(_)
                | Message::FullChroma(_)
                | Message::VideoCodec(_)
                | Message::DefaultCodec(_)
        ) {
            self.edit.settings_saved = false;
        }
        match message {
            Message::DefaultCapture(value) => self.edit.controls.capture = value,
            Message::DefaultOverlayHidden(value) => self.edit.controls.overlay_hidden = value,
            Message::Capture(value) => {
                if let Some(active) = self.active.as_ref().filter(|a| {
                    a.window
                        .panel
                        .stats
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|s| s.permissions[0])
                }) {
                    let mut controls = active.window.controls();
                    controls.capture = value;
                    active.window.set_controls(controls);
                }
            }
            Message::TenBit(on) => self.edit.video.ten_bit = on,
            Message::Hdr(on) => self.edit.video.hdr = on,
            Message::ZeroCopy(on) => self.edit.zero_copy = on,
            Message::Vrr(on) => self.edit.vrr = on,
            Message::FullChroma(on) => self.edit.video.full_chroma = on,
            Message::VideoCodec(value) => self.edit.video.select_codec(&value),
            Message::DefaultCodec(value) => {
                if let Some(i) = evoparseq_core::audio::Codec::LABELS
                    .iter()
                    .position(|v| *v == value)
                {
                    self.edit.defaults.codec =
                        evoparseq_core::audio::Codec::from_id(i as u8).unwrap();
                }
            }
            Message::AudioCodec(value) => {
                if let Some(panel) = self.panel() {
                    if panel
                        .stats
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|s| s.permissions[1])
                    {
                        if let Some(i) = evoparseq_core::audio::Codec::LABELS
                            .iter()
                            .position(|v| *v == value)
                        {
                            panel.change(|s| {
                                s.codec = evoparseq_core::audio::Codec::from_id(i as u8).unwrap()
                            });
                            panel.playout.lock().unwrap().clear();
                        }
                    }
                }
            }
            Message::DefaultInput(value) => {
                if let Some(mode) = desktop::INPUTS
                    .iter()
                    .position(|v| *v == value)
                    .and_then(crate::presentation::input_mode)
                {
                    self.edit.defaults.input = mode;
                }
            }
            Message::DefaultDisplay(value) => {
                if let Some(mode) = desktop::DISPLAYS.iter().position(|v| *v == value) {
                    self.edit.defaults.display = desktop::display_mode(mode).unwrap();
                }
            }
            Message::DefaultAudio(value) => self.edit.defaults.audio = value,
            Message::Presence(entries) => {
                self.presence = entries
                    .into_iter()
                    .filter(|entry| self.book.hosts.iter().any(|h| h.public_key == entry.key))
                    .collect();
            }
            Message::DownloadLogs if !self.exporting => {
                self.exporting = true;
                self.export_status.clear();
                return Task::perform(
                    export_client_logs(self.log_path.clone()),
                    Message::LogsSaved,
                );
            }
            Message::DownloadLogs => {}
            Message::LogsSaved(status) => {
                self.exporting = false;
                self.export_status = status;
            }
            Message::Logging(enabled) => {
                let was_enabled = crate::event_log::enabled();
                let mut next = self.book.clone();
                next.logging = enabled;
                if let Err(error) = crate::logging::configure(
                    &self.log_path,
                    enabled,
                    &mut self.logging_initialized,
                )
                .and_then(|_| self.persist(next))
                {
                    let _ = crate::logging::configure(
                        &self.log_path,
                        was_enabled,
                        &mut self.logging_initialized,
                    );
                    self.error(error);
                }
            }
            Message::EditDisplay(i) => self.edit.video.selected_display = i.min(2),
            Message::LiveDisplay(i) => self.live_video.selected_display = i.min(2),
            Message::MonitorPixels(id, i, size) => {
                let Some(active) = self.active.as_ref() else {
                    return Task::none();
                };
                #[cfg(windows)]
                let current = self.overlay;
                #[cfg(target_os = "linux")]
                let current = self.overlay.into_iter().chain(active.ids()).nth(i);
                if current == Some(id) && i < active.window.panel.active_display_count() {
                    self.live_video.observe_monitor(
                        i,
                        size,
                        &active.window.panel,
                        self.live_slice_rows,
                    );
                }
            }
            Message::LiveResolution(index, value) => {
                if index != 0
                    && !self.panel().is_some_and(|p| {
                        index < p.active_display_count()
                            && p.stats
                                .lock()
                                .unwrap()
                                .as_ref()
                                .is_some_and(|s| s.companion_sizes.is_some())
                    })
                {
                    return Task::none();
                }
                self.monitor_poll = None;
                if let Err(error) = self
                    .live_video
                    .select_size(index, &value)
                    .and_then(|_| self.apply_video())
                {
                    self.error(error);
                }
            }
            Message::Volume(value) => {
                if let Some(panel) = self.panel() {
                    panel.local_audio.set_level(value);
                }
            }
            Message::Mute(muted) => {
                if let Some(panel) = self.panel() {
                    panel.local_audio.mute(muted);
                }
            }
            Message::FixedFps(enabled) => {
                if let Some(panel) = self.panel() {
                    panel.set_fixed_fps(enabled);
                }
            }
            Message::LiveFps(value) => {
                self.live_video.fps = value;
                if let Err(error) = self.apply_video() {
                    self.error(error);
                }
            }
            Message::LiveBitrate(value) => {
                self.live_video.bitrate = value;
                if let Err(error) = self.apply_video() {
                    self.error(error);
                }
            }
            Message::LiveSliceRows(value) => {
                if let Ok(rows) = value.parse() {
                    self.live_slice_rows = rows;
                    if let Err(error) = self.apply_video() {
                        self.error(error);
                    }
                }
            }
            Message::SliceRows(value) => {
                if let Ok(rows) = value.parse::<u32>() {
                    if rows <= self.edit.video.video().map_or(0, |v| v.height.div_ceil(16)) {
                        self.edit.slice_rows = rows;
                    }
                }
            }
            Message::Decoder(choice) => {
                if !self.busy()
                    && choice
                        .0
                        .as_ref()
                        .is_none_or(|gpu| self.edit.local_gpus.contains(gpu))
                {
                    self.edit.decoder = choice.0;
                    self.edit.settings_saved = false;
                }
            }
            Message::Encoder(label) => {
                if let Some(i) = self.edit.selected.filter(|i| *i < self.book.hosts.len()) {
                    let encoder = match label.0 {
                        None => Some(None),
                        Some(g) => self.book.hosts[i]
                            .gpus
                            .iter()
                            .find(|item| **item == g)
                            .cloned()
                            .map(Some),
                    };
                    if let Some(encoder) = encoder {
                        let mut next = self.book.clone();
                        next.hosts[i].encoder = encoder;
                        if let Err(error) = self.persist(next) {
                            self.error(error);
                        }
                    }
                }
            }
            Message::Resized(id, _size) if id == self.main => {
                #[cfg(target_os = "linux")]
                return window::is_maximized(id).then(move |maximized| {
                    if maximized {
                        return Task::none();
                    }
                    window::mode(id).then(move |mode| {
                        if !matches!(mode, window::Mode::Windowed) {
                            return Task::none();
                        }
                        window::size(id).map(|size| {
                            Message::RememberSize(Some(desktop::WindowSize {
                                width: size.width,
                                height: size.height,
                            }))
                        })
                    })
                });
                #[cfg(windows)]
                return window::run(id, |w| {
                    w.window_handle()
                        .ok()
                        .and_then(|h| platform::restored_size(h.as_raw()))
                })
                .map(Message::RememberSize);
            }
            #[cfg(windows)]
            Message::Resized(_, _) => {}
            Message::RememberSize(Some(size)) => {
                if size.validate().is_ok() && size != self.book.window_size {
                    self.book.window_size = size;
                    self.size_changed = Some(std::time::Instant::now());
                }
            }
            Message::RememberSize(None) => {}
            Message::CheckUpdates(startup) => {
                if self.updates.begin(startup) {
                    return Task::perform(
                        async {
                            tokio::task::spawn_blocking(|| {
                                #[cfg(target_os = "linux")]
                                return platform::check_updates();
                                #[cfg(windows)]
                                evoparseq_core::update_http::check(
                                    evoparseq_core::updates::Component::Client,
                                )
                            })
                            .await
                            .map_err(|_| "Update task failed".to_owned())?
                            .map_err(|_| "Update check failed".to_owned())
                        },
                        Message::UpdatesChecked,
                    );
                }
            }
            Message::UpdatesChecked(result) => {
                self.updates.finish(result.map_err(anyhow::Error::msg))
            }
            Message::DismissUpdate => self.updates.dismiss(),
            Message::OpenUpdate(download) => {
                self.updates.dismiss();
                let url = if let Some(release) = &self.updates.release {
                    if download {
                        &release.download_url
                    } else {
                        &release.release_url
                    }
                } else if !download {
                    evoparseq_core::updates::notes_url()
                } else {
                    return Task::none();
                };
                if let Err(error) = platform::open_release_url(url) {
                    self.error(error);
                }
            }
            #[cfg(any(windows, test))]
            Message::Ignore => {}
            #[cfg(target_os = "linux")]
            Message::Opened(id) if self.overlay == Some(id) || self.secondary(id).is_some() => {
                if let Some(active) = &self.active {
                    let stream = self.secondary(id).unwrap_or(&active.window).clone();
                    return Task::batch([
                        window::run(id, move |w| stream.attach(w)).map(|_| Message::Tick),
                        window::size(id).map(move |size| Message::Resized(id, size)),
                    ]);
                }
            }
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
                let tracked = self.tick();
                if handle != 0 {
                    // Showing a hidden winit window can restore its extended styles.
                    // Apply alpha after that operation and after the stream binding exists.
                    return tracked
                        .chain(window::set_mode(id, window::Mode::Windowed))
                        .chain(self.native_material(id));
                }
                return tracked;
            }
            #[cfg(target_os = "linux")]
            Message::Close(id) if self.overlay == Some(id) => self.disconnect(),
            #[cfg(target_os = "linux")]
            Message::Close(id) if self.secondary(id).is_some() => {
                if let Some(active) = &self.active {
                    if let Some(w) = active.secondary(id) {
                        active.reduce(w.index);
                    }
                }
            }
            Message::Close(id)
                if id != self.main && self.overlay != Some(id) && self.flyout != Some(id) => {}
            Message::Close(id) => {
                if self.overlay == Some(id) || self.flyout == Some(id) {
                    self.expanded = false;
                    self.stats = false;
                    return self.resize_overlay();
                }
                self.quitting = true;
                self.save_size();
                self.disconnect();
                if !self.busy() {
                    return iced::exit();
                }
            }
            #[cfg(target_os = "linux")]
            Message::AnimateStartup => return Task::none(),
            Message::Tick => return self.tick(),
            #[cfg(target_os = "linux")]
            Message::Drag(id) if self.overlay == Some(id) => {
                self.dragging = true;
                self.layout.drag = None;
            }
            Message::Drag(id) => return window::drag(id),
            Message::Minimize(id) => return window::minimize(id, true),
            Message::Maximize(id) => return window::toggle_maximize(id),
            #[cfg(target_os = "linux")]
            Message::Resize(id, direction) => return window::drag_resize(id, direction),
            #[cfg(target_os = "linux")]
            Message::MoveWindow(id) => return window::drag(id),
            #[cfg(target_os = "linux")]
            Message::StreamScale(id, scale) => {
                if let Some(child) = self.secondary(id) {
                    if scale.is_finite() && scale > 0. {
                        child.layout.lock().unwrap().scale = scale;
                        child.wake.notify_one();
                    }
                    return Task::none();
                }
                if self.overlay == Some(id) && scale.is_finite() && scale > 0. {
                    self.layout.scale = scale;
                    return self.resize_overlay();
                }
            }
            #[cfg(target_os = "linux")]
            Message::Resized(id, size) => {
                if let Some(child) = self.secondary(id) {
                    if size.width > 0. && size.height > 0. {
                        child.layout.lock().unwrap().size = size;
                        child.wake.notify_one();
                        return window::scale_factor(id)
                            .map(move |scale| Message::StreamScale(id, scale));
                    }
                    return Task::none();
                }
                if self.overlay == Some(id) && size.width > 0. && size.height > 0. {
                    self.layout.size = size;
                    return Task::batch([
                        self.resize_overlay(),
                        window::scale_factor(id).map(move |scale| Message::StreamScale(id, scale)),
                    ]);
                }
            }
            #[cfg(target_os = "linux")]
            Message::OverlayMotion(id, position) => {
                if self.dragging && self.overlay == Some(id) {
                    if let Some(p) = position {
                        self.layout.move_to(p);
                    } else {
                        self.dragging = false;
                        self.layout.drag = None;
                    }
                    return self.resize_overlay();
                }
            }
            Message::Navigate(page) => {
                self.pairing_qr = None;
                if page == Page::Settings {
                    #[cfg(target_os = "linux")]
                    {
                        self.edit.local_gpus = platform::gpus();
                    }
                    #[cfg(windows)]
                    {
                        self.edit.local_gpus = crate::gpu_windows::enumerate()
                            .unwrap_or_default()
                            .into_iter()
                            .map(|gpu| gpu.preference)
                            .collect();
                    }
                }
                self.edit.page = page;
                self.edit.error = None;
                #[cfg(any(windows, target_os = "linux"))]
                if page == Page::Settings {
                    self.scan_support = network::ScanSupport::Checking;
                    #[cfg(target_os = "linux")]
                    let probe = crate::bgscan::probe();
                    #[cfg(windows)]
                    let probe = async {
                        use network::ScanSupport;
                        match tokio::task::spawn_blocking(evoparseq_core::wifi_scan_support).await {
                            Ok(Some(true)) => ScanSupport::Compatible,
                            Ok(Some(false)) => ScanSupport::Denied,
                            _ => ScanSupport::Unavailable,
                        }
                    };
                    return Task::perform(probe, Message::ScanSupport);
                }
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
                        Ok(identity::protect_secret(bytes)?.to_vec())
                    });
                    match next.and_then(|next| self.persist(next)) {
                        Ok(()) => {
                            self.edit.network = network::Draft::new(&self.book.network);
                            self.edit.settings_saved = true;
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
                    #[cfg(windows)]
                    if let Some(s) = &self.active {
                        s.window.appearance(theme == Appearance::Dark);
                    }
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
            Message::ToggleQr => {
                if self.pairing_qr.take().is_none() {
                    match evoparseq_core::pairing_qr::PairingQr::new(&self.public) {
                        Ok(qr) => {
                            let task = self.update(Message::Navigate(Page::Identity));
                            self.pairing_qr = Some(qr);
                            return task;
                        }
                        Err(error) => self.error(error),
                    }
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
                            self.learned_gpus = false;
                            self.live_video = desktop::VideoDraft::new(&self.book);
                            self.monitor_poll = None;
                            self.live_slice_rows = self.book.slice_rows;
                            if self.quitting {
                                session.window.request_stop()
                            }
                            #[cfg(windows)]
                            session
                                .window
                                .appearance(self.book.appearance == Appearance::Dark);
                            if !self.quitting {
                                #[cfg(windows)]
                                platform::focus_stream_if_app_active(&session.window);
                            }
                            session.window.set_controls(self.book.controls);
                            self.active = Some(session);
                            if let Err(e) = self.apply_video() {
                                self.error(e);
                            }
                            self.engines = [false; 2];
                            self.expanded = false;
                            self.stats = false;
                            #[cfg(target_os = "linux")]
                            {
                                if self.quitting {
                                    return Task::none();
                                }
                                self.layout = Default::default();
                                self.dragging = false;
                                let (id, open) = window::open(stream_settings());
                                self.overlay = Some(id);
                                let layout = self.resize_overlay();
                                return Task::batch([open.map(Message::Opened), layout]);
                            }
                            #[cfg(windows)]
                            {
                                let (w, h) = desktop::overlay_size(false);
                                let (id, open) = window::open(overlay_settings(w, h));
                                self.overlay = Some(id);
                                return open.map(Message::Opened);
                            }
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
            Message::Engines(side) => {
                let expanded = &mut self.engines[side.index()];
                *expanded = !*expanded;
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
                            // Disable host following before publishing the explicit mode.
                            if let Some(active) = &self.active {
                                active.window.manual_input(mode);
                            }
                            p.change(|s| {
                                s.release();
                                s.x = 0;
                                s.y = 0;
                                s.input = mode;
                            });
                            if let Some(active) = &self.active {
                                active.window.refresh_capture();
                            }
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
                        if let Some(mode) = desktop::DISPLAYS[..if p
                            .multiple_displays
                            .load(std::sync::atomic::Ordering::Acquire)
                        {
                            5
                        } else {
                            3
                        }]
                            .iter()
                            .position(|s| *s == label)
                        {
                            p.change(|s| s.display = desktop::display_mode(mode).unwrap())
                        }
                    }
                }
            }
            Message::Tailcat(on) => {
                if !self.busy() {
                    self.edit.network.use_tailcat(on);
                }
            }
            Message::Route(label) => {
                if !self.busy() && !self.edit.network.route.tailcat() {
                    if let Some(i) = desktop::ROUTES[..4].iter().position(|s| *s == label) {
                        self.edit.network.route = network::Route::from_index(i).unwrap()
                    }
                }
            }
            #[cfg(any(windows, target_os = "linux"))]
            Message::ScanSupport(support) => self.scan_support = support,
            #[cfg(any(windows, target_os = "linux"))]
            Message::PauseBgscan(value) => {
                if !self.busy() && (!value || self.scan_support.available()) {
                    self.edit.network.pause_bgscan = value;
                    #[cfg(target_os = "linux")]
                    {
                        self.edit.network.location_consent = value;
                        self.edit.network.wifi_reconnect = value && self.scan_support.reconnect();
                    }
                    self.edit.settings_saved = false;
                }
            }
            Message::PortMapping(value) => {
                if !self.busy() {
                    self.edit.network.port_mapping = value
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
            Message::Resolution(index, value) => {
                if !self.busy() {
                    let count = evoparseq_core::control::display_count(self.edit.defaults.display);
                    if index >= count {
                        return Task::none();
                    }
                    if let Err(e) = self.edit.video.select_size(index, &value) {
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
        let presence = if self.monitor_enabled && !self.quitting && !self.book.hosts.is_empty() {
            Subscription::run_with(
                (
                    self.identity.clone(),
                    self.book
                        .hosts
                        .iter()
                        .map(|h| h.public_key.clone())
                        .collect::<Vec<_>>(),
                ),
                presence_stream,
            )
        } else {
            Subscription::none()
        };
        let windows = Subscription::batch([
            presence,
            #[cfg(target_os = "linux")]
            if self.overlay.is_some()
                && self.active.as_ref().is_some_and(|session| {
                    !session.window.ready()
                        && session
                            .window
                            .loading
                            .frame(std::time::Instant::now())
                            .is_some_and(|f| f.animated)
                })
            {
                iced::time::every(crate::stream_loading::REDRAW).map(|_| Message::AnimateStartup)
            } else {
                Subscription::none()
            },
            window::close_requests().map(Message::Close),
            window::resize_events().map(|(id, size)| Message::Resized(id, size)),
            #[cfg(target_os = "linux")]
            if self.dragging {
                iced::event::listen_with(|event, _, id| match event {
                    iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                        Some(Message::OverlayMotion(id, Some(position)))
                    }
                    iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                        iced::mouse::Button::Left,
                    ))
                    | iced::Event::Window(window::Event::Unfocused) => {
                        Some(Message::OverlayMotion(id, None))
                    }
                    _ => None,
                })
            } else {
                Subscription::none()
            },
        ]);
        if self.busy() || self.quitting || self.size_changed.is_some() {
            Subscription::batch([
                windows,
                iced::time::every(Duration::from_millis(100)).map(|_| Message::Tick),
            ])
        } else {
            windows
        }
    }
    fn save_size(&mut self) {
        if self.size_changed.take().is_some() {
            if let Err(error) = self.book.save(&self.path) {
                self.error(error);
            }
        }
    }
    fn apply_video(&self) -> Result<()> {
        if let Some(panel) = self.panel() {
            self.live_video.configure(panel, self.live_slice_rows)?;
        }
        Ok(())
    }
}
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../ci-tests/linux_desktop_ui.rs"]
mod linux_tests;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_results_update_shared_ui_without_network_or_profile_access() {
        let (mut app, dir) = fixture();
        assert_eq!(
            evoparseq_core::updates::version(),
            env!("CARGO_PKG_VERSION")
        );
        assert!(platform::open_release_url("https://untrusted.invalid").is_err());
        app.updates.begin(true);
        let _ = app.update(Message::UpdatesChecked(Ok(
            evoparseq_core::updates::Outcome::Available(evoparseq_core::updates::Available {
                version: "2.0.0".into(),
                notes: "New".into(),
                download_url: String::new(),
                release_url: String::new(),
            }),
        )));
        assert!(app.updates.notice().is_some());
        let _ = view::view(&app, app.main);
        let _ = app.update(Message::DismissUpdate);
        assert!(app.updates.notice().is_none());
        app.updates = Default::default();
        let _ = app.update(Message::OpenUpdate(true));
        app.updates.begin(false);
        let _ = app.update(Message::CheckUpdates(false));
        assert_eq!(app.updates.phase, evoparseq_core::updates::Phase::Checking);
        let _ = app.update(Message::UpdatesChecked(Err("fixture".into())));
        assert_eq!(app.updates.phase, evoparseq_core::updates::Phase::Failed);
        let _ = app.update(Message::UpdatesChecked(Ok(
            evoparseq_core::updates::Outcome::NotPublished,
        )));
        assert_eq!(
            app.updates.phase,
            evoparseq_core::updates::Phase::NotPublished
        );
        for appearance in [desktop::Appearance::Light, desktop::Appearance::Dark] {
            app.book.appearance = appearance;
            app.edit.page = desktop::Page::Settings;
            let _ = super::super::view::view(&app, app.main);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn overlay_window_is_a_non_taskbar_control_from_creation() {
        let settings = overlay_settings(760., 48.);
        assert!(settings.platform_specific.skip_taskbar);
        assert!(!settings.visible && !settings.exit_on_close_request && !settings.decorations);
        assert!(settings.transparent);
    }
    fn fixture() -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "evo-iced-controller-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let app = App::fixture(dir.clone(), Book::default(), window::Id::unique());
        (app, dir)
    }
    #[tokio::test(flavor = "current_thread")]
    async fn export_saves_only_after_destination_selection() {
        let (app, dir) = fixture();
        let log = app.log_path.clone();
        let status = export_client_logs(log.clone()).await;
        assert!(status.contains("No diagnostic records"));
        std::fs::write(&log, b"1\n").unwrap();
        assert!(export_snapshot(log.clone(), async |_| Ok(None))
            .await
            .unwrap()
            .is_none());
        let dest = export_snapshot(log, async |name: &str| {
            assert!(name.starts_with("EvoParseq-client-") && name.ends_with(".jsonl"));
            Ok(Some(dir.join(name)))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read(dest).unwrap(), b"1\n");
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn log_export_is_single_flight_and_independent_of_logging() {
        let (mut app, dir) = fixture();
        let logging = app.book.logging;
        let _ = app.update(Message::DownloadLogs);
        assert!(app.exporting);
        let _ = app.update(Message::DownloadLogs);
        let _ = app.update(Message::LogsSaved("Done".into()));
        assert!(!app.exporting);
        assert_eq!(app.export_status, "Done");
        assert_eq!(app.book.logging, logging);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn sharing_public_key_is_explicit_and_dismissible() {
        let (mut app, dir) = fixture();
        let original = app.public.clone();
        let compact = crate::desktop::compact_key(&original);
        assert_eq!(compact.chars().count(), 11);
        assert!(compact.ends_with(&original[original.len() - 5..]));
        for visible in [true, false, true] {
            assert_eq!(app.public, original);
            let _ = app.update(Message::ToggleQr);
            assert_eq!(app.pairing_qr.is_some(), visible);
            let _ = view::view(&app, app.main);
        }
        let _ = app.update(Message::Navigate(Page::Identity));
        assert!(app.pairing_qr.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn restored_size_is_validated_debounced_and_flushed_on_close() {
        let (mut app, dir) = fixture();
        let size = desktop::WindowSize {
            width: 1420.,
            height: 880.,
        };
        let _ = app.update(Message::RememberSize(Some(size)));
        assert_eq!(app.book.window_size, size);
        assert!(app.size_changed.is_some());
        assert!(!app.path.exists());
        let _ = app.update(Message::RememberSize(None));
        for width in [f32::NAN, f32::INFINITY, 0., 999., 16385.] {
            let _ = app.update(Message::RememberSize(Some(desktop::WindowSize {
                width,
                ..size
            })));
        }
        for height in [f32::NEG_INFINITY, 459., 16385.] {
            assert!(desktop::WindowSize { height, ..size }.validate().is_err());
        }
        assert_eq!(app.book.window_size, size);
        app.size_changed = Some(std::time::Instant::now() - Duration::from_secs(1));
        let _ = app.update(Message::Tick);
        assert_eq!(Book::load(&app.path).unwrap().window_size, size);
        assert!(app.size_changed.is_none());
        let next = desktop::WindowSize {
            width: 1500.,
            ..size
        };
        let _ = app.update(Message::RememberSize(Some(next)));
        let _ = app.update(Message::Close(app.main));
        assert_eq!(Book::load(&app.path).unwrap().window_size, next);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn saved_defaults_host_gpu_and_live_video_are_separate_and_audio_is_permission_gated() {
        let (mut app, dir) = fixture();
        let peer = evoparseq_core::secure::Identity::generate()
            .public
            .to_string();
        let host = crate::model::Host::new("Synthetic host", &peer).unwrap();
        app.book.add(host).unwrap();
        app.edit.selected = Some(0);
        let gpu = crate::connection_settings::GpuPreference {
            name: "Synthetic NVIDIA".into(),
            vendor_id: 0x10de,
            device_id: 1,
            subsystem_id: 2,
            revision: 3,
            luid: 99,
        };
        app.book.hosts[0].gpus = vec![gpu.clone()];
        let mut other = gpu.clone();
        other.luid += 1;
        app.book.hosts[0].gpus.insert(0, other);
        let (choices, _) = desktop::encoder_choices(&app.book.hosts[0]);
        assert_eq!(choices[2].to_string(), gpu.name);
        let _ = app.update(Message::Encoder(choices[2].clone()));
        assert_eq!(
            Book::load(&app.path).unwrap().hosts[0].encoder,
            Some(gpu.clone())
        );
        let _ = app.update(Message::Encoder(desktop::GpuChoice(Some(
            crate::connection_settings::GpuPreference {
                luid: 123,
                ..gpu.clone()
            },
        ))));
        assert_eq!(app.book.hosts[0].encoder, Some(gpu.clone()));
        let mut local = gpu.clone();
        local.vendor_id = 0x1002;
        local.name = "Local AMD".into();
        let _ = app.update(Message::Decoder(desktop::GpuChoice(Some(local.clone()))));
        assert!(app.edit.decoder.is_none());
        app.edit.local_gpus = vec![local.clone()];
        let (decoders, selected) = desktop::gpu_choices(&app.edit.local_gpus, None);
        assert_eq!(selected.to_string(), "Automatic");
        assert_eq!(decoders[1].to_string(), "Local AMD");
        let _ = app.update(Message::Decoder(decoders[1].clone()));
        assert!(app.book.decoder.is_none());
        assert_eq!(app.edit.decoder.as_ref(), Some(&local));
        for event in [
            Message::DefaultDisplay("Virtual stream size".into()),
            Message::DefaultInput("HID absolute".into()),
            Message::DefaultAudio(true),
            Message::VideoCodec("HEVC".into()),
            Message::ZeroCopy(true),
            Message::Vrr(true),
            Message::FullChroma(true),
            Message::TenBit(true),
            Message::Hdr(true),
            Message::VideoCodec("H.264".into()),
            Message::VideoCodec("AV1".into()),
            Message::DefaultCodec("PCM16".into()),
            Message::SliceRows("2".into()),
            Message::Save,
        ] {
            let _ = app.update(event);
        }
        let saved = Book::load(&app.path).unwrap();
        assert!(saved.zero_copy);
        assert!(saved.vrr);
        assert_eq!(saved.decoder.as_ref(), Some(&local));
        assert_eq!(saved.hosts[0].encoder.as_ref(), Some(&gpu));
        assert_eq!(saved.defaults.display, 2);
        assert!(saved.defaults.audio);
        assert_eq!(saved.defaults.codec, evoparseq_core::audio::Codec::Pcm);
        assert_eq!(saved.video.codec, evoparseq_core::config::VideoCodec::Av1);
        assert_eq!(saved.slice_rows, 2);
        let window = super::super::video_window::Window::create_for_gpu(saved.decoder).unwrap();
        assert_eq!(window.video_gpu(), Some(local));
        app.peer = Some(peer);
        let _ = app.update(Message::Started(Arc::new(std::sync::Mutex::new(Some(Ok(
            platform::Session::fixture(window.clone()),
        ))))));
        let _ = app.update(Message::Volume(64));
        let _ = app.update(Message::Mute(true));
        assert_eq!(window.panel.local_audio.gain(), 0);
        let _ = app.update(Message::Mute(false));
        assert_eq!(window.panel.local_audio.gain(), 64);
        let _ = app.update(Message::LiveResolution(0, desktop::FOLLOW.into()));
        let _ = app.monitor_tasks();
        let _ = app.update(Message::MonitorPixels(app.overlay.unwrap(), 0, (1280, 720)));
        assert_eq!(window.panel.video_group().unwrap().0.video.width, 1280);
        let _ = app.update(Message::LiveResolution(0, "1920 × 1080".into()));
        *window.panel.gpus.lock().unwrap() = Some(vec![gpu.clone()]);
        app.book.hosts[0].gpus.clear();
        let _ = app.update(Message::Tick);
        assert!(app.learned_gpus);
        assert_eq!(
            Book::load(&app.path).unwrap().hosts[0].gpus,
            vec![gpu.clone()]
        );
        let _ = app.update(Message::AudioCodec("PCM16".into()));
        assert_eq!(
            window.panel.state().codec,
            evoparseq_core::audio::Codec::Aac
        );
        *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
            permissions: [true; 3],
            ..Default::default()
        });
        let _ = app.update(Message::AudioCodec("PCM16".into()));
        assert_eq!(
            window.panel.state().codec,
            evoparseq_core::audio::Codec::Pcm
        );
        let _ = app.update(Message::Capture(crate::session_controls::Capture::Keyboard));
        assert_eq!(
            window.controls().capture,
            crate::session_controls::Capture::Keyboard
        );
        let mut report = window.panel.stats.lock().unwrap().clone().unwrap();
        report.permissions[0] = false;
        window.panel.publish_report(report.clone());
        let _ = app.update(Message::Tick);
        assert!(window.panel.input_denied());
        assert_eq!(
            window.controls().capture,
            crate::session_controls::Capture::None
        );
        let _ = app.update(Message::Capture(crate::session_controls::Capture::Mouse));
        assert_eq!(
            window.controls().capture,
            crate::session_controls::Capture::None
        );
        report.permissions[0] = true;
        window.panel.publish_report(report);
        let _ = app.update(Message::Tick);
        assert!(!window.panel.input_denied());
        assert_eq!(window.panel.state().input, 0);
        let _ = app.update(Message::Capture(crate::session_controls::Capture::Mouse));
        assert_eq!(
            window.controls().capture,
            crate::session_controls::Capture::Mouse
        );
        let _ = app.update(Message::LiveResolution(0, "1280 × 720".into()));
        let _ = app.update(Message::FixedFps(true));
        assert!(!window
            .panel
            .fixed_fps
            .load(std::sync::atomic::Ordering::Acquire));
        window
            .panel
            .stats
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .fixed_fps = Some(false);
        let _ = app.update(Message::FixedFps(true));
        let _ = app.update(Message::LiveFps("120".into()));
        assert!(window
            .panel
            .fixed_fps
            .load(std::sync::atomic::Ordering::Acquire));
        let _ = app.update(Message::FixedFps(false));
        assert!(!window
            .panel
            .fixed_fps
            .load(std::sync::atomic::Ordering::Acquire));
        let _ = app.update(Message::LiveBitrate("10".into()));
        let _ = app.update(Message::LiveSliceRows("1".into()));
        let live = window.panel.video.lock().unwrap().unwrap();
        assert_eq!(
            (
                live.video.width,
                live.video.height,
                live.video.fps,
                live.video.bitrate,
                live.slice_rows
            ),
            (1280, 720, 120, 10_000_000, 1)
        );
        assert_eq!(app.book.video, saved.video);
        assert_eq!(app.book.slice_rows, 2);
        let _ = app.update(Message::LiveFps("invalid".into()));
        assert_eq!(*window.panel.video.lock().unwrap(), Some(live));
        assert!(app.edit.error.is_some());
        let retained = evoparseq_core::control::LiveVideo {
            video: saved.video,
            slice_rows: 2,
        };
        let mut ack = evoparseq_core::control::VideoStatus {
            requested: Some(retained),
            applied: Some(retained),
            rejected: true,
            pending: false,
        };
        let mut check = |ack| {
            window.panel.stats.lock().unwrap().as_mut().unwrap().video = Some(ack);
            let _ = app.update(Message::Tick);
            *window.panel.video.lock().unwrap()
        };
        assert_eq!(check(ack), Some(live));
        ack.requested = Some(live);
        ack.pending = true;
        assert_eq!(check(ack), Some(live));
        ack.pending = false;
        assert_eq!(check(ack), Some(retained));
        assert_eq!(app.live_video.video().unwrap(), saved.video);
        assert_eq!(app.live_slice_rows, 2);
        app.live_video.select_codec(desktop::EVOHEVC);
        let _ = app.update(Message::LiveBitrate("100".into()));
        let selected = window.panel.video.lock().unwrap().unwrap();
        assert!(selected.video.evohevc);
        assert_eq!(selected.video.bitrate, 100_000_000);
        assert_eq!(app.book.video, saved.video);
        let _ = app.update(Message::LiveBitrate("201".into()));
        assert_eq!(*window.panel.video.lock().unwrap(), Some(selected));
        window.close();
        drop(app);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn settings_events_persist_theme_and_keep_tokens_out_of_debug() {
        let (mut app, dir) = fixture();
        for msg in [
            Message::Ignore,
            Message::Navigate(Page::Settings),
            Message::Route("invalid".into()),
            Message::Route(crate::desktop::ROUTES[3].into()),
            Message::PortMapping(true),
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
        assert!(app.edit.network.port_mapping);
        #[cfg(any(windows, target_os = "linux"))]
        {
            use network::ScanSupport;
            let _ = app.update(Message::PauseBgscan(true));
            assert!(!app.edit.network.pause_bgscan);
            let _ = app.update(Message::ScanSupport(ScanSupport::Compatible));
            let _ = app.update(Message::PauseBgscan(true));
            assert!(app.edit.network.pause_bgscan);
            #[cfg(target_os = "linux")]
            assert!(app.edit.network.location_consent);
            let _ = app.update(Message::ScanSupport(ScanSupport::Denied));
            let _ = app.update(Message::PauseBgscan(false));
            assert!(!app.edit.network.pause_bgscan);
            #[cfg(target_os = "linux")]
            {
                let _ = app.update(Message::ScanSupport(ScanSupport::Managed));
                let _ = app.update(Message::PauseBgscan(true));
                assert!(app.edit.network.wifi_reconnect);
                let _ = app.update(Message::PauseBgscan(false));
                assert!(!app.edit.network.wifi_reconnect);
                assert!(!app.edit.network.pause_bgscan);
                assert!(!app.edit.network.location_consent);
                for support in [
                    ScanSupport::LocationOnly,
                    ScanSupport::DirectAndLocation,
                    ScanSupport::ManagedAndLocation,
                ] {
                    let _ = app.update(Message::ScanSupport(support));
                    let _ = app.update(Message::PauseBgscan(true));
                    assert!(app.edit.network.pause_bgscan && app.edit.network.location_consent);
                    assert_eq!(app.edit.network.wifi_reconnect, support.reconnect());
                    let _ = app.update(Message::PauseBgscan(false));
                }
            }
        }
        assert!(!app.edit.network.cache);
        assert!(app.edit.network.forget);
        let _ = app.update(Message::Turn(false));
        let _ = app.update(Message::Route(crate::desktop::ROUTES[0].into()));
        let _ = app.update(Message::Token(Zeroizing::new(String::new())));
        let _ = app.update(Message::Save);
        assert!(app.edit.error.is_none());
        assert_eq!(app.edit.save_label(), "Saved");
        let _ = app.update(Message::Fps("60".into()));
        assert_eq!(app.edit.save_label(), "Save settings");
        for theme in Appearance::ALL {
            let _ = app.update(Message::Appearance(theme));
            assert_eq!(Book::load(&app.path).unwrap().appearance, theme);
        }
        app.path = dir.join("absent").join("book.json");
        let _ = app.update(Message::Save);
        assert!(!app.edit.settings_saved);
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
    #[cfg(windows)]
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
        let _ = app.update(Message::Input("HID absolute".into()));
        let _ = app.update(Message::Audio(true));
        let _ = app.update(Message::Display("Virtual stream size".into()));
        assert_eq!(
            handle.panel.state().input,
            evoparseq_core::control::ABSOLUTE
        );
        assert!(!handle.panel.state().audio);
        assert_eq!(handle.panel.state().display, 0);
        *handle.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
            permissions: [true; 3],
            ..Default::default()
        });
        handle.panel.change(|s| {
            s.key(30, true);
            s.buttons = 1;
        });
        let _ = app.update(Message::Input("HID absolute".into()));
        assert_eq!(handle.panel.state().input, 3);
        assert_eq!(handle.panel.state().keys, [0; 32]);
        assert_eq!(handle.panel.state().buttons, 0);
        let _ = app.update(Message::Input("bad".into()));
        let _ = app.update(Message::Audio(true));
        assert!(handle.panel.state().audio);
        let _ = app.update(Message::Display("Virtual stream size".into()));
        assert_eq!(handle.panel.state().display, 2);
        let _ = app.update(Message::Display("bad".into()));
        let _ = app.update(Message::ToggleOverlay);
        assert!(handle
            .overlay_collapsed
            .load(std::sync::atomic::Ordering::Acquire));
        let _ = app.update(Message::ToggleOverlay);
        assert!(!handle
            .overlay_collapsed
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
        let _ = app.update(Message::Engines(crate::presentation::Side::Host));
        assert_eq!(app.engines, [true, false]);
        let _ = app.update(Message::Engines(crate::presentation::Side::Client));
        assert_eq!(app.engines, [true, true]);
        for theme in Appearance::ALL {
            app.book.appearance = theme;
            let _ = super::super::view::view(&app, flyout);
        }
        let _ = app.update(Message::Engines(crate::presentation::Side::Host));
        assert_eq!(app.engines, [false, true]);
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
