//! NetworkManager fallback. No Update, Save, Delete or device Disconnect calls.
use super::{Bus, LIMIT, Socket};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{sleep, timeout},
};
use zbus::{
    Connection,
    zvariant::{OwnedObjectPath as Path, OwnedValue as Field, Str, Value},
};

const NM: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIFI: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const RADIO: &str = "802-11-wireless";
const SECURITY: &str = "802-11-wireless-security";
const WAIT: Duration = Duration::from_secs(18);
type Map = HashMap<String, Field>;
type Settings = HashMap<String, Map>;

struct Route {
    active: Path,
    device: Path,
    original: Path,
    ap: Path,
    mac: Vec<u8>,
}

fn text(s: &str) -> Field {
    Field::from(Str::from(s.to_owned()))
}

fn personal(settings: &Settings) -> Result<()> {
    let wifi = settings.get(RADIO).context("Not Wi-Fi")?;
    ensure!(
        !wifi.contains_key("bssid") && !settings.contains_key("802-1x"),
        "Unsupported network"
    );
    let mode = settings
        .get(SECURITY)
        .and_then(|s| s.get("key-mgmt"))
        .context("Missing security")?;
    ensure!(
        matches!(<&str>::try_from(mode)?, "wpa-psk" | "sae"),
        "Not personal Wi-Fi"
    );
    Ok(())
}

fn temporary(mut settings: Settings, mac: Vec<u8>, psk: Field) -> Result<Settings> {
    personal(&settings)?;
    ensure!(!<&str>::try_from(&psk)?.is_empty(), "No saved key");
    let profile = settings
        .get_mut("connection")
        .context("Missing connection")?;
    for key in ["uuid", "timestamp", "read-only"] {
        profile.remove(key);
    }
    profile.insert("id".into(), text("EvoParseq temporary Wi-Fi"));
    profile.insert("autoconnect".into(), false.into());
    let wifi = settings
        .get_mut(RADIO)
        .context("Missing wireless settings")?;
    wifi.remove("seen-bssids");
    wifi.insert("bssid".into(), Value::from(mac).try_into()?);
    let security = settings.get_mut(SECURITY).context("Missing security")?;
    security.insert("psk".into(), psk);
    // NM owns this secret only for the lifetime of the volatile connection.
    security.insert("psk-flags".into(), 0u32.into());
    Ok(settings)
}

fn allowed(permissions: &HashMap<String, String>) -> bool {
    ["network-control", "settings.modify.system"]
        .into_iter()
        .all(|key| {
            permissions
                .get(&format!("{NM}.{key}"))
                .is_some_and(|v| v == "yes")
        })
}

async fn object(bus: &Bus, path: &str, api: &str, key: &str) -> Result<Path> {
    Ok(Path::try_from(bus.get(path, api, key).await?)?)
}

async fn inspect(bus: &Bus) -> Result<(Route, Settings)> {
    let permissions: HashMap<String, String> = bus
        .conn
        .call_method(
            Some(bus.owner.as_str()),
            ROOT,
            Some(NM),
            "GetPermissions",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    ensure!(
        allowed(&permissions),
        "Insufficient NetworkManager permissions"
    );
    let active = object(bus, ROOT, NM, "PrimaryConnection").await?;
    ensure!(active.as_str() != "/", "No primary connection");
    let connections = Vec::<Path>::try_from(bus.get(ROOT, NM, "ActiveConnections").await?)?;
    for candidate in connections {
        let kind = String::try_from(bus.get(candidate.as_str(), ACTIVE, "Type").await?)?;
        ensure!(
            if candidate == active {
                kind == RADIO
            } else {
                kind == "loopback"
            },
            "Ambiguous or wired route"
        );
    }
    let devices = Vec::<Path>::try_from(bus.get(active.as_str(), ACTIVE, "Devices").await?)?;
    let [device]: [Path; 1] = devices
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ambiguous device"))?;
    ensure!(
        u32::try_from(bus.get(device.as_str(), DEVICE, "DeviceType").await?)? == 2,
        "Not wireless"
    );
    let original = object(bus, active.as_str(), ACTIVE, "Connection").await?;
    let ap = object(bus, device.as_str(), WIFI, "ActiveAccessPoint").await?;
    let address = String::try_from(bus.get(ap.as_str(), AP, "HwAddress").await?)?;
    let mac = decode_mac(&address)?;
    let settings: Settings = bus
        .conn
        .call_method(
            Some(bus.owner.as_str()),
            original.as_str(),
            Some(PROFILE),
            "GetSettings",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    personal(&settings)?;
    Ok((
        Route {
            active,
            device,
            original,
            ap,
            mac,
        },
        settings,
    ))
}

fn decode_mac(address: &str) -> Result<Vec<u8>> {
    let mac = address
        .split(':')
        .map(|v| u8::from_str_radix(v, 16))
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        mac.len() == 6 && mac[0] & 1 == 0 && mac.iter().any(|b| *b != 0),
        "Invalid AP"
    );
    Ok(mac)
}

pub async fn available() -> Result<()> {
    let bus = Bus::service(Connection::system().await?, NM).await?;
    inspect(&bus).await?;
    Ok(())
}

// Single-byte replies on the existing private socket. Never send profile
// names, object paths, addresses or credentials to diagnostics.
const RESTORED: u8 = 10;
const ALREADY_ACTIVE: u8 = 11;
const OTHER_SELECTION: u8 = 12;
const DISCONNECTED: u8 = 13;
const UNKNOWN: u8 = 14;
const LOGGED: u8 = 15;

pub(super) fn fallback(code: Option<u8>) {
    if code != Some(LOGGED) {
        super::log(status(code));
    }
}

pub(super) fn status(code: Option<u8>) -> &'static str {
    match code {
        Some(RESTORED) => "network_manager_restored",
        Some(ALREADY_ACTIVE) => "network_manager_original_already_active",
        Some(OTHER_SELECTION) => "network_manager_other_selection_preserved",
        Some(DISCONNECTED) => "network_manager_no_active_connection",
        _ => "network_manager_restore_unconfirmed",
    }
}

