//! Shared desktop policy, labels and geometry. No widget or OS handles.
use crate::{
    model::{Book, Host},
    network,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
pub const UPDATES_NOTES_HEIGHT: f32 = 340.;
pub const CAPTION_HEIGHT: f32 = 35.;
pub const CAPTION_CENTER: f32 = CAPTION_HEIGHT / 2.;
pub const OVERLAY_RADIUS: f32 = 8.;
pub const WINDOW_RADIUS: f32 = 22.;
pub const WINDOW_BUTTON_COLORS: [[u8; 3]; 3] = [[255, 96, 88], [255, 191, 47], [40, 201, 65]];
pub fn caption_button(point: (f32, f32)) -> Option<usize> {
    [26., 50., 74.]
        .iter()
        .position(|x| (point.0 - x).powi(2) + (point.1 - CAPTION_CENTER).powi(2) <= 100.)
}
pub const FONT_FAMILY: &str = "Segoe UI";
pub const WIDTH: f32 = 1240.0;
pub const HEIGHT: f32 = 520.0;
/// Restored client-area size in logical pixels; maximized/minimized bounds
/// never replace this preference.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSize {
    pub width: f32,
    pub height: f32,
}
impl Default for WindowSize {
    fn default() -> Self {
        Self {
            width: WIDTH,
            height: HEIGHT,
        }
    }
}
impl WindowSize {
    pub fn validate(self) -> Result<Self> {
        ensure!(
            self.width.is_finite()
                && self.height.is_finite()
                && (1000. ..=16384.).contains(&self.width)
                && (460. ..=16384.).contains(&self.height),
            "Invalid saved window size"
        );
        Ok(self)
    }
}
pub const SIDEBAR: f32 = 240.0;
pub const BODY: f32 = 15.0;
pub const HEADING: f32 = 34.0;
pub const OVERLAY_MINI: f32 = 156.0;
pub const OVERLAY_WIDTH: f32 = 744.0;
pub const OVERLAY_COLLAPSED: f32 = 44.0;
pub const OVERLAY_EXPANDED: f32 = 354.0;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    Light,
    #[default]
    Dark,
}
impl Appearance {
    pub const ALL: [Self; 2] = [Self::Light, Self::Dark];
}
impl std::fmt::Display for Appearance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Light => "Light",
            Self::Dark => "Dark",
        })
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Hosts,
    Settings,
    Identity,
    Add,
    Details,
}
pub const NAVIGATION: [(Page, &str); 2] = [(Page::Hosts, "Hosts"), (Page::Settings, "Settings")];
pub const INPUTS: [&str; 3] = ["Off", "HID absolute", "HID relative"];
pub const DISPLAYS: [&str; 5] = [
    "Automatic",
    "Virtual stream size",
    "Physical",
    "Two virtual displays",
    "Three virtual displays",
];
pub fn display_mode(index: usize) -> Option<u8> {
    [0, 2, 3, 4, 5].get(index).copied()
}
pub fn display_label(mode: u8) -> &'static str {
    [0, 2, 3, 4, 5]
        .iter()
        .position(|v| *v == mode)
        .map_or("Automatic", |i| DISPLAYS[i])
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuChoice(pub Option<crate::connection_settings::GpuPreference>);
impl std::fmt::Display for GpuChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_ref().map_or("Automatic", |g| g.name.as_str()))
    }
}
pub fn encoder_choices(host: &Host) -> (Vec<GpuChoice>, GpuChoice) {
    gpu_choices(&host.gpus, host.encoder.as_ref())
}
pub fn gpu_choices(
    gpus: &[crate::connection_settings::GpuPreference],
    saved: Option<&crate::connection_settings::GpuPreference>,
) -> (Vec<GpuChoice>, GpuChoice) {
    let mut choices = vec![GpuChoice(None)];
    choices.extend(gpus.iter().cloned().map(|g| GpuChoice(Some(g))));
    let selected = GpuChoice(saved.map(|g| g.match_index(gpus).map_or(g, |i| &gpus[i]).clone()));
    if !choices.contains(&selected) {
        choices.push(selected.clone());
    }
    (choices, selected)
}
pub const DECODER_GPU: &str = "Decoder GPU · applies on next connection";
pub const VRR_HINT: &str =
    "Requires a VRR-compatible display. Screen tearing may occur on fixed-refresh displays.";
