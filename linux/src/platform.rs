use crate::{
    network,
    session_controls::{Capture, Controls},
    video_output::{Queue, Snapshot},
    video_vulkan,
};
use anyhow::ensure;
use anyhow::{Context, Result};
use evoparseq_core::{
    config::Settings,
    connection_settings::GpuPreference,
    control::{LiveVideo, Panel},
    updates,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

pub fn normalize_video(video: &mut evoparseq_core::config::Video) {
    video.evohevc = false;
}

pub fn data_directory() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".local/share"))
        })
        .context("No application data directory")?;
    Ok(base.join("EvoParseq"))
}
pub fn configure_renderer() {
    // Iced reads this during startup. The streaming device is always Vulkan.
    if std::env::var_os("WGPU_BACKEND").is_none() {
        // SAFETY: executable startup before worker or toolkit initialization.
        unsafe { std::env::set_var("WGPU_BACKEND", "vulkan") };
    }
}
pub fn fatal(message: &str) {
    eprintln!("EvoParseq: {message}")
}
pub fn instance() -> wgpu::Instance {
    wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..Default::default()
    })
}
pub fn gpus() -> Vec<GpuPreference> {
    video_vulkan::adapters(&instance())
}

pub fn check_updates() -> Result<updates::Outcome> {
    let http = reqwest::blocking::Client::builder()
        .user_agent("EvoParseq")
        .timeout(Duration::from_secs(12))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    updates::check_with(updates::Component::Flatpak, updates::version(), |page| {
        let response = http
            .get(format!(
                "https://api.github.com/repos/EvoParseq/EvoParseq/releases?per_page={}&page={page}",
                updates::PAGE_SIZE
            ))
            .send()?;
        ensure!(response.status().is_success(), "Release query failed");
        let mut bytes = Vec::new();
        response
            .take(updates::MAX_METADATA as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}
pub async fn log_destination(name: &str) -> Result<Option<PathBuf>> {
    choose_log_file(name, Duration::from_secs(120)).await
}

async fn choose_log_file(name: &str, limit: Duration) -> Result<Option<PathBuf>> {
    // ashpd caches the default bus across runtimes. The Secret portal can
    // initialize it on a temporary runtime which has already shut down here.
    export_event("connecting");
    let connection = tokio::time::timeout(Duration::from_secs(5), zbus::Connection::session())
        .await
        .inspect_err(|_| export_event("bus_timeout"))
        .context("Desktop session bus timed out")?
        .inspect_err(|_| export_event("bus_unavailable"))
        .context("Desktop session bus unavailable")?;
    export_event("requesting_dialog");
    match tokio::time::timeout(limit, request_log_file(name, connection.clone())).await {
        Err(_) => {
            export_event("dialog_timeout");
            // ashpd returns Request only after Response. Disconnect its dedicated
            // bus on timeout so the portal sees the sender disappear.
            if !matches!(
                tokio::time::timeout(Duration::from_secs(1), connection.close()).await,
                Ok(Ok(()))
            ) {
                export_event("disconnect_failed");
            }
            anyhow::bail!("The desktop file chooser timed out. Please try again.")
        }
        Ok(result) => result,
    }
}

fn export_event(stage: &'static str) {
    crate::event_log::record(
        "INFO",
        "linux_log_export",
        serde_json::json!({"stage":stage}),
    );
}

async fn request_log_file(name: &str, connection: zbus::Connection) -> Result<Option<PathBuf>> {
    use ashpd::desktop::file_chooser::SelectedFiles;
    let request = SelectedFiles::save_file()
        .connection(Some(connection))
        .title(crate::log_export::LABEL)
        .current_name(name)
        .send()
        .await
        .inspect_err(|_| export_event("open_failed"))
        .context("Could not open the desktop file chooser")?;
    let selection = match request.response() {
        Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => {
            export_event("cancelled");
            return Ok(None);
        }
        result => result
            .inspect_err(|_| export_event("response_failed"))
            .context("The desktop file chooser failed")?,
    };
    let [uri] = selection.uris() else {
        export_event("invalid_selection");
        anyhow::bail!("Choose one local file")
    };
    let Some(dest) = reqwest::Url::parse(uri.as_str())
        .ok()
        .and_then(|url| url.to_file_path().ok())
    else {
        export_event("invalid_uri");
        anyhow::bail!("Choose a local file")
    };
    export_event("selected");
    Ok(Some(dest))
}

#[cfg(test)]
#[path = "log_portal_tests.rs"]
mod log_portal_tests;

pub fn open_release_url(url: &str) -> Result<()> {
    ensure!(updates::allowed_url(url), "Untrusted update link");
    let url = url.to_owned();
    std::thread::Builder::new()
        .name("release-link".into())
        .spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async move {
                    if let Ok(uri) = ashpd::Uri::parse(&url) {
                        let _ = ashpd::desktop::open_uri::OpenFileRequest::default()
                            .send_uri(&uri)
                            .await;
                    }
                });
            }
        })?;
    Ok(())
}
pub struct Window {
    pub index: usize,
    pub zero_copy: bool,
    children: [Mutex<Option<Arc<Window>>>; 2],
    pub initial_key: AtomicBool,
    pub next_key: Mutex<Option<std::time::Instant>>,
    pub loading: crate::stream_loading::Loading,
    pub layout: Mutex<crate::stream_layout::Layout>,
    parent: Mutex<Option<Result<crate::stream::wayland::Parent>>>,
    attached: std::sync::Condvar,
    pub panel: Arc<Panel>,
    pub video_report: Mutex<Option<Snapshot>>,
    pub overlay_collapsed: AtomicBool,
    pub frames: Mutex<Queue>,
    pub wake: tokio::sync::Notify,
    pub stop: tokio::sync::Notify,
    pub closing: AtomicBool,
    pub managed_wifi: AtomicBool,
    pub fullscreen_requested: AtomicBool,
    pub focused: AtomicBool,
    pub shown: AtomicBool,
    pub automatic_input: AtomicBool,
    controls: Mutex<Controls>,
    released_input: Mutex<Option<Capture>>,
}
impl Window {
    pub(crate) fn new(panel: Arc<Panel>) -> Self {
        Window {
            index: 0,
            zero_copy: false,
            children: Default::default(),
            initial_key: Default::default(),
            next_key: Default::default(),
            loading: crate::stream_loading::Loading::new(std::time::Instant::now()),
            panel,
            layout: Default::default(),
            parent: Default::default(),
            attached: Default::default(),
            video_report: Default::default(),
            overlay_collapsed: AtomicBool::new(false),
            frames: Mutex::new(Queue::with_display_policy(
                crate::video_output::DisplayCatchUpPolicy::Adaptive,
            )),
            wake: Default::default(),
            stop: Default::default(),
            closing: Default::default(),
            managed_wifi: Default::default(),
            fullscreen_requested: Default::default(),
            focused: Default::default(),
            shown: Default::default(),
            automatic_input: AtomicBool::new(true),
            controls: Default::default(),
            released_input: Default::default(),
        }
    }
    pub fn child(&self, index: usize) -> Option<Arc<Self>> {
        let slot = self.children.get(index.checked_sub(1)?)?;
        if !self.panel.multiple_displays.load(Ordering::Acquire) {
            return None;
        }
        slot.lock().unwrap().clone()
    }
    pub fn count(&self) -> usize {
        if self.panel.multiple_displays.load(Ordering::Acquire) {
            evoparseq_core::control::display_count(self.panel.state().display)
        } else {
            1
        }
    }
    pub fn toggle_input(&self) {
        use evoparseq_core::control::{ABSOLUTE, RELATIVE};
        match self.panel.state().input {
            ABSOLUTE => {
                if crate::session_controls::enter_relative(&self.panel, &self.automatic_input) {
                    if let Some(saved) = self.released_input.lock().unwrap().take() {
                        self.controls.lock().unwrap().capture = saved;
                    }
                    self.refresh_capture();
                }
            }
            RELATIVE => {
                self.automatic_input.store(false, Ordering::Release);
                let mut controls = self.controls();
                *self.released_input.lock().unwrap() = Some(controls.capture);
                self.panel
                    .change(|s| crate::session_controls::release_capture(&mut controls, s));
                self.set_controls(controls);
            }
            _ => {}
        }
    }
    pub fn manual_input(&self, _mode: u8) {
        self.released_input.lock().unwrap().take();
        self.automatic_input.store(false, Ordering::Release);
    }
    pub fn refresh_capture(&self) {
        self.wake.notify_one();
    }
    pub fn controller_active(&self) -> bool {
        (self.focused.load(Ordering::Acquire)
            || (1..self.count()).any(|i| {
                self.child(i)
                    .is_some_and(|w| w.focused.load(Ordering::Acquire))
            }))
            && !self.closing.load(Ordering::Acquire)
            && self.released_input.lock().unwrap().is_none()
            && self.panel.state().input != 0
    }
    pub fn ready(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }
    pub fn controls(&self) -> Controls {
        *self.controls.lock().unwrap()
    }
    pub fn set_controls(&self, value: Controls) {
        if value.capture != Capture::None {
            self.released_input.lock().unwrap().take();
        }
        self.panel.release();
        *self.controls.lock().unwrap() = value;
        self.wake.notify_one();
    }
    pub fn toggle_overlay(&self) {
        self.overlay_collapsed.fetch_xor(true, Ordering::AcqRel);
        self.wake.notify_one();
    }
    pub fn fullscreen(&self) {
        self.fullscreen_requested.fetch_xor(true, Ordering::AcqRel);
        self.wake.notify_one();
    }
    pub fn attach(
        &self,
        w: &(impl raw_window_handle::HasWindowHandle + raw_window_handle::HasDisplayHandle + ?Sized),
    ) {
        let mut slot = self.parent.lock().unwrap();
        if !self.closing.load(Ordering::Acquire) {
            *slot = Some(crate::stream::wayland::Parent::from_window(w));
            self.attached.notify_one();
        }
    }
    pub(crate) fn take_parent(&self) -> Result<crate::stream::wayland::Parent> {
        let mut slot = self
            .attached
            .wait_while(self.parent.lock().unwrap(), |s| {
                s.is_none() && !self.closing.load(Ordering::Acquire)
            })
            .unwrap();
        slot.take()
            .ok_or_else(|| anyhow::anyhow!("Stream window closed before attachment"))?
    }
    pub fn request_stop(&self) {
        let mut slot = self.parent.lock().unwrap();
        self.closing.store(true, Ordering::Release);
        self.managed_wifi.store(false, Ordering::Release);
        slot.take();
        drop(slot);
        self.attached.notify_all();
        self.panel.release();
        self.wake.notify_one();
        self.stop.notify_one();
    }
}
struct Extra {
    id: iced::window::Id,
    window: Arc<Window>,
    worker: std::thread::JoinHandle<Result<()>>,
}
pub struct Session {
    extra: [Option<Extra>; 2],
    gpu: Option<GpuPreference>,
    scan_guard: crate::bgscan::Guard,
    pub load: crate::process_load::Sampler,
    pub window: Arc<Window>,
    owner: Option<std::thread::JoinHandle<Result<()>>>,
}
impl Session {
    #[cfg(test)]
    pub fn fixture() -> Self {
        Self {
            extra: Default::default(),
            gpu: None,
            scan_guard: crate::bgscan::Guard::new(false),
            window: Arc::new(Window::new(Default::default())),
            load: Default::default(),
            owner: None,
        }
    }
    pub fn start(
        settings: Settings,
        network: network::Settings,
        turn: network::Service,
        decoder: Option<GpuPreference>,
        zero_copy: bool,
    ) -> Result<Self> {
        ensure!(!settings.video.evohevc, "EvoHEVC is unavailable on Linux.");
        let panel = Arc::new(Panel::default());
        panel.change(|state| *state = settings.defaults.state());
        panel.configure(LiveVideo {
            video: settings.video,
            slice_rows: settings.slice_rows,
        })?;
        let mut primary = Window::new(panel);
        primary.zero_copy = zero_copy;
        let window = Arc::new(primary);
        let scan_guard = crate::bgscan::Guard::new(network.wifi_guard_enabled());
        let gpu = decoder.clone();
        let owner = std::thread::Builder::new()
            .name("evoparseq-wayland".into())
            .spawn({
                let window = window.clone();
                move || crate::stream::run(window, settings, network, turn, decoder)
            })?;
        Ok(Self {
            extra: Default::default(),
            gpu,
            scan_guard,
            window,
            load: Default::default(),
            owner: Some(owner),
        })
    }
    pub fn secondary(&self, id: iced::window::Id) -> Option<&Arc<Window>> {
        self.extra
            .iter()
            .flatten()
            .find(|e| e.id == id)
            .map(|e| &e.window)
    }
    pub fn ids(&self) -> impl Iterator<Item = iced::window::Id> + '_ {
        self.extra.iter().flatten().map(|e| e.id)
    }
    pub fn reduce(&self, index: usize) {
        // The wire layout always retains a contiguous prefix. Removing display
        // two therefore also retires display three, never the primary.
        self.window.panel.change(|s| {
            if evoparseq_core::control::display_count(s.display) > index {
                s.display = if index == 2 { 4 } else { 2 };
            }
        });
    }
    pub fn reconcile(
        &mut self,
        mut open: impl FnMut() -> iced::window::Id,
        mut close: impl FnMut(iced::window::Id),
    ) -> Result<()> {
        let mut outcome = Ok(());
        for index in 1..=2 {
            let count = self.window.count();
            let slot = &mut self.extra[index - 1];
            if let Some(extra) = slot {
                if index >= count || self.window.closing.load(Ordering::Acquire) {
                    if !extra.window.closing.load(Ordering::Acquire) {
                        extra.window.request_stop();
                    }
                }
                if extra.worker.is_finished() {
                    let old = slot.take().unwrap();
                    self.window.children[index - 1].lock().unwrap().take();
                    close(old.id);
                    let result = old
                        .worker
                        .join()
                        .map_err(|_| anyhow::anyhow!("Display worker stopped unexpectedly"))
                        .and_then(|r| r);
                    if let Err(error) = result {
                        self.reduce(index);
                        crate::event_log::record(
                            "WARN",
                            "secondary_display_failed",
                            serde_json::json!({"display_index":index}),
                        );
                        if self.window.zero_copy && index < count {
                            // Only retire the failed output. Never convert a surviving surface.
                            outcome = Err(error);
                        }
                    }
                } else if extra.window.controls() != self.window.controls() {
                    *extra.window.controls.lock().unwrap() = self.window.controls();
                    extra.window.refresh_capture();
                }
            } else if index < count && !self.window.closing.load(Ordering::Acquire) {
                let video = self
                    .window
                    .panel
                    .video
                    .lock()
                    .unwrap()
                    .context("missing display format")?
                    .video;
                let gpu = self.gpu.clone();
                let mut child = Window::new(self.window.panel.clone());
                child.index = index;
                child.zero_copy = self.window.zero_copy;
                *child.controls.get_mut().unwrap() = self.window.controls();
                let window = Arc::new(child);
                let primary = self.window.clone();
                let output = window.clone();
                let worker = std::thread::Builder::new()
                    .name(format!("evoparseq-display-{index}"))
                    .spawn(move || {
                        crate::stream::render(output.clone(), video, gpu, || {
                            if !output.closing.load(Ordering::Acquire) {
                                *primary.children[index - 1].lock().unwrap() = Some(output);
                            }
                            Ok(())
                        })
                    })?;
                *slot = Some(Extra {
                    id: open(),
                    window,
                    worker,
                });
            }
        }
        outcome
    }
    pub fn finished(&mut self) -> Option<Result<(), String>> {
        if !self.owner.as_ref()?.is_finished() {
            if !self.window.closing.load(Ordering::Acquire)
                && !self.window.managed_wifi.load(Ordering::Acquire)
            {
                self.scan_guard
                    .update(self.window.panel.media_ip.get().copied());
            }
            return None;
        }
        Some(
            self.owner
                .take()?
                .join()
                .map_err(|_| "Session worker stopped unexpectedly".to_owned())
                .and_then(|result| result.map_err(|e| format!("{e:#}"))),
        )
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.scan_guard = crate::bgscan::Guard::new(false);
        self.window.request_stop();
        for extra in self.extra.iter_mut().filter_map(Option::take) {
            extra.window.request_stop();
            let _ = extra.worker.join();
        }
        if let Some(worker) = self.owner.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn secondary_direct_failure_preserves_the_primary() {
    let mut session = Session::fixture();
    Arc::get_mut(&mut session.window).unwrap().zero_copy = true;
    let primary = session.window.clone();
    primary
        .panel
        .multiple_displays
        .store(true, Ordering::Release);
    primary.panel.change(|s| s.display = 4);
    let id = iced::window::Id::unique();
    let worker = std::thread::spawn(|| anyhow::bail!(crate::presentation::ZERO_COPY_UNAVAILABLE));
    while !worker.is_finished() {
        std::thread::yield_now();
    }
    session.extra[0] = Some(Extra {
        id,
        window: Arc::new(Window::new(primary.panel.clone())),
        worker,
    });
    let mut closed = None;
    let error = session
        .reconcile(|| panic!(), |i| closed = Some(i))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        crate::presentation::ZERO_COPY_UNAVAILABLE
    );
    assert_eq!(closed, Some(id));
    assert_eq!(primary.count(), 1);
    assert!(!primary.closing.load(Ordering::Acquire));
}

