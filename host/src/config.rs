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
    pub slice_rows: u32,
    #[serde(default)]
    pub permissions: crate::control::Permissions,
    pub identity: PathBuf,
    pub peer: String,
    #[serde(default)]
    pub relays: Option<Vec<String>>,
    #[serde(default)]
    pub video: Video,
    #[serde(default = "default_route")]
    pub route: String,
}
fn default_route() -> String {
    "automatic".into()
}
impl Settings {
    pub fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(16 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 16 * 1024, "settings file too large");
        let settings: Self = serde_json::from_slice(&bytes)?;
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
        self.video.validate()?;
        ensure!(
            self.slice_rows <= self.video.height.div_ceil(16),
            "too many macroblock rows"
        );
        self.mode()?;
        crate::secure::nostr_address(&self.peer)?;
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
            "direct" => Ok(Mode::DirectOnly),
            "relay" => Ok(Mode::RelayOnly),
            "turn-udp" => Ok(Mode::TurnUdpOnly),
            "turn-tcp" => Ok(Mode::TurnTcpOnly),
            "turn-tls" => Ok(Mode::TurnTlsOnly),
            _ => bail!("unknown route mode"),
        }
    }
}

/// Encoding policy is shared; Windows only translates it to documented APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}
impl Video {
    pub fn validate(self) -> Result<Self> {
        if self.width < 64 || self.height < 64 || self.width > 7680 || self.height > 4320 {
            bail!("video size outside 64..7680 x 64..4320");
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            bail!("H.264 NV12 dimensions must be even");
        }
        if !(1..=240).contains(&self.fps) || !(100_000..=200_000_000).contains(&self.bitrate) {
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
