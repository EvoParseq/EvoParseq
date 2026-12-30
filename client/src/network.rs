//! Client-owned TURN policy and credential lifecycle. No widgets or media frames.
use anyhow::{bail, ensure, Context, Result};
use evoparseq_core::{
    route::Attempt,
    transport::{Turn, TurnProvider},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Route {
    #[default]
    Automatic,
    TurnUdp,
    TurnTcp,
    TurnTls,
    #[serde(alias = "automatic-tailcat", alias = "tailcat-only")]
    DirectThenTailcat,
}
impl Route {
    pub const LABELS: &'static [&'static str] = &[
        "Automatic (direct preferred)",
        "TURN: UDP",
        "TURN: TCP",
        "TURN: TLS",
        "Direct + Tailcat",
    ];
    pub fn tailcat(self) -> bool {
        self == Self::DirectThenTailcat
    }
    pub fn automatic(self) -> bool {
        matches!(self, Self::Automatic | Self::DirectThenTailcat)
    }
    pub fn explanation(self) -> &'static str {
        if self.tailcat() {
            "Direct first, then Tailcat. Cloudflare TURN is skipped. DERP and unknown paths are limited to 10 Mbps."
        } else if self == Self::Automatic {
            "Direct preferred on LAN, VPN and Internet; optional Cloudflare TURN fallback."
        } else {
            "TURN-only mode: direct connections are skipped, including over a VPN."
        }
    }
    pub fn from_index(index: usize) -> Result<Self> {
        match index {
            0 => Ok(Self::Automatic),
            1 => Ok(Self::TurnUdp),
            2 => Ok(Self::TurnTcp),
            3 => Ok(Self::TurnTls),
            4 => Ok(Self::DirectThenTailcat),
            _ => bail!("Select a valid connection route"),
        }
    }
    pub fn index(self) -> usize {
        match self {
            Self::Automatic => 0,
            Self::TurnUdp => 1,
            Self::TurnTcp => 2,
            Self::TurnTls => 3,
            Self::DirectThenTailcat => 4,
        }
    }
    pub fn mode(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::TurnUdp => "turn-udp",
            Self::TurnTcp => "turn-tcp",
            Self::TurnTls => "turn-tls",
            Self::DirectThenTailcat => "direct-then-tailcat",
        }
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_route: Option<Route>,
    pub route: Route,
    pub enabled: bool,
    pub port_mapping: bool,
    #[cfg(any(windows, target_os = "linux"))]
    pub pause_bgscan: bool,
    // Older builds only asked about Wi-Fi. Require a fresh opt-in for location.
    #[cfg(target_os = "linux")]
    pub pause_location: bool,
    #[cfg(target_os = "linux")]
    pub wifi_reconnect: bool,
    pub turn_key_id: String,
    pub protected_api_token: Vec<u8>,
    pub ttl: u32,
    pub cache_credentials: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            previous_route: None,
            route: Route::Automatic,
            enabled: false,
            port_mapping: false,
            #[cfg(any(windows, target_os = "linux"))]
            pause_bgscan: false,
            #[cfg(target_os = "linux")]
            pause_location: false,
            #[cfg(target_os = "linux")]
            wifi_reconnect: false,
            turn_key_id: String::new(),
            protected_api_token: Vec::new(),
            ttl: 3600,
            cache_credentials: true,
        }
    }
}
impl Settings {
    pub fn turn_active(&self) -> bool {
        self.enabled && !self.route.tailcat()
    }
    pub fn invalidates_cache(&self, old: &Self) -> bool {
        self.turn_key_id != old.turn_key_id
            || self.protected_api_token != old.protected_api_token
            || self.ttl != old.ttl
            || !self.cache_credentials
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.turn_key_id.len() <= 256 && self.protected_api_token.len() <= 16384,
            "Cloudflare settings exceed limits"
        );
        ensure!(
            self.route.automatic() || self.enabled,
            "TURN-only mode requires Cloudflare TURN to be enabled"
        );
        if self.turn_active() {
            ensure!(
                !self.turn_key_id.is_empty()
                    && self
                        .turn_key_id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
                "Enter a valid Cloudflare TURN Key ID"
            );
            ensure!(
                !self.protected_api_token.is_empty(),
                "Enter the TURN key API token"
            );
            ensure!(
                (120..=86400).contains(&self.ttl),
                "Credential lifetime must be 120–86400 seconds"
            );
        }
        Ok(())
    }
    pub fn updated(
        &self,
        draft: Draft,
        protect: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        let mut next = Self {
            previous_route: draft.route.tailcat().then_some(draft.normal),
            route: draft.route,
            enabled: draft.enabled,
            port_mapping: draft.port_mapping,
            #[cfg(any(windows, target_os = "linux"))]
            pause_bgscan: draft.pause_bgscan,
            #[cfg(target_os = "linux")]
            pause_location: draft.pause_bgscan && draft.location_consent,
            #[cfg(target_os = "linux")]
            wifi_reconnect: draft.pause_bgscan && draft.wifi_reconnect,
            turn_key_id: draft.key_id.trim().into(),
            ttl: draft
                .ttl
                .trim()
                .parse()
                .context("Enter a credential lifetime in seconds")?,
            cache_credentials: draft.cache,
            ..self.clone()
        };
        if draft.forget {
            next.protected_api_token.clear();
        }
        if !draft.token.is_empty() {
            ensure!(
                draft.token.len() <= 4096
                    && !draft.token.trim().is_empty()
                    && !draft.token.contains(['\r', '\n']),
                "Enter a valid TURN key API token"
            );
            next.protected_api_token = protect(draft.token.as_bytes())?;
        }
        next.validate()?;
        Ok(next)
    }
}
pub struct Draft {
    normal: Route,
    pub route: Route,
    pub enabled: bool,
    pub port_mapping: bool,
    #[cfg(any(windows, target_os = "linux"))]
    pub pause_bgscan: bool,
    #[cfg(target_os = "linux")]
    pub location_consent: bool,
    #[cfg(target_os = "linux")]
    pub wifi_reconnect: bool,
    pub key_id: String,
    pub token: Zeroizing<String>,
    pub ttl: String,
    pub cache: bool,
    pub forget: bool,
}
impl Draft {
    pub fn use_tailcat(&mut self, active: bool) {
        if active && !self.route.tailcat() {
            self.normal = self.route;
            self.route = Route::DirectThenTailcat;
        }
        if !active && self.route.tailcat() {
            self.route = self.normal;
        }
    }
    pub fn new(settings: &Settings) -> Self {
        Self {
            normal: if settings.route.tailcat() {
                settings
                    .previous_route
                    .filter(|r| !r.tailcat())
                    .unwrap_or_default()
            } else {
                settings.route
            },
            route: settings.route,
            enabled: settings.enabled,
            port_mapping: settings.port_mapping,
            #[cfg(any(windows, target_os = "linux"))]
            pause_bgscan: settings.wifi_guard_enabled(),
            #[cfg(target_os = "linux")]
            location_consent: settings.wifi_guard_enabled(),
            #[cfg(target_os = "linux")]
            wifi_reconnect: settings.wifi_guard_enabled() && settings.wifi_reconnect,
            key_id: settings.turn_key_id.clone(),
            token: Zeroizing::new(String::new()),
            ttl: settings.ttl.to_string(),
            cache: settings.cache_credentials,
            forget: false,
        }
    }
}
pub const KEY_LABEL: &str = "Cloudflare TURN Key ID";
pub const TOKEN_LABEL: &str = "TURN key API token";
pub const TOKEN_HELP: &str = "The secret for this TURN key. Leave blank to keep your saved token.";
pub const TTL_LABEL: &str = "Credential lifetime (seconds, 120–86400)";
pub const MAP_LABEL: &str = "Allow temporary UDP port mapping (PCP / NAT-PMP)";
#[cfg(any(windows, target_os = "linux"))]
impl Settings {
    pub fn wifi_guard_enabled(&self) -> bool {
        #[cfg(windows)]
        {
            self.pause_bgscan
        }
        #[cfg(target_os = "linux")]
        {
            self.pause_bgscan && self.pause_location
        }
    }
}
#[cfg(any(windows, target_os = "linux"))]
pub const BGSCAN_LABEL: &str = "Reduce background scans while streaming over Wi-Fi";
#[cfg(any(windows, target_os = "linux"))]
pub const CLEAR_WIFI_GUARD: &str = "Clear saved Wi-Fi preference";
#[cfg(any(windows, target_os = "linux"))]
pub const BGSCAN_HELP: &str = "Uses available controls only. Roaming may be delayed. If available, pausing location affects all your apps. Other scans can still run.";
#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ScanSupport {
    #[default]
    Checking,
    Compatible,
    Managed,
    LocationOnly,
    DirectAndLocation,
    ManagedAndLocation,
    Denied,
    Unavailable,
}
#[cfg(any(windows, target_os = "linux"))]
impl ScanSupport {
    pub fn with_location(self, supported: bool) -> Self {
        if !supported {
            return self;
        }
        match self {
            Self::Managed | Self::ManagedAndLocation => Self::ManagedAndLocation,
            Self::Compatible | Self::DirectAndLocation => Self::DirectAndLocation,
            _ => Self::LocationOnly,
        }
    }