pub const ROUTES: &[&str] = network::Route::LABELS;
#[test]
fn independent_monitor_modes_follow_only_the_selected_output() -> Result<()> {
    let mut book = Book::default();
    let mut draft = VideoDraft::new(&book);
    assert_eq!(draft.resolution_options(0).1, "1920 × 1080");
    assert_eq!(draft.resolution_options(1).1, MIRROR);
    assert!(draft.select_size(3, FOLLOW).is_err());
    assert!(draft.select_size(1, "bad").is_err());
    draft.select_size(0, FOLLOW)?;
    draft.select_size(1, RESOLUTIONS[2])?;
    draft.select_size(2, FOLLOW)?;
    assert_eq!(draft.resolution_options(1).1, RESOLUTIONS[2]);
    assert!(draft.follows(2));
    assert_eq!(draft.resolution_options(2).1, FOLLOW);
    book.display_modes = draft.modes;
    book.validate()?;
    let restored: Book = serde_json::from_slice(&serde_json::to_vec(&book)?)?;
    let mut draft = VideoDraft::new(&restored);
    let panel = evoparseq_core::control::Panel::default();
    draft.monitors = [Some((1920, 1200)), None, Some((1280, 720))];
    draft.configure(&panel, 0)?;
    let (a, [b, c]) = panel.video_group().unwrap();
    assert_eq!(a.video.height, 1200);
    draft.observe_monitor(0, (1921, 1200), &panel, 0);
    assert_eq!(draft.monitors[0], Some((1920, 1200)));
    assert!(draft.unsupported[0].is_some());
    draft.observe_monitor(0, (1920, 1200), &panel, 0);
    assert!(draft.unsupported[0].is_none());
    draft.observe_monitor(2, (1920, 1080), &panel, 0);
    assert_eq!(panel.video_group().unwrap().1[1], (1920 << 16) | 1080);
    draft.observe_monitor(2, (1280, 720), &panel, 0);
    assert_eq!(panel.video_group().unwrap().1[1], (1280 << 16) | 720);
    let fps = std::mem::take(&mut draft.fps);
    draft.observe_monitor(2, (1920, 1080), &panel, 0);
    assert!(draft.unsupported[2].is_none());
    draft.fps = fps;
    assert_eq!(a.companion(b)?.video.width, 2560);
    assert_eq!(a.companion(c)?.video.width, 1280);
    draft.select_size(1, MIRROR)?;
    draft.select_size(0, RESOLUTIONS[1])?;
    draft.configure(&panel, 0)?;
    assert_eq!(panel.video_group().unwrap().1, [0, c]);
    draft.select_size(1, RESOLUTIONS[2])?;
    draft.select_codec(EVOHEVC);
    assert_eq!(draft.resolution_options(1).1, MIRROR);
    book.display_modes.0[0] = crate::model::ResolutionMode::Fixed(1920, 1080);
    assert!(book.validate().is_err());
    Ok(())
}
pub fn companion_label(mode: evoparseq_core::control::CompanionMode) -> String {
    let evoparseq_core::control::CompanionMode(_, applied, pending, rejected) = mode;
    let size = if applied == 0 {
        "N/A".into()
    } else {
        format!("{} × {}", applied >> 16, applied & 65535)
    };
    let suffix = if rejected {
        " · Rejected"
    } else if pending {
        " · Switching…"
    } else {
        ""
    };
    format!("Host mode · {size}{suffix}")
}
#[test]
fn secondary_status_reports_only_confirmed_dimensions() {
    use evoparseq_core::control::CompanionMode;
    let applied = (1920 << 16) | 1080;
    assert_eq!(
        companion_label(CompanionMode(applied, 0, true, false)),
        "Host mode · N/A · Switching…"
    );
    assert_eq!(
        companion_label(CompanionMode(0, applied, false, true)),
        "Host mode · 1920 × 1080 · Rejected"
    );
    assert_eq!(
        companion_label(CompanionMode(applied, applied, false, false)),
        "Host mode · 1920 × 1080"
    );
}
pub const FOLLOW: &str = "Follow monitor";
pub const MIRROR: &str = "Match display 1";
pub const RESOLUTIONS: [&str; 5] = [
    "1280 × 720",
    "1920 × 1080",
    "2560 × 1440",
    "3440 × 1440",
    "3840 × 2160",
];
pub const FRAME_RATES: [&str; 8] = ["24", "30", "60", "90", "120", "144", "165", "240"];
pub const BITRATES: [&str; 14] = [
    "5", "10", "15", "20", "30", "40", "50", "60", "75", "80", "100", "120", "150", "200",
];
/// Insets reserve the scrollbar lane outside all form controls.
pub const SCROLL_GUTTER: f32 = 22.;
/// Native border hit testing consumes logical desktop coordinates.
pub fn caption_hit(width: f32, point: (f32, f32)) -> bool {
    (120. ..width - 80.).contains(&point.0) && (7. ..CAPTION_HEIGHT).contains(&point.1)
}
pub const RESIZE_BORDER: f32 = 7.;

