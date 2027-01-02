//! Host-book validation, storage decisions and presentation state. No widgets,
//! codecs, network clients, passwords or platform-protected secret bytes.
use anyhow::{ensure, Context, Result};
use nostr::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub const MAX_HOSTS: usize = 64;
const MAX_FILE: usize = 64 * 1024;
pub const TITLE: &str = "EvoParseq";
pub const HOST_LABEL: &str = "Host public key";
pub const OWN_LABEL: &str = "Your client public key";
pub const ACTIONS: [&str; 4] = ["Add host", "Remove", "Copy client key", "Connect"];
pub const SUBTITLE: &str = "Your computers, your connection";
#[derive(Default)]
pub struct Options {
    pub identity: Option<PathBuf>,
    pub log: Option<PathBuf>,
}
impl Options {
    pub fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Self> {
        let mut options = Self::default();
        // Accept existing shortcuts. EvoHEVC always uses CPU CABAC.
        let mut legacy_cpu_flag = false;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let slot = match arg.to_str() {
                Some("--evohevc-cpu") => {
                    ensure!(!legacy_cpu_flag, "Option specified more than once");
                    legacy_cpu_flag = true;
                    continue;
                }
                Some("--identity") => &mut options.identity,
                Some("--log") => &mut options.log,
                _ => anyhow::bail!(
                    "Usage: EvoParseq [--identity <identity.dpapi>] [--log <diagnostics.jsonl>]"
                ),
            };
            ensure!(slot.is_none(), "Option specified more than once");
            *slot = Some(PathBuf::from(
                args.next().context("Option requires a path")?,
            ));
        }
        if let Some(log) = &options.log {
            ensure!(
                log.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl")),
                "Use a separate .jsonl diagnostic file"
            );
        }
        Ok(options)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub name: String,
    pub public_key: String,
    #[serde(default)]
    pub encoder: Option<crate::connection_settings::GpuPreference>,
    #[serde(default)]
    pub gpus: Vec<crate::connection_settings::GpuPreference>,
}
impl Host {
    pub fn new(name: &str, key: &str) -> Result<Self> {
        ensure!(
            !key.trim().is_empty() && key.len() <= 512,
            "Enter a valid host public key"
        );
        let key = key.trim();
        let text = evoparseq_core::pairing_qr::pairing_text(key);
        let public_key = if text != key || text.starts_with(evoparseq_core::secure::KEY_PREFIX) {
            evoparseq_core::secure::Peer::parse(text)?.to_string()
        } else {
            PublicKey::parse(key)
                .context("Enter a valid host public key")?
                .to_hex()
        };
        let name = if name.trim().is_empty() {
            public_key[..12].to_string()
        } else {
            name.trim().to_string()
        };
        ensure!(
            name.chars().count() <= 64 && !name.chars().any(char::is_control),
            "Host name must contain at most 64 printable characters"
        );
        Ok(Self {
            name,
            public_key,
            encoder: None,
            gpus: Vec::new(),
        })
    }
    pub fn validate(&self) -> Result<()> {
        let canonical = Self::new(&self.name, &self.public_key)?;
        ensure!(
            canonical.name == self.name
                && canonical.public_key == self.public_key
                && self.gpus.len() <= 16,
            "Invalid saved host"
        );
        for encoder in self.encoder.iter().chain(&self.gpus) {
            evoparseq_core::config::Stream {
                encoder: Some(encoder.clone()),
                ..Default::default()
            }
            .validate()?;
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Book {
    #[serde(default, skip_serializing_if = "DisplayModes::is_default")]
    pub display_modes: DisplayModes,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vrr: bool,
    #[serde(default)]
    pub zero_copy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<crate::connection_settings::GpuPreference>,
    #[serde(default)]
    pub controls: crate::session_controls::Controls,
    #[serde(default)]
    pub logging: bool,
    #[serde(default)]
    pub defaults: evoparseq_core::control::SessionDefaults,
    pub version: u8,
    #[serde(default)]
    pub window_size: crate::desktop::WindowSize,
    #[serde(default)]
    pub appearance: crate::desktop::Appearance,
    pub hosts: Vec<Host>,
    pub video: evoparseq_core::config::Video,
    #[serde(default)]
    pub slice_rows: u32,
    #[serde(default)]
    pub network: crate::network::Settings,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionMode {
    #[default]
    Shared,
    Monitor,
    Fixed(u32, u32),
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModes(pub [ResolutionMode; 3]);
impl DisplayModes {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub fn validate(self, video: evoparseq_core::config::Video, rows: u32) -> Result<()> {
        for (i, mode) in self.0.into_iter().enumerate() {
            if let ResolutionMode::Fixed(width, height) = mode {
                ensure!(i != 0, "Primary size belongs to video settings");
                evoparseq_core::control::LiveVideo {
                    video: evoparseq_core::config::Video {
                        width,
                        height,
                        ..video
                    },
                    slice_rows: rows,
                }
                .validate()?;
            }
        }
        Ok(())
    }
}
impl Default for Book {
    fn default() -> Self {
        Self {
            zero_copy: false,
            display_modes: Default::default(),
            vrr: false,
            decoder: None,
            controls: Default::default(),
            defaults: Default::default(),
            version: 1,
            logging: false,
            window_size: Default::default(),
            appearance: Default::default(),
            hosts: Vec::new(),
            video: Default::default(),
            slice_rows: 0,
            network: Default::default(),
        }
    }
}
impl Book {
    pub fn validate(&self) -> Result<()> {
        self.defaults.validate()?;
        if let Some(gpu) = &self.decoder {
            ensure!(
                !gpu.name.is_empty()
                    && gpu.name.len() <= 256
                    && !gpu.name.chars().any(char::is_control),
                "Invalid local decoder GPU"
            );
        }
        ensure!(
            self.version == 1 && self.hosts.len() <= MAX_HOSTS,
            "Unsupported or oversized host list"
        );
        self.video.validate()?;
        self.display_modes.validate(self.video, self.slice_rows)?;
        evoparseq_core::control::LiveVideo {
            video: self.video,
            slice_rows: self.slice_rows,
        }
        .validate()?;
        self.window_size.validate()?;
        self.network.validate()?;
        let mut keys = std::collections::BTreeSet::new();
        for host in &self.hosts {
            host.validate()?;
            ensure!(
                keys.insert(&host.public_key),
                "Invalid or duplicate saved host"
            );
        }
        Ok(())
    }
    pub fn add(&mut self, host: Host) -> Result<()> {
        ensure!(self.hosts.len() < MAX_HOSTS, "The host list is full");
        ensure!(
            !self.hosts.iter().any(|h| h.public_key == host.public_key),
            "This host is already saved"
        );
        host.validate()?;
        self.hosts.push(host);
        Ok(())
    }
    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.hosts.len() {
            return false;
        }
        self.hosts.remove(index);
        true
    }
    pub fn load(path: &Path) -> Result<Self> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= MAX_FILE, "Saved host list is too large");
        let mut book: Self = serde_json::from_slice(&bytes).context("Cannot read saved hosts")?;
        if book.defaults.display == 1 {
            book.defaults.display = 2;
        }
        if book.defaults.input == 2 {
            book.defaults.input = evoparseq_core::control::RELATIVE;
        }
        book.validate()?;
        Ok(book)
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec_pretty(self)?;
        ensure!(bytes.len() <= MAX_FILE, "Saved host list is too large");
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".{}.tmp", evoparseq_core::signaling::session_id()?));
        let temporary = PathBuf::from(name);
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temporary, path)?;
            Ok::<_, anyhow::Error>(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Connecting,
    Receiving,
    Failed,
}
#[derive(Clone, Debug, Default)]
pub struct Connection {
    pub phase: Phase,
}
impl Connection {
    pub fn start(&mut self) -> Result<()> {
        ensure!(!self.busy(), "A connection is already active");
        self.phase = Phase::Connecting;
        Ok(())
    }
    pub fn receiving(&mut self) {
        if self.busy() {
            self.phase = Phase::Receiving;
        }
    }
    pub fn finish(&mut self, failed: bool) {
        self.phase = if failed { Phase::Failed } else { Phase::Idle };
    }
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Connecting | Phase::Receiving)
    }
    pub fn text(&self) -> &'static str {
        match self.phase {
            Phase::Idle => "Select a host to connect.",
            Phase::Connecting => "Connecting...",
            Phase::Receiving => "Receiving video",
            Phase::Failed => "Connection failed. Check the host and the permitted client key.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_line_is_explicit_bounded_and_never_uses_legacy_login_modes() {
        let parse = |args: &[&str]| Options::parse(args.iter().map(std::ffi::OsString::from));
        let options = parse(&["--identity", "local.dpapi", "--log", "connection.jsonl"]).unwrap();
        assert_eq!(options.identity.unwrap(), PathBuf::from("local.dpapi"));
        assert_eq!(options.log.unwrap(), PathBuf::from("connection.jsonl"));
        assert!(parse(&[]).unwrap().identity.is_none());
        assert_eq!(
            parse(&["--evohevc-cpu", "--log", "test.jsonl"])
                .unwrap()
                .log,
            Some(PathBuf::from("test.jsonl"))
        );
        for args in [
            vec!["--evohevc-cpu"],
            vec!["--evohevc-cpu", "--log", "test.jsonl"],
            vec!["--log", "test.jsonl", "--evohevc-cpu"],
            vec!["--identity", "test.dpapi", "--evohevc-cpu"],
        ] {
            assert!(parse(&args).is_ok());
        }
        assert!(parse(&["--evohevc-cpu", "--evohevc-cpu"]).is_err());
        assert!(parse(&["--evohevc-cpu", "unknown"]).is_err());
        for args in [
            vec!["--identity"],
            vec!["--log", "secret.dpapi"],
            vec!["--login"],
            vec!["--identity", "a", "--identity", "b"],
        ] {
            assert!(parse(&args).is_err());
        }
        assert!(Host::new("", "").is_err());
        assert!(Host::new("", "   ").is_err());
    }
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "evo-client-fixture-{}",
                evoparseq_core::signaling::session_id().unwrap()
            ));
            std::fs::create_dir(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn strong_pairing_bundle_roundtrips_without_truncating_the_pin() {
        let identity = evoparseq_core::secure::Identity::generate();
        let key = identity.public.to_string();
        assert_eq!(key.len(), 459);
        let host = Host::new("Studio", &key).unwrap();
        assert_eq!(host.public_key, key);
        let message = format!("EvoParseq public key: {key}");
        assert_eq!(
            Host::new("Studio", &format!(" {message}\r\n"))
                .unwrap()
                .public_key,
            key
        );
        for invalid in [
            format!("{message}!"),
            format!("Other {key}"),
            format!("EvoParseq public key: {}", "0".repeat(64)),
        ] {
            assert!(Host::new("Studio", &invalid).is_err());
        }
        let mut book = Book::default();
        book.add(host).unwrap();
        book.validate().unwrap();
        assert!(Host::new("Bad", &"x".repeat(513)).is_err());
    }
    #[test]
    fn keys_names_duplicates_and_limits_are_validated_without_profiles() {
        let key = Keys::generate().public_key();
        let hex = key.to_hex();
        assert_eq!(
            Host::new("  Desktop  ", &format!(" {hex} ")).unwrap().name,
            "Desktop"
        );
        assert_eq!(Host::new("", &hex).unwrap().name, &hex[..12]);
        assert_eq!(
            Host::new("TV", &key.to_bech32().unwrap())
                .unwrap()
                .public_key,
            hex
        );
        for (name, key) in [
            ("name", "bad".to_string()),
            ("name", "x".repeat(257)),
            ("bad\nname", hex.clone()),
        ] {
            assert!(Host::new(name, &key).is_err());
        }
        assert!(Host::new(&"a".repeat(65), &hex).is_err());
        let host = Host::new("a", &hex).unwrap();
        let mut book = Book::default();
        book.add(host.clone()).unwrap();
        assert!(book.add(host).is_err());
        assert!(!book.remove(1));
        assert!(book.remove(0));
        for i in 0..MAX_HOSTS {
            book.add(Host::new(&i.to_string(), &Keys::generate().public_key().to_hex()).unwrap())
                .unwrap();
        }
        assert!(book.add(Host::new("over", &hex).unwrap()).is_err());
        book.validate().unwrap();
        book.hosts.push(book.hosts[0].clone());
        assert!(book.validate().is_err());
        book.hosts.pop();
        book.version = 2;
        assert!(book.validate().is_err());
    }
    #[test]
    fn host_book_preserves_the_direct_surface_preference_between_desktop_builds() {
        let dir = Directory::new();
        let path = dir.0.join("hosts.json");
        let mut book = Book::default();
        book.add(Host::new("PC", &Keys::generate().public_key().to_hex()).unwrap())
            .unwrap();
        let mut saved = serde_json::to_value(&book).unwrap();
        saved.as_object_mut().unwrap().remove("zero_copy");
        let load = |value: &serde_json::Value| {
            std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
            Book::load(&path)
        };
        assert!(!load(&saved).unwrap().zero_copy);
        assert!(saved.get("vrr").is_none());
        assert!(!load(&saved).unwrap().vrr);
        for enabled in [true, false] {
            saved["vrr"] = serde_json::json!(enabled);
            saved["zero_copy"] = serde_json::json!(enabled);
            let mut loaded = load(&saved).unwrap();
            assert_eq!(loaded.hosts, book.hosts);
            loaded.defaults.display = 5;
            loaded.save(&path).unwrap();
            let reopened = Book::load(&path).unwrap();
            assert_eq!(reopened.zero_copy, enabled);
            assert_eq!(reopened.vrr, enabled);
            assert_eq!(reopened.hosts, book.hosts);
            assert_eq!(reopened.defaults.display, 5);
        }
        saved["zero_copy"] = serde_json::json!("yes");
        assert!(load(&saved).is_err());
        saved["zero_copy"] = serde_json::json!(true);
        saved["unknown_setting"] = serde_json::json!(false);
        assert!(load(&saved).is_err());
    }
    #[test]
    fn public_book_roundtrip_is_bounded_and_keeps_identity_out_of_storage() {
        let dir = Directory::new();
        let path = dir.0.join("hosts.json");
        let mut book = Book::load(&path).unwrap();
        assert!(book.hosts.is_empty());
        book.add(Host::new("PC", &Keys::generate().public_key().to_hex()).unwrap())
            .unwrap();
        book.save(&path).unwrap();
        book.save(&path).unwrap();
        assert_eq!(Book::load(&path).unwrap().hosts, book.hosts);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("identity") && !raw.contains("secret"));
        std::fs::write(&path, vec![0; MAX_FILE + 1]).unwrap();
        assert!(Book::load(&path).is_err());
        std::fs::write(&path, b"{}").unwrap();
        assert!(Book::load(&path).is_err());
        assert!(book.save(&dir.0.join("missing/hosts.json")).is_err());
        book.hosts[0].public_key = "bad".into();
        assert!(book.save(&path).is_err());
    }
    #[test]
    fn lifecycle_blocks_duplicate_connections_and_clears_previous_session() {
        let mut state = Connection::default();
        assert!(!state.busy());
        assert!(state.text().contains("Select"));
        state.start().unwrap();
        assert!(state.start().is_err());
        assert!(state.text().contains("Connecting"));
        state.receiving();
        assert!(state.text().contains("Receiving"));
        state.finish(true);
        assert!(state.text().contains("failed"));
        state.start().unwrap();
        state.finish(false);
        assert_eq!(state.phase, Phase::Idle);
        state.receiving();
        assert_eq!(state.phase, Phase::Idle);
    }
}

#[cfg(test)]
mod logging_preference_tests {
    #[test]
    fn old_books_default_to_disabled_and_saved_books_retain_the_switch() {
        let mut old = serde_json::to_value(super::Book::default()).unwrap();
        old.as_object_mut().unwrap().remove("logging");
        let mut book: super::Book = serde_json::from_value(old).unwrap();
        assert!(!book.logging);
        book.logging = true;
        let saved = serde_json::to_vec(&book).unwrap();
        assert!(
            serde_json::from_slice::<super::Book>(&saved)
                .unwrap()
                .logging
        );
        book.validate().unwrap();
    }
}
