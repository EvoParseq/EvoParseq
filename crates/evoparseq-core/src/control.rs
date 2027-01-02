//! Session-scoped desired state, authenticated inside DTLS. No OS handles on wire.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::Mutex};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    pub input: bool,
    pub audio: bool,
    pub display: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub input: u8,
    pub display: u8,
    pub audio: bool,
    pub codec: crate::audio::Codec,
    pub buttons: u8,
    pub keys: [u8; 32],
    pub x: u16,
    pub y: u16,
    pub wheel: i16,
    /// Local desired-state metadata; encode resolves it through the existing
    /// absolute wire mode without replacing cumulative raw relative counters.
    pub desktop_pointer: Option<[u16; 2]>,
}
pub const ABSOLUTE: u8 = 3;
pub const RELATIVE: u8 = 4;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionDefaults {
    pub input: u8,
    pub display: u8,
    pub audio: bool,
    pub codec: crate::audio::Codec,
}
impl Default for SessionDefaults {
    fn default() -> Self {
        Self {
            input: ABSOLUTE,
            display: 0,
            audio: false,
            codec: Default::default(),
        }
    }
}
impl SessionDefaults {
    pub fn state(self) -> State {
        State {
            input: self.input,
            display: self.display,
            audio: self.audio,
            codec: self.codec,
            ..Default::default()
        }
    }
    pub fn validate(self) -> Result<()> {
        State::decode(&self.state().encode())?;
        Ok(())
    }
}
/// A separate, versioned control message keeps pointer snapshots small. The
/// selected GPU is fixed for the session and is negotiated during Connect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "[u32; 5]", into = "[u32; 5]")]
pub struct LiveVideo {
    pub video: crate::config::Video,
    pub slice_rows: u32,
}
impl From<LiveVideo> for [u32; 5] {
    fn from(v: LiveVideo) -> Self {
        [
            v.video.width,
            v.video.height,
            v.video.fps,
            v.video.bitrate,
            v.format_word(),
        ]
    }
}
// Legacy peers reject the unknown high codec word instead of sending
// an incompatible HEVC profile. Standard codec words remain unchanged.
const EVOHEVC_FLAG: u32 = 1 << 24;
impl TryFrom<[u32; 5]> for LiveVideo {
    type Error = anyhow::Error;
    fn try_from(v: [u32; 5]) -> Result<Self> {
        Self {
            video: crate::config::Video {
                evohevc: v[4] & EVOHEVC_FLAG != 0,
                codec: crate::config::VideoCodec::from_id(1 + ((v[4] & !EVOHEVC_FLAG) >> 16))?,
                ten_bit: v[4] & 0x2000 != 0,
                hdr: v[4] & 0x8000 != 0,
                full_chroma: v[4] & 0x4000 != 0,
                width: v[0],
                height: v[1],
                fps: v[2],
                bitrate: v[3],
            },
            slice_rows: v[4] & 0x1fff,
        }
        .validate()
    }
}
#[test]
fn compute_profile_requires_explicit_compatible_format() {
    use crate::config::{Video, VideoCodec};
    let mut v = Video {
        codec: VideoCodec::Hevc,
        evohevc: true,
        ..Default::default()
    };
    for (width, height) in [(1280, 720), (1920, 1080)] {
        v.width = width;
        v.height = height;
        let live = LiveVideo {
            video: v,
            slice_rows: 0,
        };
        assert_eq!(LiveVideo::decode(&live.encode().unwrap()).unwrap(), live);
        let mut words = <[u32; 5]>::from(live);
        assert!(VideoCodec::from_id(1 + (words[4] >> 16)).is_err());
        words[4] &= !EVOHEVC_FLAG;
        assert!(!LiveVideo::try_from(words).unwrap().video.evohevc);
    }
    for bad in [
        Video { hdr: true, ..v },
        Video { ten_bit: true, ..v },
        Video {
            full_chroma: true,
            ..v
        },
        Video {
            codec: VideoCodec::Av1,
            ..v
        },
        Video { width: 2560, ..v },
    ] {
        assert!(bad.validate().is_err());
    }
}
#[test]
fn sdr_depth_roundtrips_independently_of_hdr() {
    use crate::config::{EncoderIssue, Video, VideoCodec};
    for codec in VideoCodec::ALL {
        let video = Video {
            codec,
            ten_bit: true,
            ..Default::default()
        };
        assert!(video.is_10bit());
        let full = Video {
            full_chroma: true,
            ..video
        };
        assert_eq!(full.validate().is_ok(), codec == VideoCodec::Hevc);
        if codec == VideoCodec::Hevc {
            let live = LiveVideo {
                video: full,
                slice_rows: 0,
            };
            assert_eq!(LiveVideo::decode(&live.encode().unwrap()).unwrap(), live);
        }
        assert!(Video {
            hdr: true,
            ten_bit: false,
            ..video
        }
        .is_10bit());
        assert_eq!(EncoderIssue::startup(video, true), EncoderIssue::TenBit);
        let live = LiveVideo {
            video,
            slice_rows: 0,
        };
        let decoded = LiveVideo::try_from(<[u32; 5]>::from(live));
        if codec == VideoCodec::H264 {
            assert!(decoded.is_err())
        } else {
            assert_eq!(decoded.unwrap(), live)
        }
    }
}
impl LiveVideo {
    pub fn packed_size(self) -> u32 {
        (self.video.width << 16) | self.video.height
    }
    pub fn companion(self, size: u32) -> Result<Self> {
        if size == 0 {
            return Ok(self);
        }
        let mut child = self;
        child.video.width = size >> 16;
        child.video.height = size & 65535;
        child.validate()
    }
    // The low 13 bits hold rows. Zero high bits preserve H.264 ECF1 packets.
    fn format_word(self) -> u32 {
        ((self.video.codec as u32 - 1) << 16)
            | (u32::from(self.video.evohevc) * EVOHEVC_FLAG)
            | (u32::from(self.video.ten_bit) << 13)
            | (u32::from(self.video.hdr) << 15)
            | (u32::from(self.video.full_chroma) << 14)
            | self.slice_rows
    }
    pub fn validate(self) -> Result<Self> {
        self.video.validate()?;
        ensure!(
            self.slice_rows <= self.video.height.div_ceil(16),
            "too many macroblock rows"
        );
        Ok(self)
    }
    pub fn encode(self) -> Result<[u8; 24]> {
        self.validate()?;
        let mut bytes = [0; 24];
        bytes[..4].copy_from_slice(b"ECF1");
        for (i, value) in <[u32; 5]>::from(self).into_iter().enumerate() {
            bytes[4 + i * 4..8 + i * 4].copy_from_slice(&value.to_be_bytes());
        }
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() == 24 && &bytes[..4] == b"ECF1",
            "invalid video configuration message"
        );
        let n = |i| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        Self::try_from([n(4), n(8), n(12), n(16), n(20)])
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoStatus {
    pub requested: Option<LiveVideo>,
    pub applied: Option<LiveVideo>,
    pub rejected: bool,
    pub pending: bool,
}
impl State {
    pub fn release(&mut self) {
        self.desktop_pointer = None;
        if self.input == ABSOLUTE {
            self.x = 0;
            self.y = 0;
        }
        self.keys = [0; 32];
        self.buttons = 0;
    }
    pub fn key(&mut self, index: usize, down: bool) {
        if index >= 256 {
            return;
        }
        let mask = 1 << (index % 8);
        if down {
            self.keys[index / 8] |= mask
        } else {
            self.keys[index / 8] &= !mask
        }
    }
    pub fn pressed(&self, index: usize) -> bool {
        index < 256 && self.keys[index / 8] & (1 << (index % 8)) != 0
    }
    /// A visible desktop pointer uses exact normalized coordinates; hidden
    /// game cursors retain raw relative counters and the requested UI mode.
    pub fn wire_state(mut self) -> Self {
        if self.input == RELATIVE {
            if let Some([x, y]) = self.desktop_pointer {
                self.input = ABSOLUTE;
                if x != 0 && y != 0 {
                    self.x = x;
                    self.y = y;
                } else {
                    self.x = 0;
                    self.y = 0;
                    self.buttons = 0;
                }
            }
        }
        self.desktop_pointer = None;
        self
    }
    pub fn encode(self) -> [u8; 42] {
        self.encode_cadence(false)
    }
    pub fn encode_cadence(self, fixed: bool) -> [u8; 42] {
        let state = self.wire_state();
        let mut b = [0; 42];
        b[..4].copy_from_slice(&[
            state.input,
            state.display,
            u8::from(state.audio) | ((state.codec as u8) << 1) | (u8::from(fixed) << 7),
            state.buttons,
        ]);
        b[4..36].copy_from_slice(&state.keys);
        b[36..38].copy_from_slice(&state.x.to_be_bytes());
        b[38..40].copy_from_slice(&state.y.to_be_bytes());
        b[40..].copy_from_slice(&state.wheel.to_be_bytes());
        b
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        ensure!(
            b.len() == 42
                && matches!(b[0], 0 | ABSOLUTE | RELATIVE)
                && matches!(b[1], 0 | 2..=5)
                && b[2] & 0x7f <= 3
                && b[3] < 8,
            "invalid controls"
        );
        let x = u16::from_be_bytes(b[36..38].try_into()?);
        let y = u16::from_be_bytes(b[38..40].try_into()?);
        if b[0] == ABSOLUTE {
            ensure!(
                (x != 0 && y != 0) || (x == 0 && y == 0 && b[3] == 0),
                "invalid pointer position"
            );
        }
        Ok(Self {
            input: b[0],
            display: b[1],
            audio: b[2] & 1 != 0,
            codec: crate::audio::Codec::from_id((b[2] & 0x7f) >> 1)?,
            buttons: b[3],
            keys: b[4..36].try_into()?,
            x,
            y,
            wheel: i16::from_be_bytes(b[40..].try_into()?),
            desktop_pointer: None,
        })
    }
    pub fn allowed(mut self, p: Permissions) -> Self {
        if !p.input {
            self.input = 0;
        }
        if self.input == 0 {
            self.release();
            self.x = 0;
            self.y = 0;
            self.wheel = 0;
        }
        if !p.display {
            self.display = 0;
        }
        self.audio &= p.audio;
        self
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputHealth {
    pub failures: u64,
    pub recoveries: u64,
}
#[cfg(any(feature = "devices", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputEvent {
    None,
    OpenFailed,
    SyncFailed,
    Recovered,
}
#[cfg(any(feature = "devices", test))]
pub(crate) struct InputSession<D> {
    pub device: Option<D>,
    mode: u8,
    retry_at: u64,
    failed: bool,
}
#[cfg(any(feature = "devices", test))]
impl<D> Default for InputSession<D> {
    fn default() -> Self {
        Self {
            device: None,
            mode: 0,
            retry_at: 0,
            failed: false,
        }
    }
}
#[cfg(any(feature = "devices", test))]
impl<D> InputSession<D> {
    pub fn apply(
        &mut self,
        state: State,
        now: u64,
        open: impl FnOnce(State) -> Result<D>,
        sync: impl FnOnce(&mut D, State) -> Result<()>,
    ) -> InputEvent {
        let family = |mode| if mode == RELATIVE { ABSOLUTE } else { mode };
        if family(state.input) != family(self.mode) {
            self.device.take();
            self.retry_at = now;
            self.failed = false;
        }
        self.mode = state.input;
        if self.mode == 0 {
            return InputEvent::None;
        }
        if self.device.is_none() {
            if now < self.retry_at {
                return InputEvent::None;
            }
            match open(state) {
                Ok(device) => self.device = Some(device),
                Err(_) => {
                    self.retry_at = now.saturating_add(250_000);
                    self.failed = true;
                    return InputEvent::OpenFailed;
                }
            }
        }
        if sync(self.device.as_mut().unwrap(), state).is_err() {
            self.device.take();
            self.retry_at = now.saturating_add(250_000);
            self.failed = true;
            return InputEvent::SyncFailed;
        }
        if self.failed {
            self.failed = false;
            InputEvent::Recovered
        } else {
            InputEvent::None
        }
    }
}
/// First-frame progress reported by the host; absent means unmeasured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureStage {
    Preparing,
    WaitingDesktop,
    Captured,
    #[serde(other)]
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureHealth {
    pub stage: CaptureStage,
    pub timeouts: u32,
}
/// Compact acknowledgement inside the existing bounded host report.
/// Requested size, applied size (zero means unavailable), pending, rejected.
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CompanionMode(pub u32, pub u32, pub bool, pub bool);
impl CompanionMode {
    pub fn settled(self, expected: u32) -> bool {
        let Self(requested, applied, pending, rejected) = self;
        requested == expected && !pending && (rejected || applied == expected && applied != 0)
    }
}
#[test]
fn companion_ack_requires_final_result_for_this_request() {
    let size = (1280 << 16) | 720;
    assert!(!CompanionMode(size, size, true, false).settled(size));
    assert!(!CompanionMode(size, 0, false, false).settled(size));
    assert!(!CompanionMode(size, size + 2, false, false).settled(size));
    assert!(!CompanionMode(size + 2, size, false, true).settled(size));
    assert!(CompanionMode(size, size, false, false).settled(size));
    assert!(CompanionMode(size, 0, false, true).settled(size));
}
impl From<VideoStatus> for CompanionMode {
    fn from(s: VideoStatus) -> Self {
        Self(
            s.requested.map_or(0, LiveVideo::packed_size),
            s.applied.map_or(0, LiveVideo::packed_size),
            s.pending,
            s.rejected,
        )
    }
}
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Stats {
    #[serde(skip)]
    pub fixed_fps: Option<bool>,
    #[serde(default, rename = "p1", skip_serializing_if = "Option::is_none")]
    pub pad_protocol: Option<bool>,
    /// Each u16 contains two 8-bit motor amplitudes.
    #[serde(default, rename = "gp", skip_serializing_if = "Option::is_none")]
    pub motors: Option<crate::gamepad::Motors>,
    #[serde(default, rename = "l", skip_serializing_if = "Option::is_none")]
    pub load: Option<crate::load::Load>,
    /// Transport metadata carried in the host status header only.
    #[serde(skip)]
    pub host_probe: Option<bool>,
    /// Local context only. A hidden plane during an absolute drag is not a camera request.
    #[serde(skip)]
    pub hidden_during_drag: bool,
    #[serde(default, rename = "ch")]
    pub capture_health: Option<CaptureHealth>,
    #[serde(default)]
    #[serde(rename = "ac")]
    pub audio_codec: Option<crate::audio::Codec>,
    #[serde(default)]
    #[serde(rename = "v")]
    pub video: Option<VideoStatus>,
    // Presence advertises support for independently sized companion streams.
    #[serde(default, rename = "sz", skip_serializing_if = "Option::is_none")]
    pub companion_sizes: Option<[CompanionMode; 2]>,
    #[serde(default)]
    #[serde(rename = "g")]
    pub encoder: Option<u64>,
    #[serde(default)]
    #[serde(rename = "k")]
    pub cursor: Option<u8>,
    #[serde(default, rename = "cs")]
    pub cursor_shape: Option<u8>,
    #[serde(default, rename = "ci")]
    pub cursor_revision: Option<u32>,
    #[serde(default, rename = "cp")]
    pub cursor_position: Option<[u16; 2]>,
    #[serde(default, rename = "ce")]
    pub cursor_embedded: Option<bool>,
    #[serde(default)]
    #[serde(rename = "h")]
    pub input_health: Option<InputHealth>,
    #[serde(rename = "b")]
    pub bitrate: u32,
    #[serde(rename = "r")]
    pub rtt_us: Option<u64>,
    #[serde(rename = "j")]
    pub jitter_us: Option<u64>,
    #[serde(rename = "c")]
    pub capture_us: Option<u64>,
    #[serde(rename = "e")]
    pub encode_us: Option<u64>,
    #[serde(rename = "p")]
    pub parity: u64,
    #[serde(rename = "t")]
    pub retries: u64,
    #[serde(rename = "i")]
    pub input: u8,
    #[serde(rename = "d")]
    pub display: u8,
    #[serde(rename = "a")]
    pub audio: bool,
    #[serde(rename = "q")]
    pub permissions: [bool; 3],
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
pub(crate) fn status_bytes(report: &Stats) -> Result<Vec<u8>> {
    const LIMIT: usize = 544;
    let mut bytes = serde_json::to_vec(report)?;
    if bytes.len() <= LIMIT {
        return Ok(bytes);
    }
    // Use the same allocation on the exceptional compact path. Preserve
    // motor stops and permission state even for worst-case counters.
    let mut essential = report.clone();
    for step in 0..5 {
        match step {
            0 => essential.load = None,
            1 => {
                essential.capture_health = None;
                essential.input_health = None;
            }
            2 => {
                essential.capture_us = None;
                essential.encode_us = None;
            }
            3 => {
                essential.rtt_us = None;
                essential.jitter_us = None;
                essential.encoder = None;
            }
            _ => {
                essential.video = None;
                essential.audio_codec = None;
            }
        }
        bytes.clear();
        serde_json::to_writer(&mut bytes, &essential)?;
        if bytes.len() <= LIMIT {
            return Ok(bytes);
        }
    }
    // A future optional field must not make every status update fail.
    let minimal = Stats {
        input: report.input,
        display: report.display,
        audio: report.audio,
        permissions: report.permissions,
        pad_protocol: report.pad_protocol,
        motors: report.motors,
        bitrate: report.bitrate,
        parity: report.parity,
        retries: report.retries,
        ..Default::default()
    };
    bytes.clear();
    serde_json::to_writer(&mut bytes, &minimal)?;
    anyhow::ensure!(bytes.len() <= LIMIT, "minimal status exceeds wire limit");
    Ok(bytes)
}
/// Metadata on the existing bounded queue, not another event queue.
#[derive(Clone, Copy)]
pub(crate) struct QueuedState {
    pub(crate) state: State,
    edge: bool,
}
impl QueuedState {
    pub(crate) fn new(state: State, edge: bool) -> Self {
        Self { state, edge }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct IcePath {
    pub mapped: Option<&'static str>,
    pub local: webrtc_ice::candidate::CandidateType,
    pub remote: webrtc_ice::candidate::CandidateType,
    pub predicted: bool,
    pub ipv6: bool,
}
impl IcePath {
    pub fn method(self, host_probe: Option<bool>) -> &'static str {
        use webrtc_ice::candidate::CandidateType::*;
        match (self.local, self.remote) {
            (Relay, _) | (_, Relay) => "TURN",
            (Unspecified, _) | (_, Unspecified) => "N/A",
            _ if self.predicted || host_probe == Some(true) => "Predicted port",
            _ if self.mapped.is_some() => self.mapped.unwrap_or("N/A"),
            (Host, Host) => "Host ↔ Host",
            (PeerReflexive, _) | (_, PeerReflexive) => "Peer-reflexive",
            _ => "STUN mapping",
        }
    }
    pub fn pair(self) -> String {
        format!(
            "{} → {} · {}",
            self.local,
            self.remote,
            if self.ipv6 { "IPv6" } else { "IPv4" }
        )
    }
}
pub type RelayNodes = std::collections::HashMap<u64, Vec<String>>;
/// A fresh allocation per authenticated connection isolates delayed UI lookups.
#[derive(Default)]
pub struct RelayDirectory {
    pub nodes: std::sync::OnceLock<RelayNodes>,
    pub retry_after: Mutex<Option<std::time::Instant>>,
    pub names: std::sync::OnceLock<std::collections::HashMap<u64, String>>,
}
/// Local discovery evidence only. Never used to select a transport or bitrate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailcatStatus {
    pub region_id: Option<u64>,
    pub method: &'static str,
    pub detail_label: &'static str,
    pub detail: String,
    pub updated: std::time::Instant,
}
#[derive(Default)]
pub struct Panel {
    pub local_audio: LocalAudio,
    pub fixed_fps: std::sync::atomic::AtomicBool,
    pub pads: Mutex<crate::gamepad::Pads>,
    pub pads_changed: tokio::sync::Notify,
    pub pad_status: Mutex<Option<crate::gamepad::Status>>,
    pub client_load: crate::load::Latest,
    pub host_load: crate::load::Latest,
    pub av1_resync: tokio::sync::Notify,
    pub av1_damage: tokio::sync::Notify,
    pub av1_major_damage: std::sync::atomic::AtomicBool,
    pub split_picture: std::sync::atomic::AtomicBool,
    pub split_after_encode: std::sync::atomic::AtomicBool,
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
    pub(crate) clipboard: crate::clipboard::Commands,
    #[cfg(all(target_os = "linux", feature = "linux-client"))]
    pub desktop: std::sync::OnceLock<std::sync::Arc<dyn crate::clipboard::Desktop + Sync>>,
    pub synchronizing: std::sync::atomic::AtomicBool,
    pub playout: Mutex<crate::audio::Playout>,
    pub video: Mutex<Option<LiveVideo>>,
    companion_sizes: Mutex<[u32; 2]>,
    pub gpus: Mutex<Option<Vec<crate::connection_settings::GpuPreference>>>,
    input_denied: std::sync::atomic::AtomicBool,
    capture_revoked: std::sync::atomic::AtomicBool,
    pub absolute: std::sync::atomic::AtomicBool,
    pub multiple_displays: std::sync::atomic::AtomicBool,
    pub(crate) inner: Mutex<(State, VecDeque<QueuedState>)>,
    wheel_remainder: Mutex<i32>,
    pub(crate) wake: tokio::sync::Notify,
    pub stats: Mutex<Option<Stats>>,
    pub cursor_image: Mutex<Option<(u32, crate::cursor_image::Image)>>,
    pub cursor_ack: std::sync::atomic::AtomicU32,
    pub route: Mutex<String>,
    pub tailcat: Mutex<Option<TailcatStatus>>,
    pub tailcat_directory: Mutex<Option<std::sync::Arc<RelayDirectory>>>,
    pub ice: Mutex<Option<IcePath>>,
    /// Local address of the authenticated media path, never serialized or logged.
    #[cfg(all(target_os = "linux", feature = "linux-client"))]
    pub media_ip: std::sync::OnceLock<std::net::IpAddr>,
    pub recovered: std::sync::atomic::AtomicU64,
    #[cfg(all(target_os = "linux", feature = "linux-client"))]
    pub audio_sink: std::sync::OnceLock<Box<dyn Fn(crate::audio::Packet) + Send + Sync>>,
    pub playback: std::sync::atomic::AtomicBool,
    pub audio_received_bytes: std::sync::atomic::AtomicU64,
    pub audio_rate: Mutex<crate::audio::ReceivedRate>,
}
pub struct LocalAudio {
    level: std::sync::atomic::AtomicU8,
    muted: std::sync::atomic::AtomicBool,
}
impl Default for LocalAudio {
    fn default() -> Self {
        Self {
            level: 100.into(),
            muted: false.into(),
        }
    }
}
impl LocalAudio {
    pub fn level(&self) -> u8 {
        self.level.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn muted(&self) -> bool {
        self.muted.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn set_level(&self, value: u8) {
        self.level
            .store(value.min(100), std::sync::atomic::Ordering::Relaxed);
    }
    pub fn mute(&self, value: bool) {
        self.muted
            .store(value, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn gain(&self) -> u8 {
        if self.muted() {
            0
        } else {
            self.level()
        }
    }
    pub fn scale(sample: i16, gain: u8) -> i16 {
        (i32::from(sample) * i32::from(gain.min(100)) / 100) as i16
    }
}
#[test]
fn local_gain_preserves_level_and_host_state() {
    let a = LocalAudio::default();
    assert_eq!(a.gain(), 100);
    a.set_level(45);
    a.mute(true);
    assert_eq!(LocalAudio::scale(i16::MAX, a.gain()), 0);
    a.mute(false);
    assert_eq!(LocalAudio::scale(-1000, a.gain()), -450);
    a.set_level(255);
    assert_eq!(LocalAudio::scale(i16::MIN, a.gain()), i16::MIN);
}

impl Panel {
    pub fn input_denied(&self) -> bool {
        self.input_denied.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn take_capture_revocation(&self) -> bool {
        self.capture_revoked
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }
    pub fn publish_report(&self, report: Stats) {
        let allowed = report.permissions[0];
        *self.stats.lock().unwrap() = Some(report);
        self.input_permission(allowed);
    }
    fn input_permission(&self, allowed: bool) {
        use std::sync::atomic::Ordering;
        let denied = !allowed;
        if self.input_denied.swap(denied, Ordering::AcqRel) == denied {
            return;
        }
        if !allowed {
            self.release();
            self.change(|s| s.input = 0);
            *self.pads.lock().unwrap() = [None; 4];
            self.capture_revoked.store(true, Ordering::Release);
        }
    }
    #[cfg(any(test, windows, all(target_os = "linux", feature = "linux-client")))]
    pub(crate) fn negotiate_displays(&self, multi: bool) {
        use std::sync::atomic::Ordering;
        self.multiple_displays.store(multi, Ordering::Release);
        if multi {
            self.wake.notify_one();
            return;
        }
        // Preserve input edges, including any queued during connection setup.
        let mut guard = self.inner.lock().unwrap();
        guard.0.display = initial_display(guard.0.display);
        for pending in &mut guard.1 {
            pending.state.display = initial_display(pending.state.display);
        }
    }
    /// Until multi-display support is negotiated, only the primary stream is active.
    pub fn active_display_count(&self) -> usize {
        if self
            .multiple_displays
            .load(std::sync::atomic::Ordering::Acquire)
        {
            display_count(self.state().display)
        } else {
            1
        }
    }
    pub fn set_fixed_fps(&self, enabled: bool) {
        if self
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|s| s.fixed_fps)
            .is_some()
        {
            self.fixed_fps
                .store(enabled, std::sync::atomic::Ordering::Release);
            self.wake.notify_one();
        }
    }
    pub fn configure_group(&self, value: LiveVideo, sizes: [Option<(u32, u32)>; 2]) -> Result<()> {
        value.validate()?;
        let mut packed = [0; 2];
        for (slot, size) in packed.iter_mut().zip(sizes) {
            if let Some((w, h)) = size {
                let mut child = value;
                child.video.width = w;
                child.video.height = h;
                *slot = child.validate()?.packed_size();
            }
        }
        let mut primary = self.video.lock().unwrap();
        let mut extra = self.companion_sizes.lock().unwrap();
        if (*primary, *extra) != (Some(value), packed) {
            *primary = Some(value);
            *extra = packed;
            self.wake.notify_one();
        }
        Ok(())
    }
    pub fn video_group(&self) -> Option<(LiveVideo, [u32; 2])> {
        let primary = self.video.lock().unwrap();
        primary.map(|v| (v, *self.companion_sizes.lock().unwrap()))
    }
    pub fn configure(&self, value: LiveVideo) -> Result<()> {
        value.validate()?;
        *self.video.lock().unwrap() = Some(value);
        self.wake.notify_one();
        Ok(())
    }
    pub fn state(&self) -> State {
        self.inner.lock().unwrap().0
    }
    pub fn change(&self, apply: impl FnOnce(&mut State)) {
        let mut guard = self.inner.lock().unwrap();
        let (state, q) = &mut *guard;
        let old = *state;
        apply(state);
        if self.input_denied() {
            *state = state.allowed(Permissions {
                input: false,
                audio: true,
                display: true,
            });
        }
        if state.input != old.input {
            state.desktop_pointer = None;
        }
        if *state == old {
            return;
        }
        if q.len() >= 64 {
            q.clear();
            state.release();
        }
        let same_controls = |a: &State, b: &State| {
            a.keys == b.keys
                && a.buttons == b.buttons
                && a.wire_state().input == b.wire_state().input
        };
        // A control edge keeps its own position until dequeued. Ordinary motion
        // still coalesces to the newest snapshot, including a one-item queue.
        let edge = !same_controls(&old, state);
        if let Some(last) = q
            .back_mut()
            .filter(|last| !last.edge && same_controls(&last.state, state))
        {
            last.state = *state;
        } else {
            q.push_back(QueuedState::new(*state, edge));
        }
        self.wake.notify_one();
    }
    pub fn wheel(&self, delta: i16) {
        let mut remainder = self.wheel_remainder.lock().unwrap();
        *remainder += i32::from(delta);
        let steps = (*remainder / 120) as i16;
        *remainder %= 120;
        if steps != 0 {
            self.change(|s| s.wheel = s.wheel.wrapping_add(steps));
        }
    }
    pub fn release(&self) {
        #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
        self.clipboard.cancel();
        *self.wheel_remainder.lock().unwrap() = 0;
        let mut guard = self.inner.lock().unwrap();
        guard.1.clear();
        guard.0.release();
        self.wake.notify_one();
    }
    pub async fn next(&self) -> State {
        if let Some(state) = self.inner.lock().unwrap().1.pop_front() {
            return state.state;
        }
        let _ =
            tokio::time::timeout(std::time::Duration::from_millis(150), self.wake.notified()).await;
        let mut g = self.inner.lock().unwrap();
        g.1.pop_front().map_or(g.0, |snapshot| snapshot.state)
    }
}
// Signaling precedes feature negotiation. Start with a legacy-safe primary
// and request the remaining windows over the live control channel.
#[cfg(any(test, windows, all(target_os = "linux", feature = "linux-client")))]
pub(crate) fn initial_display(mode: u8) -> u8 {
    if display_count(mode) > 1 {
        2
    } else {
        mode
    }
}
#[test]
fn spectator_drops_pending_edges_and_preserves_non_input_controls() {
    let panel = Panel::default();
    panel.change(|s| {
        s.input = RELATIVE;
        s.buttons = 1;
        s.key(17, true);
        s.audio = true;
        s.display = 2;
    });
    panel.input_permission(false);
    panel.change(|s| {
        s.input = ABSOLUTE;
        s.buttons = 1;
        s.key(17, true);
    });
    panel.wheel(120);
    let s = panel.state();
    assert_eq!(
        (s.input, s.buttons, s.wheel, s.pressed(17)),
        (0, 0, 0, false)
    );
    assert!(s.audio && s.display == 2);
    assert!(panel
        .inner
        .lock()
        .unwrap()
        .1
        .iter()
        .all(|s| s.state.input == 0));
    panel.input_permission(true);
    assert_eq!(panel.state().input, 0);
    panel.change(|s| s.input = ABSOLUTE);
    assert_eq!(panel.state().input, ABSOLUTE);
}
#[test]
fn legacy_display_negotiation_preserves_input_edges() {
    for mode in [0, 2, 3, 4, 5] {
        let p = Panel::default();
        p.change(|s| {
            s.display = mode;
            s.buttons = 1;
        });
        p.change(|s| s.buttons = 0);
        assert_eq!(p.active_display_count(), 1);
        p.negotiate_displays(true);
        assert_eq!(p.state().display, mode);
        assert_eq!(p.active_display_count(), display_count(mode));
        p.negotiate_displays(false);
        assert_eq!(p.active_display_count(), 1);
        assert!(!p
            .multiple_displays
            .load(std::sync::atomic::Ordering::Acquire));
        let expected = if mode >= 4 { 2 } else { mode };
        assert_eq!(p.state().display, expected);
        let guard = p.inner.lock().unwrap();
        assert_eq!(guard.1.len(), 2);
        assert!(guard.1.iter().all(|q| q.state.display == expected));
    }
}
pub fn display_count(mode: u8) -> usize {
    match mode {
        4 => 2,
        5 => 3,
        _ => 1,
    }
}
// The upper two clock bits identify the decoded stream. Strip them before A/V timing.
const MASK: u64 = (1 << 62) - 1;
pub fn video_stamp(time: u64, index: usize) -> u64 {
    (time & MASK) | ((index as u64) << 62)
}
pub fn split_stamp(stamp: u64) -> (u64, usize) {
    (stamp & MASK, (stamp >> 62) as usize)
}
// Reserve zero for no pointer. Keep both endpoints exact within each monitor.
fn interval(index: usize, count: usize) -> (u32, u32) {
    let start = index * 65535 / count;
    let end = (index + 1) * 65535 / count;
    ((start + 1) as u32, (end - start - 1) as u32)
}
pub fn desktop_x(x: u16, index: usize, count: usize) -> u16 {
    if x == 0 || index >= count || !(1..=3).contains(&count) {
        return 0;
    }
    let (start, width) = interval(index, count);
    (start + ((u32::from(x) - 1) * width + 32767) / 65534) as u16
}
pub fn split_x(x: u16, count: usize) -> (u16, usize) {
    if x == 0 || !(1..=3).contains(&count) {
        return (0, 0);
    }
    let index = (x as usize * count - 1) / 65535;
    let (start, width) = interval(index, count);
    (
        (1 + ((u32::from(x) - start) * 65534 + width / 2) / width) as u16,
        index,
    )
}
#[test]
fn three_axes_and_video_clocks() {
    for (mode, count) in [(0, 1), (2, 1), (3, 1), (4, 2), (5, 3)] {
        assert_eq!(display_count(mode), count);
        for index in 0..count {
            for stamp in [0, 1, 1_000_000, MASK] {
                assert_eq!(split_stamp(video_stamp(stamp, index)), (stamp, index));
            }
            assert_eq!(desktop_x(0, index, count), 0);
            for x in 1..=u16::MAX {
                let (local, right) = split_x(desktop_x(x, index, count), count);
                assert_eq!(right, index);
                assert!(local.abs_diff(x) <= 2);
                if x == 1 || x == 65535 {
                    assert_eq!(local, x);
                }
            }
        }
    }
    assert_eq!(split_x(0, 3), (0, 0));
    assert_eq!(desktop_x(1, 3, 3), 0);
}
#[cfg(test)]
mod tests {
    #[test]
    fn video_formats_preserve_configuration() {
        for codec in crate::config::VideoCodec::ALL {
            let video = crate::config::Video {
                codec,
                ..Default::default()
            };
            let live = LiveVideo {
                video,
                slice_rows: 0,
            };
            assert_eq!(LiveVideo::decode(&live.encode().unwrap()).unwrap(), live);
            assert_eq!(
                serde_json::from_slice::<LiveVideo>(&serde_json::to_vec(&live).unwrap()).unwrap(),
                live
            );
            assert!(!codec.label().is_empty());
            for (hdr, full_chroma) in [(true, false), (false, true), (true, true)] {
                let value = LiveVideo {
                    video: crate::config::Video {
                        hdr,
                        full_chroma,
                        ..video
                    },
                    slice_rows: 0,
                };
                let valid = match codec {
                    crate::config::VideoCodec::H264 => false,
                    crate::config::VideoCodec::Av1 => hdr && !full_chroma,
                    crate::config::VideoCodec::Hevc => hdr || full_chroma,
                };
                assert_eq!(value.encode().is_ok(), valid);
                if valid {
                    assert_eq!(LiveVideo::decode(&value.encode().unwrap()).unwrap(), value)
                }
            }
        }
    }

    use super::*;
    #[test]
    fn visible_relative_pointer_uses_exact_wire_coordinates_without_changing_raw_state() {
        let mut state = State {
            input: RELATIVE,
            x: 65535,
            y: 17,
            wheel: 3,
            buttons: 1,
            desktop_pointer: Some([12345, 54321]),
            ..Default::default()
        };
        state.key(30, true);
        let wire = State::decode(&state.encode()).unwrap();
        assert_eq!(wire.input, ABSOLUTE);
        assert_eq!((wire.x, wire.y), (12345, 54321));
        assert_eq!((wire.keys, wire.buttons, wire.wheel), (state.keys, 1, 3));
        assert_eq!(wire.desktop_pointer, None);
        assert_eq!((state.input, state.x, state.y), (RELATIVE, 65535, 17));
        state.x = state.x.wrapping_add(2);
        state.desktop_pointer = None; // Hidden game cursor: resume raw counters, including wrap.
        assert_eq!(State::decode(&state.encode()).unwrap(), state);
        assert_eq!(state.wire_state().x, 1);
        for point in [[0, 0], [1, 0], [0, 1]] {
            state.desktop_pointer = Some(point);
            let wire = State::decode(&state.encode()).unwrap();
            assert_eq!(
                (wire.input, wire.x, wire.y, wire.buttons),
                (ABSOLUTE, 0, 0, 0)
            );
        }
        state.release();
        assert_eq!(state.desktop_pointer, None);
        assert_eq!((state.x, state.y, state.buttons), (1, 17, 0));
        assert!(!state.pressed(30));
        state.desktop_pointer = Some([100, 200]);
        let denied = state.allowed(Permissions::default()).wire_state();
        assert_eq!(
            (denied.input, denied.x, denied.y, denied.buttons),
            (0, 0, 0, 0)
        );
        assert_eq!(denied.desktop_pointer, None);
        state.input = 2;
        assert!(State::decode(&state.encode()).is_err());
        assert_eq!((state.wire_state().x, state.wire_state().y), (1, 17));
    }
    #[tokio::test]
    async fn queued_relative_desktop_clicks_keep_their_own_position_and_raw_mode_edges() {
        let panel = Panel::default();
        panel.change(|s| s.input = RELATIVE);
        panel.change(|s| s.desktop_pointer = Some([100, 200]));
        panel.change(|s| s.buttons = 1);
        panel.change(|s| s.desktop_pointer = Some([300, 400]));
        panel.change(|s| s.desktop_pointer = Some([500, 600]));
        panel.change(|s| s.buttons = 0);
        let mut seen = Vec::new();
        while !panel.inner.lock().unwrap().1.is_empty() {
            seen.push(panel.next().await.wire_state());
        }
        let press = seen.iter().find(|s| s.buttons == 1).unwrap();
        assert_eq!((press.x, press.y), (100, 200));
        assert!(seen
            .iter()
            .any(|s| s.buttons == 1 && (s.x, s.y) == (500, 600)));
        assert_eq!(
            (seen.last().unwrap().x, seen.last().unwrap().buttons),
            (500, 0)
        );
        assert_eq!(panel.state().input, RELATIVE);
        panel.change(|s| {
            s.x = 65535;
            s.y = 25;
            s.desktop_pointer = None;
        });
        assert_eq!(panel.next().await.input, RELATIVE);
        panel.change(|s| s.desktop_pointer = Some([700, 800]));
        panel.change(|s| s.input = ABSOLUTE);
        assert_eq!(panel.state().desktop_pointer, None);
        panel.release();
        assert!(panel.inner.lock().unwrap().1.is_empty());
        assert_eq!(panel.state().desktop_pointer, None);
        // Existing bounded overflow still releases held controls rather than growing.
        for i in 0..70 {
            panel.change(|s| s.buttons = (i % 2 + 1) as u8);
        }
        assert!(panel.inner.lock().unwrap().1.len() <= 64);
    }
    #[test]
    fn windows_relative_state_preserves_cumulative_motion_and_rejects_removed_display() {
        let mut state = State {
            input: RELATIVE,
            display: 2,
            x: 65535,
            y: 1,
            buttons: 1,
            ..Default::default()
        };
        state.key(1, true);
        assert_eq!(State::decode(&state.encode()).unwrap(), state);
        state.release();
        assert_eq!((state.x, state.y, state.buttons), (65535, 1, 0));
        assert!(!state.pressed(1));
        state.display = 1;
        assert!(State::decode(&state.encode()).is_err());
        assert!(SessionDefaults {
            display: 1,
            ..Default::default()
        }
        .validate()
        .is_err());
    }
    #[test]
    fn selected_ice_evidence_distinguishes_probes_and_relay() {
        use webrtc_ice::candidate::CandidateType::*;
        let mut p = IcePath {
            mapped: None,
            local: Host,
            remote: ServerReflexive,
            predicted: false,
            ipv6: false,
        };
        assert_eq!(p.method(None), "STUN mapping");
        assert_eq!(p.method(Some(true)), "Predicted port");
        assert!(p.pair().contains("IPv4"));
        p.mapped = Some("PCP");
        assert_eq!(p.method(None), "PCP");
        p.mapped = None;
        p.remote = PeerReflexive;
        assert_eq!(p.method(Some(false)), "Peer-reflexive");
        p.predicted = true;
        assert_eq!(p.method(None), "Predicted port");
        p.local = Relay;
        assert_eq!(p.method(Some(true)), "TURN");
        p.local = Unspecified;
        assert_eq!(p.method(None), "N/A");
    }
    #[test]
    fn telemetry_fits_minimum_datagrams_and_unknown_optional_fields_are_ignored() {
        let live = LiveVideo {
            video: crate::config::Video::MAXIMUM,
            slice_rows: 270,
        };
        let report = Stats {
            companion_sizes: None,
            fixed_fps: Some(true),
            pad_protocol: None,
            motors: None,
            host_probe: Some(false),
            hidden_during_drag: true,
            load: None,
            capture_health: Some(CaptureHealth {
                stage: CaptureStage::Captured,
                timeouts: u32::MAX,
            }),
            audio_codec: Some(crate::audio::Codec::Aac),
            video: Some(VideoStatus {
                requested: Some(live),
                applied: Some(live),
                rejected: false,
                pending: false,
            }),
            encoder: Some(u64::MAX),
            cursor: Some(4),
            cursor_shape: Some(14),
            cursor_revision: Some(u32::MAX),
            cursor_position: Some([u16::MAX; 2]),
            cursor_embedded: Some(true),
            input_health: Some(InputHealth {
                failures: u64::MAX,
                recoveries: u64::MAX,
            }),
            bitrate: 200_000_000,
            rtt_us: Some(u64::MAX),
            jitter_us: Some(u64::MAX),
            capture_us: Some(u64::MAX),
            encode_us: Some(u64::MAX),
            parity: u64::MAX,
            retries: u64::MAX,
            input: 3,
            display: 2,
            audio: true,
            permissions: [true; 3],
        };
        let bytes = serde_json::to_vec(&report).unwrap();
        assert!(
            !serde_json::from_slice::<Stats>(&bytes)
                .unwrap()
                .hidden_during_drag
        );
        assert!(serde_json::from_slice::<Stats>(&bytes)
            .unwrap()
            .host_probe
            .is_none());
        assert!(bytes.len() <= 544, "{} telemetry bytes", bytes.len());
        let mut worst = report.clone();
        worst.load = Some(crate::load::Load {
            cpu: Some(1000),
            engines: [Some(1000); 7],
        });
        worst.pad_protocol = Some(true);
        worst.motors = Some([u16::MAX; 4]);
        let wire = status_bytes(&worst).unwrap();
        assert!(wire.len() <= 544);
        let measured: Stats = serde_json::from_slice(&wire).unwrap();
        assert_eq!(measured.pad_protocol, Some(true));
        assert_eq!(measured.motors, worst.motors);
        assert_eq!(measured.permissions, worst.permissions);
        let mut group = worst.clone();
        group.companion_sizes = Some([CompanionMode::from(report.video.unwrap()); 2]);
        let packed = status_bytes(&group).unwrap();
        assert!(packed.len() <= 544);
        let decoded: Stats = serde_json::from_slice(&packed).unwrap();
        assert_eq!(decoded.companion_sizes.unwrap()[1].1, live.packed_size());
        assert_eq!(decoded.motors, group.motors);
        worst.motors = Some([0; 4]);
        let stop: Stats = serde_json::from_slice(&status_bytes(&worst).unwrap()).unwrap();
        assert_eq!(stop.motors, Some([0; 4]));
        assert_eq!(
            serde_json::from_slice::<Stats>(&wire).unwrap().video,
            report.video
        );
        let mut future = serde_json::to_value(&report).unwrap();
        future["optional_future_counter"] = serde_json::json!(42);
        let parsed: Stats = serde_json::from_value(future).unwrap();
        assert_eq!(parsed.video.unwrap().applied, Some(live));
        assert_eq!(parsed.encoder, Some(u64::MAX));
        assert_eq!(parsed.cursor_shape, Some(14));
        assert_eq!(parsed.capture_health, report.capture_health);
        let mut legacy = serde_json::to_value(&report).unwrap();
        legacy.as_object_mut().unwrap().remove("ch");
        legacy.as_object_mut().unwrap().remove("cs");
        assert!(serde_json::from_value::<Stats>(legacy.clone())
            .unwrap()
            .cursor_shape
            .is_none());
        assert!(serde_json::from_value::<Stats>(legacy)
            .unwrap()
            .capture_health
            .is_none());
        for (wire, expected) in [
            ("preparing", CaptureStage::Preparing),
            ("waiting_desktop", CaptureStage::WaitingDesktop),
            ("captured", CaptureStage::Captured),
            ("future", CaptureStage::Unknown),
        ] {
            let health: CaptureHealth =
                serde_json::from_value(serde_json::json!({"stage":wire,"timeouts":7})).unwrap();
            assert_eq!(
                health,
                CaptureHealth {
                    stage: expected,
                    timeouts: 7
                }
            );
        }
        for codec in [crate::audio::Codec::Pcm, crate::audio::Codec::Aac] {
            let state = SessionDefaults {
                codec,
                audio: true,
                ..Default::default()
            }
            .state();
            assert_eq!(State::decode(&state.encode()).unwrap(), state);
        }
    }
    #[test]
    fn live_video_wire_and_report_validation_are_bounded() {
        let value = LiveVideo {
            video: crate::config::Video::MAXIMUM,
            slice_rows: 270,
        };
        let bytes = value.encode().unwrap();
        assert_eq!(LiveVideo::decode(&bytes).unwrap(), value);
        assert_eq!(
            serde_json::from_slice::<LiveVideo>(&serde_json::to_vec(&value).unwrap()).unwrap(),
            value
        );
        for n in 0..bytes.len() {
            assert!(LiveVideo::decode(&bytes[..n]).is_err());
        }
        let mut bad = bytes;
        bad[3] = b'2';
        assert!(LiveVideo::decode(&bad).is_err());
        let invalid = LiveVideo {
            slice_rows: 271,
            ..value
        };
        assert!(invalid.encode().is_err());
        assert!(serde_json::from_str::<LiveVideo>("[1921,1080,60,20000000,0]").is_err());
        let panel = Panel::default();
        panel.configure(value).unwrap();
        assert!(panel.configure(invalid).is_err());
        assert_eq!(*panel.video.lock().unwrap(), Some(value));
        for display in [0, 2, 3, 4, 5] {
            let state = State {
                display,
                ..Default::default()
            };
            assert_eq!(State::decode(&state.encode()).unwrap(), state);
        }
        assert!(State::decode(
            &State {
                display: 6,
                ..Default::default()
            }
            .encode()
        )
        .is_err());
    }
    #[test]
    fn native_pointer_routes_share_one_seat_without_releasing_held_controls() {
        use std::{cell::Cell, rc::Rc};
        struct Device(Rc<Cell<u32>>);
        impl Drop for Device {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let drops = Rc::new(Cell::new(0));
        let mut session = InputSession::default();
        let mut state = State {
            input: ABSOLUTE,
            x: 1,
            y: 1,
            buttons: 1,
            ..Default::default()
        };
        state.key(30, true);
        for (i, input) in [ABSOLUTE, RELATIVE, ABSOLUTE, RELATIVE]
            .into_iter()
            .enumerate()
        {
            state.input = input;
            assert_eq!(
                session.apply(
                    state,
                    i as u64,
                    |_| {
                        assert_eq!(i, 0, "native cursor visibility must not reopen the seat");
                        Ok(Device(drops.clone()))
                    },
                    |_, s| {
                        assert_eq!(s.buttons, 1);
                        assert!(s.pressed(30));
                        Ok(())
                    }
                ),
                InputEvent::None
            );
            assert_eq!(drops.get(), 0);
        }
        state.input = 0;
        session.apply(state, 10, |_| panic!("off"), |_, _| panic!("off"));
        assert_eq!(drops.get(), 1);
        state.input = RELATIVE;
        session.apply(state, 11, |_| Ok(Device(drops.clone())), |_, _| Ok(()));
        state.input = 0;
        session.apply(state, 11, |_| panic!("off"), |_, _| panic!("off"));
        state.input = ABSOLUTE;
        session.apply(state, 12, |_| Ok(Device(drops.clone())), |_, _| Ok(()));
        assert_eq!(drops.get(), 2, "off closes the virtual endpoints");
        assert_eq!(
            session.apply(
                state,
                13,
                |_| panic!("already open"),
                |_, _| anyhow::bail!("synthetic")
            ),
            InputEvent::SyncFailed
        );
        assert_eq!(drops.get(), 3);
        state.input = RELATIVE;
        assert_eq!(
            session.apply(
                state,
                14,
                |_| panic!("route change cannot bypass backoff"),
                |_, _| panic!("backoff")
            ),
            InputEvent::None
        );
        assert_eq!(
            session.apply(state, 250_013, |_| Ok(Device(drops.clone())), |_, _| Ok(())),
            InputEvent::Recovered
        );
    }
    #[test]
    fn input_device_failures_retry_with_fresh_state_and_release_before_reopen() {
        use std::{cell::Cell, rc::Rc};
        struct Device(Rc<Cell<u32>>);
        impl Drop for Device {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let releases = Rc::new(Cell::new(0));
        let mut session = InputSession::default();
        let state = State {
            input: ABSOLUTE,
            buttons: 1,
            ..Default::default()
        };
        assert_eq!(
            session.apply(
                state,
                0,
                |_| Ok(Device(releases.clone())),
                |_, _| anyhow::bail!("synthetic sync failure")
            ),
            InputEvent::SyncFailed
        );
        assert_eq!(releases.get(), 1);
        assert_eq!(
            session.apply(state, 249999, |_| panic!("backoff"), |_, _| Ok(())),
            InputEvent::None
        );
        let fresh = State {
            buttons: 0,
            ..state
        };
        assert_eq!(
            session.apply(
                fresh,
                250000,
                |s| {
                    assert_eq!(s.buttons, 0);
                    Ok(Device(releases.clone()))
                },
                |_, s| {
                    assert_eq!(s, fresh);
                    Ok(())
                }
            ),
            InputEvent::Recovered
        );
        assert_eq!(
            session.apply(
                State::default(),
                250001,
                |_| panic!("disabled"),
                |_, _| panic!("disabled")
            ),
            InputEvent::None
        );
        assert_eq!(releases.get(), 2);
        assert_eq!(
            session.apply(
                state,
                250002,
                |_| anyhow::bail!("synthetic open failure"),
                |_, _| Ok(())
            ),
            InputEvent::OpenFailed
        );
        assert_eq!(
            session.apply(
                State::default(),
                250003,
                |_| panic!("disabled"),
                |_, _| Ok(())
            ),
            InputEvent::None
        );
        assert_eq!(
            session.apply(
                State::default(),
                999999,
                |_| panic!("no autonomous reopen"),
                |_, _| Ok(())
            ),
            InputEvent::None
        );
    }
    #[test]
    fn smooth_scroll_preserves_signed_remainder_until_focus_loss() {
        let panel = Panel::default();
        for delta in [40, 40, -20, 60] {
            panel.wheel(delta);
        }
        assert_eq!(panel.state().wheel, 1);
        panel.wheel(-210);
        assert_eq!(panel.state().wheel, 0);
        panel.release();
        panel.wheel(-30);
        assert_eq!(panel.state().wheel, 0);
        panel.wheel(-90);
        assert_eq!(panel.state().wheel, -1);
    }
    #[tokio::test(start_paused = true)]
    async fn permissions_transitions_and_lost_focus_are_bounded() {
        let panel = Panel::default();
        for down in [true, false] {
            panel.change(|s| {
                s.input = RELATIVE;
                s.key(30, down);
                s.key(256, true);
                s.buttons = u8::from(down);
                s.audio = true;
                s.display = 2;
            });
        }
        let a = panel.next().await;
        assert!(a.pressed(30) && !a.pressed(256));
        assert_eq!(State::decode(&a.encode()).unwrap(), a);
        assert_eq!(a.allowed(Permissions::default()), State::default());
        assert_eq!(
            a.allowed(Permissions {
                input: true,
                audio: true,
                display: true
            }),
            a
        );
        assert!(!panel.next().await.pressed(30));
        for n in 0..100 {
            panel.change(|s| s.x = n);
        }
        assert_eq!(panel.next().await.x, 99);
        for n in 0..100 {
            panel.change(|s| s.key(2, n % 2 == 0));
        }
        panel.release();
        assert_eq!(panel.next().await.keys, [0; 32]);
        assert_eq!(panel.next().await, panel.state());
        let mut absolute = State {
            input: ABSOLUTE,
            x: 1,
            y: u16::MAX,
            ..Default::default()
        };
        assert_eq!(State::decode(&absolute.encode()).unwrap(), absolute);
        absolute.release();
        assert_eq!((absolute.x, absolute.y), (0, 0));
        absolute.buttons = 1;
        assert!(State::decode(&absolute.encode()).is_err());
        assert!(State::decode(&[0; 25]).is_err());
        assert!(State::decode(&[4; 42]).is_err());
        assert_eq!(
            State::decode(&[3; 42]).unwrap().codec,
            crate::audio::Codec::Aac
        );
    }
}

/// Do not turn a held key/drag from a previous desktop into a new press on a
/// logon/secure desktop. A physical release clears each blocked bit separately.
#[cfg(any(feature = "devices", test))]
#[derive(Default)]
pub(crate) struct DesktopTransition {
    previous_keys: [u8; 32],
    previous_buttons: u8,
    keys: [u8; 32],
    buttons: u8,
    active: bool,
}
#[cfg(any(feature = "devices", test))]
impl DesktopTransition {
    pub(crate) fn requires_check(&self, state: &State) -> bool {
        state.keys != self.previous_keys || state.buttons != self.previous_buttons
    }
    pub(crate) fn filter(&mut self, changed: bool, state: &mut State) {
        if changed {
            self.keys = self.previous_keys;
            self.buttons = self.previous_buttons;
            self.active = true;
        }
        self.previous_keys = state.keys;
        self.previous_buttons = state.buttons;
        if !self.active {
            return;
        }
        for (blocked, key) in self.keys.iter_mut().zip(&mut state.keys) {
            *blocked &= *key;
            *key &= !*blocked;
        }
        self.buttons &= state.buttons;
        state.buttons &= !self.buttons;
        self.active = self.buttons != 0 || self.keys.iter().any(|key| *key != 0);
    }
}
#[cfg(test)]
mod desktop_transition_tests {
    use super::*;
    #[test]
    fn held_controls_are_released_and_must_be_released_before_a_new_desktop_press() {
        let mut gate = DesktopTransition::default();
        let mut state = State {
            input: ABSOLUTE,
            buttons: 1,
            ..Default::default()
        };
        state.keys[0] = 3;
        let original = state;
        assert!(gate.requires_check(&state));
        gate.filter(false, &mut state);
        assert!(!gate.requires_check(&state));
        assert_eq!(state, original);
        gate.filter(true, &mut state);
        assert_eq!(state.keys[0], 0);
        assert_eq!(state.buttons, 0);
        state = original;
        state.keys[0] |= 4;
        gate.filter(false, &mut state);
        assert_eq!(state.keys[0], 4);
        assert_eq!(state.buttons, 0);
        state = original;
        state.keys[0] = 0;
        state.buttons = 0;
        gate.filter(false, &mut state);
        assert!(!gate.active);
        state = original;
        gate.filter(false, &mut state);
        assert_eq!(state, original);
    }
}