pub fn resize_edge(size: (f32, f32), point: (f32, f32), maximized: bool) -> Option<(i8, i8)> {
    let (w, h) = size;
    let (x, y) = point;
    if maximized || x < 0. || y < 0. || x >= w || y >= h {
        return None;
    }
    let axis = |v, limit| {
        if v < RESIZE_BORDER {
            -1
        } else if v >= limit - RESIZE_BORDER {
            1
        } else {
            0
        }
    };
    let edge = (axis(x, w), axis(y, h));
    (edge != (0, 0)).then_some(edge)
}
pub fn choices(presets: &[&str], current: &str) -> Vec<String> {
    let mut list: Vec<_> = presets.iter().map(|s| s.to_string()).collect();
    if !list.iter().any(|s| s == current) {
        list.push(current.to_string());
    }
    list
}
#[derive(Clone)]
pub struct VideoDraft {
    pub modes: crate::model::DisplayModes,
    pub selected_display: usize,
    pub monitors: [Option<(u32, u32)>; 3],
    pub unsupported: [Option<(u32, u32)>; 3],
    pub evohevc: bool,
    pub hdr: bool,
    pub ten_bit: bool,
    pub full_chroma: bool,
    pub codec: evoparseq_core::config::VideoCodec,
    pub width: String,
    pub height: String,
    pub fps: String,
    pub bitrate: String,
}
pub const EVOHEVC: &str = "HEVC · EvoHEVC (preview)";
pub fn compute_decoder(vendor: u32) -> Option<&'static str> {
    match vendor {
        0x1002 => Some("EvoHEVC · AMD + CPU CABAC"),
        0x8086 => Some("EvoHEVC · Intel + CPU CABAC"),
        _ => None,
    }
}
/// Return the adapter index and whether its output matches the stream monitor.
pub fn compute_adapter_index(
    candidates: impl IntoIterator<Item = (u32, bool)>,
) -> Option<(usize, bool)> {
    let mut first = None;
    for (index, (vendor, drives_monitor)) in candidates.into_iter().enumerate() {
        if compute_decoder(vendor).is_none() {
            continue;
        }
        if drives_monitor {
            return Some((index, true));
        }
        first.get_or_insert((index, false));
    }
    first
}
#[test]
fn compute_adapter_labels_match_the_device() {
    assert_eq!(compute_decoder(0x8086), Some("EvoHEVC · Intel + CPU CABAC"));
    assert_eq!(compute_decoder(0x1002), Some("EvoHEVC · AMD + CPU CABAC"));
    assert_eq!(compute_decoder(0x10de), None);
    assert_eq!(compute_decoder(0), None);
    assert_eq!(
        compute_adapter_index([(0x8086, false), (0x1002, true)]),
        Some((1, true))
    );
    assert_eq!(
        compute_adapter_index([(0x1002, false), (0x8086, true)]),
        Some((1, true))
    );
    assert_eq!(
        compute_adapter_index([(0x10de, true), (0x8086, false), (0x1002, false)]),
        Some((1, false))
    );
    assert_eq!(compute_adapter_index([(0x10de, true)]), None);
}
impl VideoDraft {
    pub fn direct_surface_candidate(&self) -> bool {
        !self.evohevc
            && (!self.full_chroma || (cfg!(target_os = "linux") && !self.hdr && !self.ten_bit))
    }