impl Route {
    async fn selected(&self, bus: &Bus) -> Result<Path> {
        object(bus, self.device.as_str(), DEVICE, "ActiveConnection").await
    }

    async fn check(&self, bus: &Bus) -> Result<()> {
        ensure!(
            self.selected(bus).await? == self.active
                && object(bus, ROOT, NM, "PrimaryConnection").await? == self.active
                && object(bus, self.device.as_str(), WIFI, "ActiveAccessPoint").await? == self.ap
                && u32::try_from(bus.get(self.active.as_str(), ACTIVE, "State").await?)? == 2,
            "Association changed"
        );
        Ok(())
    }

    async fn activate(
        &self,
        bus: &Bus,
        settings: Settings,
        channel: &Socket,
        issued: &mut Option<String>,
    ) -> Result<Path> {
        self.check(bus).await?;
        let mut keys: Settings = bus
            .conn
            .call_method(
                Some(bus.owner.as_str()),
                self.original.as_str(),
                Some(PROFILE),
                "GetSecrets",
                &(SECURITY,),
            )
            .await?
            .body()
            .deserialize()?;
        let key = keys
            .get_mut(SECURITY)
            .and_then(|s| s.remove("psk"))
            .context("Key unavailable")?;
        let mut profile = temporary(settings, self.mac.clone(), key)?;
        let uuid = activation_id()?;
        profile
            .get_mut("connection")
            .context("Missing connection")?
            .insert("uuid".into(), text(&uuid));
        let options = HashMap::from([
            ("persist", Value::from("volatile")),
            ("bind-activation", Value::from("dbus-client")),
        ]);
        self.check(bus).await?;
        ensure!(
            matches!(channel.try_read(&mut [0]),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock),
            "Session ended"
        );
        *issued = Some(uuid);
        let (_, active, _): (Path, Path, Map) = bus
            .conn
            .call_method(
                Some(bus.owner.as_str()),
                ROOT,
                Some(NM),
                "AddAndActivateConnection2",
                &(profile, &self.device, &self.ap, options),
            )
            .await?
            .body()
            .deserialize()?;
        Ok(active)
    }

    async fn ready(&self, bus: &Bus, active: &Path, require_primary: bool) -> Result<()> {
        loop {
            let state = u32::try_from(bus.get(active.as_str(), ACTIVE, "State").await?)?;
            ensure!(state < 3, "Activation failed");
            if state == 2
                && self.selected(bus).await? == *active
                && (!require_primary
                    || object(bus, ROOT, NM, "PrimaryConnection").await? == *active)
            {
                return Ok(());
            }
            sleep(Duration::from_millis(150)).await;
        }
    }

    async fn verify_pin(&self, bus: &Bus, selected: &Path) -> Result<()> {
        let profile = object(bus, selected.as_str(), ACTIVE, "Connection").await?;
        let mut settings: Settings = bus
            .conn
            .call_method(
                Some(bus.owner.as_str()),
                profile.as_str(),
                Some(PROFILE),
                "GetSettings",
                &(),
            )
            .await?
            .body()
            .deserialize()?;
        let pin = settings
            .get_mut(RADIO)
            .and_then(|radio| radio.remove("bssid"))
            .context("Missing active Wi-Fi pin")?;
        ensure!(
            Vec::<u8>::try_from(pin)? == self.mac,
            "Unexpected Wi-Fi pin"
        );
        let ap = object(bus, self.device.as_str(), WIFI, "ActiveAccessPoint").await?;
        let address = String::try_from(bus.get(ap.as_str(), AP, "HwAddress").await?)?;
        ensure!(
            decode_mac(&address)? == self.mac && self.selected(bus).await? == *selected,
            "Access point changed"
        );
        Ok(())
    }

    async fn verify(&self, bus: &Bus, selected: &Path, requested: bool) -> Result<u8> {
        if selected.as_str() == "/" {
            return Ok(DISCONNECTED);
        }
        let profile = object(bus, selected.as_str(), ACTIVE, "Connection").await?;
        let state = u32::try_from(bus.get(selected.as_str(), ACTIVE, "State").await?)?;
        if state != 2 || self.selected(bus).await? != *selected {
            return Ok(UNKNOWN);
        }
        Ok(match (profile == self.original, requested) {
            (true, true) => RESTORED,
            (true, false) => ALREADY_ACTIVE,
            (false, false) => OTHER_SELECTION,
            (false, true) => UNKNOWN,
        })
    }

