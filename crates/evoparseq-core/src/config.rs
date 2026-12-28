use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub defaults: crate::control::SessionDefaults,
    #[serde(default)]
    pub slice_rows: u32,
    #[serde(default)]
    pub permissions: crate::control::Permissions,
    pub identity: PathBuf,
    pub peer: String,
    #[serde(default)]
    pub peers: Vec<String>,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
    #[serde(default)]
    pub video: Video,
    #[serde(default)]
    pub encoder: Option<crate::connection_settings::GpuPreference>,
    #[serde(default = "default_route")]
    pub route: String,
}
fn default_route() -> String {
    "automatic".into()
}
pub const MAX_PEERS: usize = 6;
pub fn validate_peers(first: &str, additional: &[String]) -> Result<()> {
    ensure!(additional.len() < MAX_PEERS, "too many permitted clients");
    if additional.is_empty() {
        return Ok(());
    }
    let mut keys = std::collections::BTreeSet::new();
    for key in std::iter::once(first).chain(additional.iter().map(String::as_str)) {
        let peer = crate::secure::Peer::parse(key)?;
        ensure!(
            keys.insert(peer.nostr),
            "duplicate permitted client identity"
        );
    }
    Ok(())
}
impl Settings {
    pub fn stream(&self) -> Stream {
        Stream {
            port_mapping: false,
            display: self.defaults.display,
            video: self.video,
            slice_rows: self.slice_rows,
            encoder: self.encoder.clone(),
        }
    }
    pub fn read(path: &Path) -> Result<Self> {
        Self::read_kind(path, false)
    }
    /// Persistent host configuration contains authorization only. Operational
    /// settings come from the authenticated client's saved Settings page.
    pub fn read_host(path: &Path) -> Result<Self> {
        Self::read_kind(path, true)
    }
    fn read_kind(path: &Path, host: bool) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(16 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 16 * 1024, "settings file too large");
        let settings: Self = if host {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Authorization {
                identity: PathBuf,
                peer: String,
                #[serde(default)]
                peers: Vec<String>,
            }
            let auth: Authorization = serde_json::from_slice(&bytes)?;
            Self {
                defaults: Default::default(),
                identity: auth.identity,
                peer: auth.peer,
                peers: auth.peers,
                relays: None,
                permissions: crate::control::Permissions {
                    input: true,
                    audio: true,
                    display: true,
                },
                slice_rows: 0,
                encoder: None,
                video: Video::default(),
                route: default_route(),
            }
        } else {
            serde_json::from_slice(&bytes)?
        };
        settings.validate()?;
        if settings.relays.is_none() {
            let cache = settings.cache_path();
            let resolved = std::fs::canonicalize(&cache).unwrap_or(cache);
            ensure!(
                resolved != std::fs::canonicalize(path)?,
                "relay cache must not overwrite settings"
            );
            if let Ok(identity) = std::fs::canonicalize(&settings.identity) {
                ensure!(
                    resolved != identity,
                    "relay cache must not overwrite identity"
                );
            }
        }
        Ok(settings)
    }
    pub fn validate(&self) -> Result<()> {
        self.defaults.validate()?;
        self.stream().validate()?;
        self.mode()?;
        crate::secure::nostr_address(&self.peer)?;
        validate_peers(&self.peer, &self.peers)?;
        if let Some(relays) = &self.relays {
            ensure!(
                (2..=4).contains(&relays.len()),
                "configure two to four Nostr relays"
            );
            for relay in relays {
                let url = url::Url::parse(relay)?;
                ensure!(
                    url.scheme() == "wss" && url.username().is_empty() && url.password().is_none(),
                    "Nostr relay must be a credential-free WSS URL"
                );
            }
        }
        Ok(())
    }
    pub(crate) fn cache_path(&self) -> PathBuf {
        let mut path = self.identity.as_os_str().to_os_string();
        path.push(".evoparseq-relays.json");
        PathBuf::from(path)
    }
    pub fn mode(&self) -> Result<crate::route::Mode> {
        use crate::route::Mode;
        match self.route.as_str() {
            "automatic" => Ok(Mode::Automatic),
            "automatic-tailcat" | "direct-then-tailcat" => Ok(Mode::DirectThenTailcat),
            "tailcat-only" if crate::route::TAILCAT_TEST => Ok(Mode::TailcatOnly),
            "direct" => Ok(Mode::DirectOnly),
            "relay" => Ok(Mode::RelayOnly),
            "turn-udp" => Ok(Mode::TurnUdpOnly),
            "turn-tcp" => Ok(Mode::TurnTcpOnly),
            "turn-tls" => Ok(Mode::TurnTlsOnly),
            _ => bail!("unknown route mode"),
        }
    }
}