    pub fn bitrate_label(&self) -> &'static str {
        if self.evohevc {
            "Budget (Mbps)"
        } else {
            "Mbps"
        }
    }
    pub fn codec_label(&self) -> &'static str {
        if self.evohevc {
            EVOHEVC
        } else {
            self.codec.label()
        }
    }
    pub fn select_codec(&mut self, value: &str) {
        use evoparseq_core::config::VideoCodec;
        let compute = value == EVOHEVC;
        let selected = if compute {
            Some(VideoCodec::Hevc)
        } else {
            VideoCodec::ALL.into_iter().find(|c| c.label() == value)
        };
        let Some(codec) = selected else { return };
        self.evohevc = compute;
        self.codec = codec;
        if compute || codec != VideoCodec::Hevc {
            self.full_chroma = false;
        }
        if compute || codec == VideoCodec::H264 {
            self.hdr = false;
            self.ten_bit = false;
        }
        if compute {
            for mode in &mut self.modes.0 {
                if matches!(*mode,crate::model::ResolutionMode::Fixed(w,h) if !matches!((w,h),(1280,720)|(1920,1080)))
                {
                    *mode = Default::default();
                }
            }
        }
        if compute && !self.resolutions().contains(&self.resolution().as_str()) {
            self.width = "1920".into();
            self.height = "1080".into();
        }
    }
    pub fn resolutions(&self) -> &'static [&'static str] {
        if self.evohevc {
            &RESOLUTIONS[..2]
        } else {
            &RESOLUTIONS
        }
    }
    pub fn new(book: &Book) -> Self {
        Self {
            modes: book.display_modes,
            ..Self::from_video(book.video)
        }
    }
    pub fn from_video(video: evoparseq_core::config::Video) -> Self {
        Self {
            modes: Default::default(),
            selected_display: 0,
            monitors: Default::default(),
            unsupported: Default::default(),
            evohevc: video.evohevc,
            codec: video.codec,
            hdr: video.hdr,
            ten_bit: video.ten_bit,
            full_chroma: video.full_chroma,
            width: video.width.to_string(),
            height: video.height.to_string(),
            fps: video.fps.to_string(),
            bitrate: (video.bitrate / 1_000_000).to_string(),
        }
    }

    pub fn reconcile(&mut self, rows: &mut u32, panel: &evoparseq_core::control::Panel) {
        let Some(status) = panel.stats.lock().unwrap().as_ref().and_then(|s| s.video) else {
            return;
        };
        if !status.rejected || status.pending {
            return;
        }
        let (Some(request), Some(kept)) = (status.requested, status.applied) else {
            return;
        };
        if request == kept || *panel.video.lock().unwrap() != Some(request) {
            return;
        }
        // Retire this rejected request so that the same selection can be tried again.
        if panel.configure(kept).is_ok() {
            let modes = self.modes;
            *self = Self::from_video(kept.video);
            self.modes = modes;
            self.modes.0[0] = Default::default();
            *rows = kept.slice_rows;
        }
    }
    pub fn resolution_options(&self, index: usize) -> (Vec<String>, String) {
        use crate::model::ResolutionMode::*;
        let current = match self.modes.0[index] {
            Monitor => FOLLOW.into(),
            Fixed(w, h) => format!("{w} × {h}"),
            Shared if index > 0 => MIRROR.into(),
            Shared => self.resolution(),
        };
        let mut options = vec![FOLLOW.to_owned()];
        if index > 0 {
            options.push(MIRROR.to_owned());
        }
        options.extend(self.resolutions().iter().map(|s| s.to_string()));
        if !options.contains(&current) {
            options.push(current.clone());
        }
        (options, current)
    }
    pub fn select_size(&mut self, index: usize, value: &str) -> Result<()> {
        use crate::model::ResolutionMode::*;
        ensure!(index < 3, "Invalid display");
        let mode = match value {
            FOLLOW => Monitor,
            MIRROR if index > 0 => Shared,
            _ if index == 0 => {
                self.select_resolution(value)?;
                Shared
            }
            _ => {
                ensure!(self.resolutions().contains(&value), "Unknown resolution");
                let (w, h) = value.split_once(" × ").context("Invalid resolution")?;
                Fixed(w.parse()?, h.parse()?)
            }
        };
        self.monitors[index] = None;
        self.unsupported[index] = None;
        self.modes.0[index] = mode;
        Ok(())
    }
    pub fn observe_monitor(
        &mut self,
        index: usize,
        size: (u32, u32),
        panel: &evoparseq_core::control::Panel,
        rows: u32,
    ) {
        if !self.follows(index) {
            return;
        }
        self.unsupported[index] = None;
        if self.monitors[index] == Some(size) {
            return;
        }
        let Ok(mut video) = self.video() else { return };
        (video.width, video.height) = size;
        if video.validate().is_err() {
            self.unsupported[index] = Some(size);
            return;
        }
        let previous = self.monitors[index].replace(size);
        if self.configure(panel, rows).is_err() {
            self.monitors[index] = previous;
        }
    }
    pub fn follows(&self, index: usize) -> bool {
        self.modes.0[index] == crate::model::ResolutionMode::Monitor
    }
    pub fn configure(&self, panel: &evoparseq_core::control::Panel, rows: u32) -> Result<()> {
        use crate::model::ResolutionMode::*;
        let mut request = evoparseq_core::control::LiveVideo {
            video: self.video()?,
            slice_rows: rows,
        };
        if let (Monitor, Some((w, h))) = (self.modes.0[0], self.monitors[0]) {
            request.video.width = w;
            request.video.height = h;
        }
        let sizes = std::array::from_fn(|i| match self.modes.0[i + 1] {
            Shared => None,
            Fixed(w, h) => Some((w, h)),
            Monitor => self.monitors[i + 1],
        });
        panel.configure_group(request, sizes)
    }
    pub fn resolution(&self) -> String {
        format!("{} × {}", self.width, self.height)
    }
    pub fn select_resolution(&mut self, value: &str) -> Result<()> {
        ensure!(self.resolutions().contains(&value), "Unknown resolution");
        let (width, height) = value.split_once(" × ").context("Invalid resolution")?;
        self.width = width.into();
        self.height = height.into();
        Ok(())
    }
    pub fn video(&self) -> Result<evoparseq_core::config::Video> {
        evoparseq_core::config::Video {
            evohevc: self.evohevc,
            codec: self.codec,
            hdr: self.hdr,
            ten_bit: self.ten_bit,
            full_chroma: self.full_chroma,
            width: self
                .width
                .trim()
                .parse()
                .context("Enter a width in pixels")?,
            height: self
                .height
                .trim()
                .parse()
                .context("Enter a height in pixels")?,
            fps: self.fps.trim().parse().context("Enter a frame rate")?,
            bitrate: self
                .bitrate
                .trim()
                .parse::<u32>()
                .context("Enter a bitrate in Mbps")?
                .checked_mul(1_000_000)
                .context("Bitrate exceeds limits")?,
        }
        .validate()
    }
}
pub struct Editor {
    pub vrr: bool,
    pub zero_copy: bool,
    pub decoder: Option<crate::connection_settings::GpuPreference>,
    pub local_gpus: Vec<crate::connection_settings::GpuPreference>,
    pub controls: crate::session_controls::Controls,
    pub defaults: evoparseq_core::control::SessionDefaults,
    pub page: Page,
    pub selected: Option<usize>,
    pub name: String,
    pub key: String,
    pub video: VideoDraft,
    pub slice_rows: u32,
    pub network: network::Draft,
    pub error: Option<String>,
    pub settings_saved: bool,
}
impl Editor {
    pub fn new(book: &Book) -> Self {
        Self {
            zero_copy: book.zero_copy,
            vrr: book.vrr,
            decoder: book.decoder.clone(),
            local_gpus: Vec::new(),
            controls: book.controls,
            defaults: book.defaults,
            page: Page::Hosts,
            selected: None,
            name: String::new(),
            key: String::new(),
            video: VideoDraft::new(book),
            slice_rows: book.slice_rows,
            network: network::Draft::new(&book.network),
            error: None,
            settings_saved: false,
        }
    }
    pub fn add(&mut self, book: &Book) -> Result<Book> {
        let host = Host::new(&self.name, &self.key)?;
        let mut next = book.clone();
        next.add(host)?;
        Ok(next)
    }
    pub fn remove(&self, book: &Book) -> Result<Book> {
        let mut next = book.clone();
        ensure!(
            next.remove(self.selected.context("Select a saved computer")?),
            "Computer is no longer available"
        );
        Ok(next)
    }
    pub fn save_label(&self) -> &'static str {
        if self.settings_saved {
            "Saved"
        } else {
            "Save settings"
        }
    }
    pub fn settings(
        &mut self,
        book: &Book,
        protect: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<Book> {
        let mut next = book.clone();
        next.zero_copy = self.zero_copy && self.video.direct_surface_candidate();
        next.vrr = self.vrr;
        next.display_modes = self.video.modes;
        next.decoder = self.decoder.clone();
        next.video = self.video.video()?;
        next.slice_rows = self.slice_rows;
        next.defaults = self.defaults;
        next.controls = self.controls;
        let draft = std::mem::replace(&mut self.network, network::Draft::new(&book.network));
        next.network = book.network.updated(draft, protect)?;
        next.validate()?;
        Ok(next)
    }
}
/// Keep compact controls translucent while retaining legible expanded controls.
pub const fn overlay_opacity(collapsed: bool) -> u8 {
    if collapsed {
        144
    } else {
        245
    }
}
/// Keep the clickable overlay origin inside the current video client bounds.
pub fn overlay_position(
    bounds: (i32, i32, i32, i32),
    size: (i32, i32),
    requested: (i32, i32),
) -> (i32, i32) {
    let (left, top, width, height) = bounds;
    let right = left.saturating_add(width.saturating_sub(size.0).max(0));
    let bottom = top.saturating_add(height.saturating_sub(size.1).max(0));
    (
        requested.0.clamp(left, right),
        requested.1.clamp(top, bottom),
    )
}
pub fn compact_key(key: &str) -> String {
    if key.chars().count() <= 13 {
        return key.into();
    }
    let end: String = key
        .chars()
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{}…{end}", key.chars().take(5).collect::<String>())
}
pub fn short_key(key: &str) -> String {
    if key.len() <= 26 {
        return key.into();
    }
    let start: String = key.chars().take(12).collect();
    let end: String = key
        .chars()
        .rev()
        .take(10)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{start}…{end}")
}
/// Windows UI rendering uses the supported DX12 backend unless explicitly overridden.
pub fn renderer_default(has_override: bool) -> Option<&'static str> {
    if has_override {
        None
    } else {
        Some("dx12")
    }
}
pub fn overlay_dimensions(expanded: bool, compact: bool) -> (f32, f32) {
    if compact && !expanded {
        (OVERLAY_MINI, OVERLAY_COLLAPSED)
    } else {
        overlay_size(expanded)
    }
}
pub fn overlay_size(expanded: bool) -> (f32, f32) {
    (
        if expanded { 404. } else { OVERLAY_WIDTH },
        if expanded {
            OVERLAY_EXPANDED
        } else {
            OVERLAY_COLLAPSED
        },
    )
}
#[test]
fn direct_surfaces_exclude_conversion_and_unsupported_profiles() {
    let mut draft = VideoDraft::from_video(Default::default());
    for codec in ["AV1", "H.264", EVOHEVC, "HEVC"] {
        draft.select_codec(codec);
        assert_eq!(draft.direct_surface_candidate(), codec != EVOHEVC);
    }
    // Both eligible bit depths are checked on actual surfaces in direct_output.
    draft.full_chroma = true;
    assert_eq!(draft.direct_surface_candidate(), cfg!(target_os = "linux"));
    draft.ten_bit = true;
    assert!(!draft.direct_surface_candidate());
}
#[test]
fn compute_is_an_explicit_profile_and_never_changes_regular_hevc() {
    let mut draft = VideoDraft::from_video(Default::default());
    draft.select_resolution(RESOLUTIONS[4]).unwrap();
    draft.hdr = true;
    draft.ten_bit = true;
    draft.select_codec(EVOHEVC);
    assert_eq!(draft.codec_label(), EVOHEVC);
    assert!(draft.video().unwrap().evohevc);
    assert_eq!(draft.bitrate_label(), "Budget (Mbps)");
    for mbps in [60, 75, 80, 100, 120, 150, 200] {
        draft.bitrate = mbps.to_string();
        assert!(BITRATES.contains(&draft.bitrate.as_str()));
        let video = draft.video().unwrap();
        assert_eq!(video.bitrate, mbps * 1_000_000);
        assert!(video.evohevc);
        assert_eq!(VideoDraft::from_video(video).bitrate, draft.bitrate);
    }
    assert!(draft.select_resolution(RESOLUTIONS[2]).is_err());
    draft.select_resolution(RESOLUTIONS[0]).unwrap();
    let mut draft = VideoDraft::from_video(draft.video().unwrap());
    assert_eq!(draft.codec_label(), EVOHEVC);
    draft.select_codec("HEVC");
    assert!(!draft.video().unwrap().evohevc);
    assert_eq!(draft.bitrate_label(), "Mbps");
    assert_eq!(draft.codec_label(), "HEVC");
    draft.select_resolution(RESOLUTIONS[2]).unwrap();
    draft.select_codec("AV1");
    assert_eq!(draft.codec_label(), "AV1");
}
#[cfg(test)]
mod tests {
    use super::*;
    // Each bit represents a stored request, before the GUI normalizes conflicts.
    // 1 = explicit 10-bit, 2 = HDR, 4 = full chroma, 8 = direct presentation.
    // These are policy tests. Actual surface support is checked at stream start.
    #[test]
    fn desktop_video_switch_matrix() {
        let book = Book::default();
        for (codec, accepted, direct) in [
            ("H.264", &[0u8][..], &[0u8][..]),
            ("HEVC", &[0, 1, 2, 3, 4, 5, 6, 7][..], &[0, 1, 2, 3][..]),
            ("AV1", &[0, 1, 2, 3][..], &[0, 1, 2, 3][..]),
            (EVOHEVC, &[0][..], &[][..]),
        ] {
            for mask in 0u8..16 {
                let mut edit = Editor::new(&book);
                edit.video.select_codec(codec);
                assert_eq!(edit.video.codec_label(), codec);
                edit.video.width = "1920".into();
                edit.video.height = "1080".into();
                edit.video.ten_bit = mask & 1 != 0;
                edit.video.hdr = mask & 2 != 0;
                edit.video.full_chroma = mask & 4 != 0;
                edit.zero_copy = mask & 8 != 0;
                let saved = edit.settings(&book, |_| panic!("no credentials in fixture"));
                let flags = mask & 7;
                assert_eq!(
                    saved.is_ok(),
                    accepted.contains(&flags),
                    "{codec} {mask:04b}"
                );
                if let Ok(saved) = saved {
                    let restored = Editor::new(&saved);
                    assert_eq!(restored.video.codec_label(), codec);
                    assert_eq!(saved.video.is_10bit(), flags & 3 != 0);
                    let video = restored.video.video().unwrap();
                    let depth = if flags & 3 != 0 { 10 } else { 8 };
                    let chroma = if flags & 4 != 0 { 3 } else { 1 };
                    assert!(video.matches_samples(depth, chroma));
                    assert!(!video.matches_samples(18 - depth, chroma));
                    assert!(!video.matches_samples(depth, 4 - chroma));
                    assert_eq!(restored.video.hdr, flags & 2 != 0);
                    assert_eq!(restored.video.ten_bit, flags & 1 != 0);
                    assert_eq!(restored.video.full_chroma, flags & 4 != 0);
                    assert_eq!(
                        restored.zero_copy,
                        mask & 8 != 0
                            && (direct.contains(&flags)
                                || (cfg!(target_os = "linux") && codec == "HEVC" && flags == 4)),
                        "{codec} {mask:04b}"
                    );
                }
            }
        }
    }