#[test]
fn display_lifecycle_is_negotiated_and_separate() {
    let session = Session::fixture();
    let w = &session.window;
    w.panel.change(|s| s.display = 5);
    assert_eq!(w.count(), 1);
    w.panel.multiple_displays.store(true, Ordering::Release);
    assert_eq!(w.count(), 3);
    assert!(w.child(0).is_none());
    assert!(w.child(3).is_none());
    assert!(session.ids().next().is_none());
    session.reduce(2);
    assert_eq!(w.count(), 2);
    session.reduce(1);
    assert_eq!(w.count(), 1);
}

#[test]
fn secondary_decoder_requests_a_key_until_its_own_first_idr() {
    use evoparseq_core::session::VideoSink;
    let primary = Window::new(Default::default());
    primary
        .panel
        .multiple_displays
        .store(true, Ordering::Release);
    primary.panel.change(|s| s.display = 4);
    let mut child = Window::new(primary.panel.clone());
    child.index = 1;
    let child = Arc::new(child);
    let data = include_bytes!("../tests/data/h264-40-frames.bin");
    let len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
    let frame = &data[4..4 + len];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut sink = crate::stream::sink(&primary, evoparseq_core::config::VideoCodec::H264);
    assert!(sink.select_display(3).is_err());
    sink.select_display(1).unwrap();
    assert!(runtime.block_on(sink.frame(frame)).unwrap());
    assert!(!sink.request_idr());
    child.initial_key.store(true, Ordering::Release);
    *primary.children[0].lock().unwrap() = Some(child.clone());
    assert!(sink.request_idr());
    assert!(!sink.request_idr());
    *child.next_key.lock().unwrap() = Some(std::time::Instant::now());
    assert!(sink.request_idr());
    assert!(runtime.block_on(sink.frame(frame)).unwrap());
    assert!(!child.initial_key.load(Ordering::Acquire));
    assert_eq!(child.frames.lock().unwrap().report.queue_depth, 1);
    assert_eq!(primary.frames.lock().unwrap().report.queue_depth, 0);
    child.request_stop();
    assert!(!sink.request_idr());
}