/// Client-requested media settings. Encoder identity is applied at connection
/// establishment; geometry, rate and slice settings can change in-session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stream {
    #[serde(default, skip_serializing_if = "mapping_off")]
    pub port_mapping: bool,
    pub display: u8,
    pub video: Video,
    pub slice_rows: u32,
    pub encoder: Option<crate::connection_settings::GpuPreference>,
}
fn mapping_off(v: &bool) -> bool {
    !*v
}
impl From<Video> for Stream {
    fn from(video: Video) -> Self {
        Self {
            video,
            ..Self::default()
        }
    }
}
impl Stream {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(self.display, 0 | 2..=5),
            "invalid initial display mode"
        );
        self.video.validate()?;
        ensure!(
            self.slice_rows <= self.video.height.div_ceil(16),
            "too many macroblock rows"
        );
        if let Some(gpu) = &self.encoder {
            ensure!(
                !gpu.name.is_empty()
                    && gpu.name.len() <= 256
                    && !gpu.name.chars().any(char::is_control),
                "invalid encoder identity"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u16)]
pub enum VideoCodec {
    #[default]
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}
impl VideoCodec {
    pub const ALL: [Self; 3] = [Self::H264, Self::Hevc, Self::Av1];
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
    pub fn from_id(id: u32) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|c| *c as u32 == id)
            .ok_or_else(|| anyhow::anyhow!("unknown video codec"))
    }
}
/// Only these fixed codes cross the authenticated control channel. Driver
/// text, adapter names and machine details stay on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderIssue {
    Unsupported(VideoCodec),
    Initialization(VideoCodec),
    HdrDisplay,
    TenBit,
    HdrFormat,
    Chroma,
    HdrInit,
    ChromaInit,
    Capture,
}
impl EncoderIssue {
    pub fn startup(video: Video, encoder: bool) -> Self {
        if video.hdr {
            Self::HdrInit
        } else if video.ten_bit {
            Self::TenBit
        } else if video.full_chroma {
            Self::ChromaInit
        } else if encoder {
            Self::Initialization(video.codec)
        } else {
            Self::Capture
        }
    }
    pub fn packet(self) -> [u8; 2] {
        match self {
            Self::Unsupported(c) => [1, c as u8],
            Self::Initialization(c) => [2, c as u8],
            Self::HdrDisplay => [3, 0],
            Self::HdrFormat => [4, 0],
            Self::Chroma => [5, 0],
            Self::HdrInit => [6, 0],
            Self::ChromaInit => [7, 0],
            Self::Capture => [8, 0],
            Self::TenBit => [9, 0],
        }
    }
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        match bytes {
            [1, c] => Ok(Self::Unsupported(VideoCodec::from_id((*c).into())?)),
            [2, c] => Ok(Self::Initialization(VideoCodec::from_id((*c).into())?)),
            [3, 0] => Ok(Self::HdrDisplay),
            [4, 0] => Ok(Self::HdrFormat),
            [5, 0] => Ok(Self::Chroma),
            [6, 0] => Ok(Self::HdrInit),
            [7, 0] => Ok(Self::ChromaInit),
            [8, 0] => Ok(Self::Capture),
            [9, 0] => Ok(Self::TenBit),
            _ => anyhow::bail!("invalid host encoder report"),
        }
    }
}
impl std::fmt::Display for EncoderIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HdrDisplay => f.write_str("Enable Windows HDR on the selected host display or turn off HDR in Settings."),
            Self::HdrFormat => f.write_str("The host video path does not support 10-bit HDR. Choose another GPU or turn off HDR."),
            Self::Chroma => f.write_str("The host cannot use HEVC 4:4:4 on this GPU. Turn off full chroma or change GPU."),
            Self::HdrInit => f.write_str("HDR startup failed on the host. Check the display and GPU settings or turn off HDR."),
            Self::ChromaInit => f.write_str("HEVC 4:4:4 startup failed on the host. Check the GPU driver or turn off full chroma."),
            Self::TenBit=>f.write_str("The host could not start 10-bit SDR. Check GPU support or select 8-bit video."), Self::Capture => f.write_str("The host could not start desktop capture. Check the selected display and GPU."),
            Self::Unsupported(c) => write!(f,"The host GPU does not support {} encoding with this driver. Choose another GPU or codec.",c.label()),
            Self::Initialization(c) => write!(f,"The host could not start {} encoding. Check the GPU driver or try another format.",c.label()),
        }
    }
}
impl std::error::Error for EncoderIssue {}
#[test]
fn encoder_reports_are_bounded_and_distinguish_unsupported_from_init() {
    for c in VideoCodec::ALL {
        for issue in [
            EncoderIssue::Unsupported(c),
            EncoderIssue::Initialization(c),
        ] {
            assert_eq!(EncoderIssue::parse(&issue.packet()).unwrap(), issue);
            assert!(issue.to_string().contains(c.label()));
            assert_eq!(
                issue.to_string().contains("does not support"),
                matches!(issue, EncoderIssue::Unsupported(_))
            );
        }
    }
    for issue in [
        EncoderIssue::TenBit,
        EncoderIssue::HdrDisplay,
        EncoderIssue::HdrFormat,
        EncoderIssue::Chroma,
        EncoderIssue::HdrInit,
        EncoderIssue::ChromaInit,
        EncoderIssue::Capture,
    ] {
        assert_eq!(EncoderIssue::parse(&issue.packet()).unwrap(), issue);
        assert!(!issue.to_string().is_empty());
    }
    for bytes in [&[][..], &[1], &[1, 0], &[2, 4], &[0, 1], &[2, 1, 1]] {
        assert!(EncoderIssue::parse(bytes).is_err());
    }
}
/// Encoding policy is shared; Windows only translates it to documented APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Video {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub evohevc: bool,
    #[serde(default)]
    pub codec: VideoCodec,
    #[serde(default)]
    pub hdr: bool,
    #[serde(default)]
    pub ten_bit: bool,
    #[serde(default)]
    pub full_chroma: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}