    pub fn reconnect(self) -> bool {
        matches!(self, Self::Managed | Self::ManagedAndLocation)
    }

    pub fn available(self) -> bool {
        !matches!(self, Self::Checking | Self::Denied | Self::Unavailable)
    }
    pub fn location_label(self) -> &'static str {
        match self {
            Self::Checking => "Checking location services…",
            Self::LocationOnly | Self::DirectAndLocation | Self::ManagedAndLocation => {
                "Location services · GNOME location pause available (GeoClue)."
            }
            _ => "Location services · Unavailable, skipped.",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Checking => "Checking Wi-Fi support…",
            Self::Managed | Self::ManagedAndLocation => "Wi-Fi · NetworkManager reconnects before streaming and on exit. This interrupts other apps and disables roaming. The current Wi-Fi key is reused in memory only.",
            Self::Compatible | Self::DirectAndLocation => {
                "Wi-Fi · Background scan control available. Write access is checked when streaming starts."
            }
            Self::Denied => "Access denied by the system Wi-Fi service.",
            Self::Unavailable | Self::LocationOnly => {
                "Wi-Fi · Background scan control unavailable, skipped."
            }
        }
    }
}
pub const MAP_HELP:&str="Direct connections only. Requests a temporary opening on this router and, if allowed locally, on the host router.";
pub const ENABLE_LABEL: &str = "Use Cloudflare TURN fallback";
pub const CACHE_LABEL: &str = "Reuse unexpired credentials until EvoParseq closes";
pub const FORGET_LABEL: &str = "Forget saved token";