    async fn restore(&self, bus: &Bus, active: Option<&Path>, uuid: &str) -> Result<u8> {
        let mut selected = self.selected(bus).await?;
        // A lost reply can precede the device selecting the new connection.
        // Bound the grace period to two seconds and stop at any other choice.
        if active.is_none() {
            for _ in 0..20 {
                if selected != self.active && selected.as_str() != "/" {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
                selected = self.selected(bus).await?;
            }
        }
        // Never displace a network the user selected during the session.
        if active.is_some_and(|p| p != &selected)
            || selected.as_str() == "/"
            || selected == self.active
        {
            return Ok(self.verify(bus, &selected, false).await.unwrap_or(UNKNOWN));
        }
        // Even when AddAndActivateConnection2 lost its reply, identify our
        // volatile profile by the UUID assigned before issuing the call.
        if String::try_from(bus.get(selected.as_str(), ACTIVE, "Uuid").await?)? != uuid
            || self.selected(bus).await? != selected
        {
            return Ok(UNKNOWN);
        }
        let any = Path::try_from("/")?;
        let restored: Path = bus
            .conn
            .call_method(
                Some(bus.owner.as_str()),
                ROOT,
                Some(NM),
                "ActivateConnection",
                &(&self.original, &self.device, any),
            )
            .await?
            .body()
            .deserialize()?;
        self.ready(bus, &restored, false).await?;
        Ok(self.verify(bus, &restored, true).await.unwrap_or(UNKNOWN))
    }
}

fn activation_id() -> Result<String> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| anyhow::anyhow!("No session identifier"))?;
    id[6] = (id[6] & 15) | 0x40;
    id[8] = (id[8] & 63) | 0x80;
    let n = u128::from_be_bytes(id);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        n >> 96,
        (n >> 80) as u16,
        (n >> 64) as u16,
        (n >> 48) as u16,
        n & 0xffff_ffff_ffff
    ))
}

pub async fn supervise(channel: &mut Socket) -> Result<()> {
    supervise_on(channel, Connection::system().await?).await
}

async fn supervise_on(channel: &mut Socket, conn: Connection) -> Result<()> {
    let (bus, route, settings) = timeout(LIMIT, async {
        let bus = Bus::service(conn, NM).await?;
        let (route, settings) = inspect(&bus).await?;
        Ok::<_, anyhow::Error>((bus, route, settings))
    })
    .await??;
    let mut issued = None;
    let activation = timeout(
        Duration::from_secs(10),
        route.activate(&bus, settings, channel, &mut issued),
    )
    .await;
    let mut active = None;
    let mut confirmed = false;
    let result = async {
        active = Some(activation??);
        let selected = active.as_ref().context("Missing activation")?;
        let mut eof = [0];
        tokio::select! {
            _=channel.read(&mut eof)=> return Ok::<_,anyhow::Error>(()),
            result=timeout(WAIT,route.ready(&bus,selected,true))=>result??,
        }
        timeout(LIMIT,route.verify_pin(&bus, selected)).await??;
        super::helper_log("network_manager_pinned");
        ensure!(matches!(channel.try_read(&mut eof), Err(e) if e.kind()==std::io::ErrorKind::WouldBlock), "Session ended");
        timeout(LIMIT,channel.write_all(&[1])).await??;
        confirmed=true;
        let _location = super::location::pause().await;
        channel.read(&mut eof).await?;
        Ok(())
    }
    .await;
    if !confirmed {
        super::helper_log("network_manager_activation_unconfirmed");
    }
    if let Some(uuid) = issued {
        let restored = timeout(WAIT, route.restore(&bus, active.as_ref(), &uuid)).await;
        let logged = super::helper_log(match &restored {
            Ok(Ok(outcome)) => status(Some(*outcome)),
            Ok(Err(_)) => "network_manager_restore_failed",
            Err(_) => "network_manager_restore_timeout",
        });
        if let Ok(Ok(outcome)) = &restored {
            // A crashed UI cannot receive the report. Restoration remains
            // independent of whether the reader is still present.
            // Reserve byte zero for the readiness result, even if preparation failed.
            let reply = [0, if logged { LOGGED } else { *outcome }];
            let _ = timeout(LIMIT, channel.write_all(&reply[usize::from(confirmed)..])).await;
        }
        return finish(result, restored.map(|r| r.map(|_| ())));
    }
    result
}

fn finish(
    session: Result<()>,
    restored: std::result::Result<Result<()>, tokio::time::error::Elapsed>,
) -> Result<()> {
    let cause = match restored {
        Ok(Ok(())) => return session,
        Ok(Err(err)) => err,
        Err(elapsed) => anyhow::Error::new(elapsed),
    };
    Err(cause.context(super::RestoreFailed {
        session_error: session.err(),
    }))
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;