impl Video {
    /// Compare the coded samples with the requested format before presentation.
    pub fn matches_samples(self, depth: u32, chroma: u32) -> bool {
        depth == if self.is_10bit() { 10 } else { 8 }
            && chroma == if self.full_chroma { 3 } else { 1 }
    }
    pub fn is_10bit(self) -> bool {
        self.hdr || self.ten_bit
    }
    pub const MAXIMUM: Self = Self {
        evohevc: false,
        codec: VideoCodec::H264,
        hdr: false,
        ten_bit: false,
        full_chroma: false,
        width: 7680,
        height: 4320,
        fps: 240,
        bitrate: 200_000_000,
    };
    pub fn validate(self) -> Result<Self> {
        ensure!(
            !self.evohevc
                || (self.codec == VideoCodec::Hevc
                    && !self.is_10bit()
                    && !self.full_chroma
                    && matches!((self.width, self.height), (1280, 720) | (1920, 1080))),
            "EvoHEVC requires HEVC 8-bit SDR 4:2:0 at 720p or 1080p"
        );
        ensure!(
            self.codec != VideoCodec::H264 || !(self.is_10bit() || self.full_chroma),
            "advanced color requires HEVC or AV1"
        );
        ensure!(
            !self.full_chroma || self.codec == VideoCodec::Hevc,
            "AV1 Main does not support 4:4:4"
        );
        if self.width < 64
            || self.height < 64
            || self.width > Self::MAXIMUM.width
            || self.height > Self::MAXIMUM.height
        {
            bail!("video size outside 64..7680 x 64..4320");
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            bail!("NV12 dimensions must be even");
        }
        if !(1..=Self::MAXIMUM.fps).contains(&self.fps)
            || !(100_000..=Self::MAXIMUM.bitrate).contains(&self.bitrate)
        {
            bail!("invalid frame rate or bitrate");
        }
        Ok(self)
    }
    pub fn duration_100ns(self) -> i64 {
        10_000_000 / i64::from(self.fps)
    }
}
impl Default for Video {
    fn default() -> Self {
        Self {
            evohevc: false,
            codec: VideoCodec::H264,
            hdr: false,
            ten_bit: false,
            full_chroma: false,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 20_000_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_file_contains_authorization_only_and_protocol_limits_are_not_defaults() {
        let directory = std::env::temp_dir().join(format!(
            "evo-host-config-{}",
            crate::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("host.json");
        let auth = serde_json::json!({"identity":directory.join("host.dpapi"),"peer":nostr::prelude::Keys::generate().public_key().to_hex()});
        std::fs::write(&path, serde_json::to_vec(&auth).unwrap()).unwrap();
        let settings = Settings::read_host(&path).unwrap();
        assert!(
            settings.permissions.input
                && settings.permissions.audio
                && settings.permissions.display
        );
        assert_eq!(settings.mode().unwrap(), crate::route::Mode::Automatic);
        assert!(Video::MAXIMUM.validate().is_ok());
        assert_ne!(settings.video, Video::MAXIMUM);
        for field in [
            "permissions",
            "video",
            "slice_rows",
            "route",
            "encoder",
            "relays",
        ] {
            let mut invalid = auth.clone();
            invalid[field] = serde_json::Value::Null;
            std::fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(Settings::read_host(&path).is_err());
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn settings_validate_routes_peers_relays_and_bounded_files_without_secrets() {
        use nostr::prelude::*;
        let public = Keys::generate().public_key().to_hex();
        let mut data = serde_json::json!({"identity":"synthetic.dpapi","peer":public,"relays":["wss://one.example","wss://two.example"],"route":"automatic"});
        let mut no_route = data.clone();
        no_route.as_object_mut().unwrap().remove("route");
        let defaulted: Settings = serde_json::from_value(no_route).unwrap();
        assert_eq!(defaulted.route, "automatic");
        defaulted.validate().unwrap();
        assert_eq!(defaulted.permissions, Default::default());
        let mut consent = data.clone();
        consent["permissions"] = serde_json::json!({"input":true,"audio":true});
        let mut v: Settings = serde_json::from_value(consent).unwrap();
        assert!(v.permissions.input && v.permissions.audio && !v.permissions.display);
        v.slice_rows = 999;
        assert!(v.validate().is_err());
        for route in [
            "automatic",
            "direct",
            "relay",
            "turn-udp",
            "turn-tcp",
            "turn-tls",
        ] {
            data["route"] = route.into();
            let settings: Settings = serde_json::from_value(data.clone()).unwrap();
            assert!(settings.validate().is_ok());
        }
        for (field, value) in [
            ("route", serde_json::json!("other")),
            ("peer", serde_json::json!("bad")),
            ("relays", serde_json::json!([])),
            (
                "relays",
                serde_json::json!(["ws://one.example", "wss://two.example"]),
            ),
            (
                "relays",
                serde_json::json!(["wss://user:secret@one.example", "wss://two.example"]),
            ),
            (
                "video",
                serde_json::json!({"width":0,"height":1080,"fps":60,"bitrate":20000000}),
            ),
        ] {
            let mut bad = data.clone();
            bad[field] = value;
            assert!(serde_json::from_value::<Settings>(bad)
                .unwrap()
                .validate()
                .is_err());
        }
        let path = std::env::temp_dir().join(format!(
            "evoparseq-config-fixture-{}.json",
            crate::signaling::session_id().unwrap()
        ));
        std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(Settings::read(&path).is_ok());
        std::fs::write(&path, b"invalid").unwrap();
        assert!(Settings::read(&path).is_err());
        std::fs::write(&path, vec![0; 16385]).unwrap();
        assert!(Settings::read(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(Settings::read(&path).is_err());
    }
    #[test]
    fn geometry_rate_and_time_are_checked_before_platform_calls() {
        let valid = Video::default();
        assert_eq!(valid.validate().unwrap(), valid);
        assert_eq!(valid.duration_100ns(), 166_666);
        for (width, height) in [
            (0, 1080),
            (1920, 0),
            (7682, 1080),
            (1920, 4322),
            (1919, 1080),
            (1920, 1079),
        ] {
            assert!(Video {
                width,
                height,
                ..valid
            }
            .validate()
            .is_err());
        }
        for fps in [0, 241] {
            assert!(Video { fps, ..valid }.validate().is_err());
        }
        for bitrate in [0, 99_999, 200_000_001] {
            assert!(Video { bitrate, ..valid }.validate().is_err());
        }
        for fps in [1, 240] {
            assert!(Video { fps, ..valid }.validate().is_ok());
        }
        for bitrate in [100_000, 200_000_000] {
            assert!(Video { bitrate, ..valid }.validate().is_ok());
        }
        assert!(serde_json::from_str::<Video>(
            r#"{"width":1920,"height":1080,"fps":60,"bitrate":20000000,"software":true}"#
        )
        .is_err());
    }

    #[test]
    fn omitted_relays_select_automatic_discovery_and_cache_cannot_replace_config() {
        let directory = std::env::temp_dir().join(format!(
            "evoparseq-auto-settings-{}",
            crate::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        let identity = directory.join("identity.dpapi");
        let data = serde_json::json!({"identity":identity,"peer":nostr::prelude::Keys::generate().public_key().to_hex(),"route":"direct"});
        let settings: Settings = serde_json::from_value(data.clone()).unwrap();
        assert!(settings.relays.is_none());
        settings.validate().unwrap();
        let config = directory.join("settings.json");
        std::fs::write(&config, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(Settings::read(&config).is_ok());
        let cache = settings.cache_path();
        std::fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(Settings::read(&cache).is_err());
        let alias = directory.join(".").join(cache.file_name().unwrap());
        assert!(Settings::read(&alias).is_err());
        std::fs::remove_file(cache).unwrap();
        std::fs::remove_file(config).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }
}