struct Cached {
    key_id: String,
    protected: Vec<u8>,
    ttl: u32,
    issued: Instant,
    turn: Turn,
    urls: Vec<String>,
}
#[derive(Clone, Default)]
pub struct Service {
    cache: Arc<Mutex<Option<Cached>>>,
    #[cfg(target_os = "linux")]
    open_token: Option<fn(&[u8]) -> Result<Zeroizing<String>>>,
}
impl Service {
    #[cfg(target_os = "linux")]
    pub fn with_storage(open: fn(&[u8]) -> Result<Zeroizing<String>>) -> Self {
        Self {
            open_token: Some(open),
            ..Default::default()
        }
    }
    pub fn clear(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    pub fn provider(&self, settings: Settings) -> Provider {
        Provider {
            settings,
            service: self.clone(),
            #[cfg(test)]
            endpoint: None,
        }
    }
}
pub struct Provider {
    settings: Settings,
    service: Service,
    #[cfg(test)]
    endpoint: Option<String>,
}
fn carrier_url(attempt: Attempt) -> Result<&'static str> {
    match attempt {
        Attempt::TurnUdp => Ok("turn:turn.cloudflare.com:3478?transport=udp"),
        Attempt::TurnTcp => Ok("turn:turn.cloudflare.com:3478?transport=tcp"),
        Attempt::TurnTls => Ok("turns:turn.cloudflare.com:443?transport=tcp"),
        Attempt::Direct | Attempt::Tailcat => {
            bail!("Direct connections do not request TURN credentials")
        }
    }
}
fn parse(raw: &[u8], url: &str, expires: u64, now: u64) -> Result<(Turn, Vec<String>)> {
    let response: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|_| anyhow::anyhow!("Invalid Cloudflare credential response"))?;
    let entries = response["iceServers"]
        .as_array()
        .filter(|v| v.len() <= 32)
        .context("Invalid Cloudflare ICE servers")?;
    for entry in entries {
        let urls: Vec<String> = if let Some(one) = entry["urls"].as_str() {
            vec![one.into()]
        } else {
            entry["urls"]
                .as_array()
                .filter(|v| v.len() <= 16)
                .context("Invalid Cloudflare ICE URLs")?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .context("Invalid Cloudflare ICE URL")
                })
                .collect::<Result<_>>()?
        };
        ensure!(
            urls.iter().all(|value| value.len() <= 2048),
            "Cloudflare ICE URL exceeds limit"
        );
        if !urls.iter().any(|value| value == url) {
            continue;
        }
        let turn = Turn {
            username: entry["username"]
                .as_str()
                .context("Missing TURN username")?
                .into(),
            password: entry["credential"]
                .as_str()
                .context("Missing TURN password")?
                .into(),
            expires,
        };
        turn.validate(now)?;
        return Ok((turn, urls));
    }
    bail!("Cloudflare did not return the selected TURN carrier")
}
impl TurnProvider for Provider {
    #[cfg(windows)]
    fn pause_bgscan(&self) -> bool {
        self.settings.wifi_guard_enabled()
    }
    fn port_mapping(&self) -> bool {
        self.settings.route.automatic() && self.settings.port_mapping
    }
    fn available(&self) -> bool {
        self.settings.turn_active()
    }
    async fn credentials(&mut self, attempt: Attempt) -> Result<Turn> {
        self.settings.validate()?;
        ensure!(
            self.settings.turn_active(),
            "Configure Cloudflare TURN in Settings / Network"
        );
        let url = carrier_url(attempt)?;
        let now = evoparseq_core::signaling::unix_seconds()?;
        if self.settings.cache_credentials {
            let cache = self.service.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cache) = cache.as_ref().filter(|cache| {
                cache.key_id == self.settings.turn_key_id
                    && cache.protected == self.settings.protected_api_token
                    && cache.ttl == self.settings.ttl
                    && cache.issued.elapsed().as_secs()
                        < u64::from(cache.ttl.saturating_sub((cache.ttl / 4).max(30)))
                    && cache.turn.validate(now).is_ok()
                    && cache.urls.iter().any(|value| value == url)
            }) {
                return Ok(cache.turn.clone());
            }
        }
        #[cfg(target_os = "linux")]
        let unprotect_token = self.service.open_token.unwrap_or(unprotect_token);
        let token = unprotect_token(&self.settings.protected_api_token)?;
        let endpoint = format!(
            "https://rtc.live.cloudflare.com/v1/turn/keys/{}/credentials/generate-ice-servers",
            self.settings.turn_key_id
        );
        let issued = Instant::now();
        let endpoint = endpoint.as_str();
        #[cfg(test)]
        let endpoint = self.endpoint.as_deref().unwrap_or(endpoint);
        let raw = crate::cloudflare_api::request(endpoint, &token, self.settings.ttl).await?;
        let (turn, urls) = parse(
            &raw,
            url,
            now + u64::from(self.settings.ttl),
            evoparseq_core::signaling::unix_seconds()?,
        )?;
        if self.settings.cache_credentials {
            *self.service.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached {
                key_id: self.settings.turn_key_id.clone(),
                protected: self.settings.protected_api_token.clone(),
                ttl: self.settings.ttl,
                issued,
                turn: turn.clone(),
                urls,
            });
        }
        Ok(turn)
    }
}
fn unprotect_token(raw: &[u8]) -> Result<Zeroizing<String>> {
    #[cfg(windows)]
    {
        let bytes = evoparseq_core::identity::unprotect_secret(raw)?;
        Ok(Zeroizing::new(
            std::str::from_utf8(&bytes)
                .map_err(|_| anyhow::anyhow!("Cannot read saved TURN token"))?
                .to_owned(),
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = raw;
        bail!("Protected TURN token storage is not implemented on this platform")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mapping_requires_explicit_automatic_opt_in() {
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(!old.port_mapping);
        let mut draft = Draft::new(&old);
        draft.port_mapping = true;
        let mut next = old.updated(draft, |_| unreachable!()).unwrap();
        let service = Service::default();
        assert!(service.provider(next.clone()).port_mapping());
        next.route = Route::TurnUdp;
        assert!(!service.provider(next).port_mapping());
    }
    use super::*;
    #[cfg(windows)]
    #[test]
    fn windows_scan_pause_is_local_and_opt_in() {
        let old: Settings = serde_json::from_str("{}").unwrap();
        let mut draft = Draft::new(&old);
        assert!(!draft.pause_bgscan);
        draft.pause_bgscan = true;
        let next = old.updated(draft, |_| unreachable!()).unwrap();
        let saved: Settings = serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap();
        assert!(Draft::new(&saved).pause_bgscan);
        assert!(!saved.invalidates_cache(&old));
        assert!(Service::default().provider(saved).pause_bgscan());
        assert!(!Service::default().provider(old).pause_bgscan());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_pause_is_an_independent_local_opt_in() {
        let old: Settings = serde_json::from_str("{}").unwrap();
        let mut draft = Draft::new(&old);
        assert!(!draft.pause_bgscan);
        draft.pause_bgscan = true;
        assert!(!draft.location_consent);
        draft.location_consent = true;
        assert!(!draft.wifi_reconnect);
        draft.wifi_reconnect = true;
        let next = old.updated(draft, |_| unreachable!()).unwrap();
        let saved: Settings = serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap();
        assert!(Draft::new(&saved).pause_bgscan);
        assert!(saved.wifi_guard_enabled());
        let legacy: Settings =
            serde_json::from_str(r#"{"pause_bgscan":true,"wifi_reconnect":true}"#).unwrap();
        assert!(!legacy.wifi_guard_enabled());
        assert!(!Draft::new(&legacy).pause_bgscan);
        assert!(!Draft::new(&legacy).wifi_reconnect);
        let resaved = legacy
            .updated(Draft::new(&legacy), |_| unreachable!())
            .unwrap();
        assert!(!resaved.pause_location && !resaved.pause_bgscan && !resaved.wifi_reconnect);
        use ScanSupport::*;
        for (wifi, combined) in [
            (Compatible, DirectAndLocation),
            (Managed, ManagedAndLocation),
            (Denied, LocationOnly),
            (Unavailable, LocationOnly),
        ] {
            assert!(wifi.with_location(true) == combined);
            assert!(wifi.with_location(false) == wifi);
            assert_eq!(wifi.available(), matches!(wifi, Compatible | Managed));
            assert!(combined.available());
            assert_eq!(wifi.reconnect(), combined.reconnect());
            assert_ne!(wifi.location_label(), combined.location_label());
            assert!(!combined.label().is_empty());
        }
        assert!(Draft::new(&saved).wifi_reconnect);
        assert!(!saved.invalidates_cache(&old));
        assert!(!saved.port_mapping);
        assert!(!saved.enabled);
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn local_credential_exchange_caches_all_carriers_and_invalidates_changed_credentials() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        let urls: Vec<_> = [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls]
            .into_iter()
            .map(|attempt| carrier_url(attempt).unwrap())
            .collect();
        let body=serde_json::to_string(&serde_json::json!({"iceServers":[{"urls":urls,"username":"fixture-user","credential":"fixture-password"}]})).unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut bytes = Vec::new();
                let mut chunk = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                }
                assert!(String::from_utf8_lossy(&bytes)
                    .to_lowercase()
                    .contains("authorization: bearer synthetic-api-token"));
                requests.fetch_add(1, Ordering::SeqCst);
                let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let settings = Settings {
            enabled: true,
            turn_key_id: "fixture-key".into(),
            protected_api_token: evoparseq_core::identity::protect_secret(b"synthetic-api-token")
                .unwrap()
                .to_vec(),
            ..Default::default()
        };
        let service = Service::default();
        let mut provider = service.provider(settings.clone());
        provider.endpoint = Some(format!("http://{address}/fixture"));
        for attempt in [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls] {
            assert_eq!(
                provider.credentials(attempt).await.unwrap().username,
                "fixture-user"
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        provider.settings.route = Route::TurnTcp;
        assert!(!provider.settings.invalidates_cache(&settings));
        provider.credentials(Attempt::TurnTcp).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        provider.settings.ttl = 7200;
        assert!(provider.settings.invalidates_cache(&settings));
        provider.credentials(Attempt::TurnTls).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        service.clear();
        provider.credentials(Attempt::TurnUdp).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
        provider.settings.cache_credentials = false;
        provider.credentials(Attempt::TurnUdp).await.unwrap();
        provider.credentials(Attempt::TurnUdp).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 5);
        assert!(provider.credentials(Attempt::Direct).await.is_err());
        provider.settings.enabled = false;
        assert!(provider.credentials(Attempt::TurnTcp).await.is_err());
        server.abort();
    }
    #[test]
    fn tailcat_suspends_turn_without_forgetting_settings() {
        let mut d = Draft::new(&Settings::default());
        d.route = Route::TurnTcp;
        d.enabled = true;
        d.use_tailcat(true);
        assert!(d.route == Route::DirectThenTailcat);
        let saved = Settings::default().updated(d, |_| unreachable!()).unwrap();
        let data = serde_json::to_string(&saved).unwrap();
        let saved: Settings = serde_json::from_str(&data).unwrap();
        let mut d = Draft::new(&saved);
        assert!(d.route.tailcat() && !saved.turn_active());
        d.use_tailcat(false);
        assert!(d.route == Route::TurnTcp && d.enabled);
        let s = Settings {
            enabled: true,
            route: Route::DirectThenTailcat,
            ..Settings::default()
        };
        assert!(!s.turn_active());
        s.validate().unwrap();
    }
    #[test]
    fn modes_secrets_and_lifetime_are_validated_without_profiles() {
        let empty = Settings::default();
        empty.validate().unwrap();
        for i in 0..Route::LABELS.len() {
            let route = Route::from_index(i).unwrap();
            assert_eq!(
                route.explanation().contains("skipped"),
                route != Route::Automatic
            );
            assert_eq!(route.index(), i);
            assert!(!route.mode().is_empty());
        }
        assert!(Route::from_index(Route::LABELS.len()).is_err());
        assert!(Route::from_index(5).is_err());
        let migrated: Settings = serde_json::from_str(r#"{"route":"tailcat-only"}"#).unwrap();
        assert_eq!(migrated.route.mode(), "direct-then-tailcat");
        assert!(!serde_json::to_string(&migrated)
            .unwrap()
            .contains("tailcat-only"));
        let cfg: evoparseq_core::config::Settings = serde_json::from_value(
            serde_json::json!({"identity":"unused","peer":"unused","route":"tailcat-only"}),
        )
        .unwrap();
        assert!(cfg.mode().is_err());
        for route in [Route::TurnUdp, Route::TurnTcp, Route::TurnTls] {
            let mut next = empty.clone();
            next.route = route;
            assert!(next.validate().is_err());
        }
        let mut draft = Draft::new(&empty);
        draft.enabled = true;
        draft.route = Route::TurnTls;
        draft.key_id = " synthetic_key ".into();
        draft.token = Zeroizing::new("synthetic-secret".into());
        let saved = empty
            .updated(draft, |raw| {
                assert_eq!(raw, b"synthetic-secret");
                Ok(vec![17; 32])
            })
            .unwrap();
        assert_eq!(saved.turn_key_id, "synthetic_key");
        assert!(!serde_json::to_string(&saved)
            .unwrap()
            .contains("synthetic-secret"));
        let again = saved
            .updated(Draft::new(&saved), |_| {
                panic!("blank token must preserve encrypted value")
            })
            .unwrap();
        assert!(again == saved);
        for value in ["60", "86401", "invalid"] {
            let mut draft = Draft::new(&saved);
            draft.ttl = value.into();
            assert!(saved.updated(draft, |_| unreachable!()).is_err());
        }
        for value in ["bad/key", "bad?query", ""] {
            let mut draft = Draft::new(&saved);
            draft.key_id = value.into();
            assert!(saved.updated(draft, |_| unreachable!()).is_err());
        }
        for value in ["\r\nsecret", " "] {
            let mut draft = Draft::new(&saved);
            draft.token = Zeroizing::new(value.into());
            assert!(saved.updated(draft, |_| unreachable!()).is_err());
        }
        let mut draft = Draft::new(&saved);
        draft.route = Route::Automatic;
        draft.enabled = false;
        draft.forget = true;
        let forgotten = saved.updated(draft, |_| unreachable!()).unwrap();
        assert!(forgotten.protected_api_token.is_empty());
        assert!(!Service::default().provider(empty).available());
    }
    #[test]
    fn credential_response_requires_the_exact_carrier_and_bounded_credentials() {
        let now = evoparseq_core::signaling::unix_seconds().unwrap();
        let urls: Vec<_> = [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls]
            .into_iter()
            .map(|attempt| carrier_url(attempt).unwrap())
            .collect();
        let raw=serde_json::to_vec(&serde_json::json!({"iceServers":[{"urls":["stun:stun.cloudflare.com:3478"]},{"urls":urls,"username":"fixture","credential":"fixture-password"}]})).unwrap();
        for url in &urls {
            assert_eq!(
                parse(&raw, url, now + 3600, now).unwrap().0.username,
                "fixture"
            );
        }
        assert!(carrier_url(Attempt::Direct).is_err());
        for raw in [
            b"invalid".as_slice(),
            br#"{"iceServers":[]}"#,
            br#"{"iceServers":[{"urls":123}]}"#,
        ] {
            assert!(parse(raw, urls[0], now + 3600, now).is_err());
        }
        assert!(parse(&raw, "turn:other.invalid", now + 3600, now).is_err());
        assert!(parse(&raw, urls[0], now + 60, now).is_err());
    }
}