    #[test]
    fn display_choices_keep_stable_ids_without_a_fixed_720p_mode() {
        assert_eq!(
            DISPLAYS,
            [
                "Automatic",
                "Virtual stream size",
                "Physical",
                "Two virtual displays",
                "Three virtual displays"
            ]
        );
        for (index, mode) in [0, 2, 3, 4, 5].into_iter().enumerate() {
            assert_eq!(display_mode(index), Some(mode));
            assert_eq!(display_label(mode), DISPLAYS[index]);
        }
        assert_eq!(display_mode(5), None);
        assert_eq!(display_label(255), "Automatic");
        assert_eq!(INPUTS, ["Off", "HID absolute", "HID relative"]);
    }
    #[test]
    fn overlay_origins_remain_reachable_after_folding_dragging_and_resize() {
        assert_eq!(overlay_opacity(true), 144);
        assert_eq!(overlay_opacity(false), 245);
        assert_eq!(
            overlay_position((-500, 100, 1200, 700), (744, 50), (-900, 999)),
            (-500, 750)
        );
        assert_eq!(
            overlay_position((-500, 100, 1200, 700), (64, 50), (900, -100)),
            (636, 100)
        );
        assert_eq!(
            overlay_position((0, 0, 300, 200), (744, 50), (-222, 18)),
            (0, 18)
        );
        assert_eq!(
            overlay_position((0, 0, 1200, 700), (744, 50), (0, 18)),
            (0, 18)
        );
    }
    #[test]
    fn themes_geometry_and_unknown_key_are_shared() {
        assert_eq!(renderer_default(false), Some("dx12"));
        assert_eq!(renderer_default(true), None);
        assert_eq!(Appearance::default(), Appearance::Dark);
        for t in Appearance::ALL {
            assert_eq!(
                serde_json::from_str::<Appearance>(&serde_json::to_string(&t).unwrap()).unwrap(),
                t
            );
            assert!(!t.to_string().is_empty());
        }
        assert_eq!(overlay_size(false), (744., 44.));
        assert_eq!(overlay_size(true), (404., 354.));
        assert_eq!(short_key("N/A"), "N/A");
        assert!(short_key(&"a".repeat(64)).contains('…'));
        assert!(NAVIGATION.iter().all(|(_, label)| !label.is_empty()));
    }
    #[test]
    fn border_hit_testing_presets_and_form_scroll_lane_are_bounded() {
        for (point, expected) in [
            ((0., 0.), Some((-1, -1))),
            ((500., 0.), Some((0, -1))),
            ((999., 0.), Some((1, -1))),
            ((0., 250.), Some((-1, 0))),
            ((999., 250.), Some((1, 0))),
            ((0., 499.), Some((-1, 1))),
            ((500., 499.), Some((0, 1))),
            ((999., 499.), Some((1, 1))),
            ((500., 250.), None),
            ((-1., 0.), None),
            ((1000., 0.), None),
            ((0., -1.), None),
            ((0., 500.), None),
        ] {
            assert_eq!(resize_edge((1000., 500.), point, false), expected);
            assert_eq!(resize_edge((1000., 500.), point, true), None);
        }
        assert!(caption_hit(1000., (250., 30.)));
        for (i, x) in [26., 50., 74.].iter().enumerate() {
            assert_eq!(caption_button((*x, CAPTION_CENTER)), Some(i));
        }
        assert_eq!(caption_button((120., CAPTION_CENTER)), None);
        assert_eq!(caption_button((26., 60.)), None);
        for p in [(40., 30.), (950., 30.), (250., 100.)] {
            assert!(!caption_hit(1000., p));
        }
        let book = Book::default();
        let mut draft = VideoDraft::new(&book);
        for size in RESOLUTIONS {
            draft.select_resolution(size).unwrap();
            assert_eq!(draft.resolution(), size);
            for fps in FRAME_RATES {
                draft.fps = fps.into();
                draft.video().unwrap();
            }
            for bitrate in BITRATES {
                draft.bitrate = bitrate.into();
                draft.video().unwrap();
            }
        }
        let old = draft.resolution();
        assert!(draft.select_resolution("bad").is_err());
        assert_eq!(draft.resolution(), old);
        assert_eq!(choices(&FRAME_RATES, "60").len(), FRAME_RATES.len());
        assert_eq!(choices(&FRAME_RATES, "75").last().unwrap(), "75");
        assert_eq!(NAVIGATION.len(), 2);
        assert!((0..INPUTS.len()).all(|i| crate::presentation::input_mode(i) != Some(1)));
    }
    #[test]
    fn edits_validate_and_do_not_mutate_saved_settings_on_failure() {
        let mut book = Book::default();
        let mut edit = Editor::new(&book);
        assert!(edit.add(&book).is_err());
        assert!(edit.remove(&book).is_err());
        edit.name = "Studio".into();
        edit.key = nostr::prelude::Keys::generate().public_key().to_hex();
        let added = edit.add(&book).unwrap();
        assert_eq!(added.hosts.len(), 1);
        assert!(book.hosts.is_empty());
        edit.selected = Some(0);
        assert!(edit.remove(&added).unwrap().hosts.is_empty());
        assert!(edit.add(&added).is_err());
        edit.selected = Some(99);
        assert!(edit.remove(&added).is_err());
        edit.video.width = "bad".into();
        assert!(edit
            .settings(&book, |_| panic!("invalid video must not protect"))
            .is_err());
        edit.video = VideoDraft::new(&book);
        edit.video.width = "101".into();
        assert!(edit.video.video().is_err());
        edit.video = VideoDraft::new(&book);
        edit.video.bitrate = u32::MAX.to_string();
        assert!(edit.video.video().is_err());
        edit.video = VideoDraft::new(&book);
        edit.video.fps = "0".into();
        assert!(edit.video.video().is_err());
        edit.video = VideoDraft::new(&book);
        edit.network.route = network::Route::TurnTls;
        assert!(edit.settings(&book, |_| Ok(vec![1])).is_err());
        edit.network = network::Draft::new(&book.network);
        edit.video.fps = "120".into();
        book = edit
            .settings(&book, |_| panic!("blank token must stay unchanged"))
            .unwrap();
        assert_eq!(book.video.fps, 120);
    }
}
