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
        self.focused.load(Ordering::Acquire)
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
pub struct Session {
    scan_guard: crate::bgscan::Guard,
    pub load: crate::process_load::Sampler,
    pub window: Arc<Window>,
    owner: Option<std::thread::JoinHandle<Result<()>>>,
}
impl Session {
    #[cfg(test)]
    pub fn fixture() -> Self {
        Self {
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
        let window = Arc::new(Window::new(panel));
        let scan_guard = crate::bgscan::Guard::new(network.wifi_guard_enabled());
        let owner = std::thread::Builder::new()
            .name("evoparseq-wayland".into())
            .spawn({
                let window = window.clone();
                move || crate::stream::run(window, settings, network, turn, decoder, zero_copy)
            })?;
        Ok(Self {
            scan_guard,
            window,
            load: Default::default(),
            owner: Some(owner),
        })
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
        if let Some(worker) = self.owner.take() {
            let _ = worker.join();
        }
    }
}
