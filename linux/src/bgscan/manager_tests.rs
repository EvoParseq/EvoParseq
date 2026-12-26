use super::*;
use std::sync::{Arc, Mutex};

fn path(s: &str) -> Path {
    s.try_into().unwrap()
}
fn profile(mode: &str) -> Settings {
    HashMap::from([
        (
            "connection".into(),
            Map::from([
                ("uuid".into(), text("original")),
                ("autoconnect".into(), true.into()),
            ]),
        ),
        (RADIO.into(), Map::new()),
        (
            SECURITY.into(),
            Map::from([("key-mgmt".into(), text(mode))]),
        ),
    ])
}
fn permissions() -> HashMap<String, String> {
    ["network-control", "settings.modify.system"]
        .into_iter()
        .map(|p| (format!("{NM}.{p}"), "yes".into()))
        .collect()
}

#[test]
fn no_prompt_no_enterprise_no_saved_profile_updates() {
    let mut p = permissions();
    assert!(allowed(&p));
    p.insert(format!("{NM}.network-control"), "auth".into());
    assert!(!allowed(&p));
    assert!(personal(&profile("wpa-eap")).is_err());
    let mut pinned = profile("sae");
    pinned
        .get_mut(RADIO)
        .unwrap()
        .insert("bssid".into(), text("existing"));
    assert!(personal(&pinned).is_err());
    assert!(temporary(profile("sae"), vec![2; 6], text("")).is_err());
    let tmp = temporary(profile("sae"), vec![2; 6], text("synthetic")).unwrap();
    assert!(!tmp["connection"].contains_key("uuid"));
    assert!(!bool::try_from(&tmp["connection"]["autoconnect"]).unwrap());
    assert_eq!(
        <&str>::try_from(&tmp[SECURITY]["psk"]).unwrap(),
        "synthetic"
    );
}

#[derive(Clone)]
struct Manager(
    Arc<Mutex<String>>,
    Arc<Mutex<String>>,
    Arc<std::sync::atomic::AtomicBool>,
);
impl Manager {
    fn active(&self) -> Path {
        path(&self.0.lock().unwrap())
    }
}
#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Manager {
    #[zbus(property)]
    fn primary_connection(&self) -> Path {
        self.active()
    }
    #[zbus(property)]
    fn active_connections(&self) -> Vec<Path> {
        vec![self.active()]
    }
    fn get_permissions(&self) -> HashMap<String, String> {
        permissions()
    }
    #[zbus(name = "AddAndActivateConnection2")]
    fn activate_temp(
        &self,
        settings: Settings,
        device: Path,
        ap: Path,
        options: Map,
    ) -> zbus::fdo::Result<(Path, Path, Map)> {
        assert_eq!(device.as_str(), "/dev1");
        assert_eq!(ap.as_str(), "/ap");
        assert_eq!(<&str>::try_from(&options["persist"]).unwrap(), "volatile");
        assert_eq!(
            <&str>::try_from(&options["bind-activation"]).unwrap(),
            "dbus-client"
        );
        let uuid = <&str>::try_from(&settings["connection"]["uuid"]).unwrap();
        assert_eq!(uuid.len(), 36);
        *self.1.lock().unwrap() = uuid.into();
        assert_eq!(
            Vec::<u8>::try_from(settings[RADIO]["bssid"].try_clone().unwrap()).unwrap(),
            [2; 6]
        );
        if self.2.load(std::sync::atomic::Ordering::Acquire) {
            *self.0.lock().unwrap() = "/".into();
            let pending = self.0.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(130)).await;
                *pending.lock().unwrap() = "/tmp1".into();
            });
            return Err(zbus::fdo::Error::Failed("Lost activation reply".into()));
        }
        *self.0.lock().unwrap() = "/tmp1".into();
        Ok((path("/volatile1"), self.active(), Map::new()))
    }
    fn activate_connection(&self, original: Path, device: Path, any: Path) -> Path {
        assert_eq!(original.as_str(), "/original");
        assert_eq!(device.as_str(), "/dev1");
        assert_eq!(any.as_str(), "/");
        *self.0.lock().unwrap() = "/initial".into();
        self.active()
    }
}
struct Device(Manager);

#[tokio::test]
async fn restoration_keeps_both_outcomes() {
    use super::super::{BOTH_FAILED, RESTORE_ERROR, RESTORE_TIMEOUT, exit_status};
    let err = finish(Ok(()), Ok(Err(anyhow::anyhow!("restore")))).unwrap_err();
    assert_eq!(exit_status(&err), RESTORE_ERROR);
    assert_eq!(err.root_cause().to_string(), "restore");
    let both = finish(
        Err(anyhow::anyhow!("stream")),
        Ok(Err(anyhow::anyhow!("restore"))),
    )
    .unwrap_err();
    assert_eq!(exit_status(&both), BOTH_FAILED);
    let late = timeout(Duration::from_millis(1), std::future::pending()).await;
    assert_eq!(
        exit_status(&finish(Ok(()), late).unwrap_err()),
        RESTORE_TIMEOUT
    );
    assert_eq!(
        exit_status(&finish(Err(anyhow::anyhow!("stream")), Ok(Ok(()))).unwrap_err()),
        1
    );
}
#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl Device {
    #[zbus(property)]
    fn active_connection(&self) -> Path {
        self.0.active()
    }
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        2
    }
}

struct Wireless;
#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl Wireless {
    #[zbus(property)]
    fn active_access_point(&self) -> Path {
        path("/ap")
    }
}
struct Access;
#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl Access {
    #[zbus(property)]
    fn hw_address(&self) -> &str {
        "02:02:02:02:02:02"
    }
}
struct Active(Manager, &'static str);
#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl Active {
    #[zbus(property)]
    fn uuid(&self) -> String {
        self.0.1.lock().unwrap().clone()
    }
    #[zbus(property, name = "Type")]
    fn kind(&self) -> &str {
        RADIO
    }
    #[zbus(property)]
    fn connection(&self) -> Path {
        path(self.1)
    }
    #[zbus(property)]
    fn devices(&self) -> Vec<Path> {
        vec![path("/dev1")]
    }
    #[zbus(property)]
    fn state(&self) -> u32 {
        2
    }
}
struct Pinned;
#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Pinned {
    fn get_settings(&self) -> Settings {
        temporary(profile("wpa-psk"), vec![2; 6], text("test")).unwrap()
    }
}
struct Saved;
#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Saved {
    fn get_settings(&self) -> Settings {
        profile("wpa-psk")
    }
    fn get_secrets(&self, setting: &str) -> Settings {
        assert_eq!(setting, SECURITY);
        HashMap::from([(
            SECURITY.into(),
            Map::from([("psk".into(), text("synthetic"))]),
        )])
    }
}

#[tokio::test]
#[ignore = "requires private dbus-run-session"]
async fn isolated_linux_network_manager_restores_only_owned_association() {
    let state = Manager(
        Arc::new(Mutex::new("/initial".into())),
        Default::default(),
        Default::default(),
    );
    let _mock = zbus::connection::Builder::session()
        .unwrap()
        .name(NM)
        .unwrap()
        .serve_at(ROOT, state.clone())
        .unwrap()
        .serve_at("/dev1", Device(state.clone()))
        .unwrap()
        .serve_at("/dev1", Wireless)
        .unwrap()
        .serve_at("/ap", Access)
        .unwrap()
        .serve_at("/initial", Active(state.clone(), "/original"))
        .unwrap()
        .serve_at("/tmp1", Active(state.clone(), "/volatile1"))
        .unwrap()
        .serve_at("/volatile1", Pinned)
        .unwrap()
        .serve_at("/manual", Active(state.clone(), "/other"))
        .unwrap()
        .serve_at("/again", Active(state.clone(), "/original"))
        .unwrap()
        .serve_at("/original", Saved)
        .unwrap()
        .build()
        .await
        .unwrap();
    state.2.store(true, std::sync::atomic::Ordering::Release);
    let (mut client, mut child) = Socket::pair().unwrap();
    assert!(
        supervise_on(&mut child, Connection::session().await.unwrap())
            .await
            .is_err()
    );
    drop(child);
    assert_eq!(client.read_u8().await.unwrap(), 0);
    assert_eq!(client.read_u8().await.unwrap(), RESTORED);
    assert!(!state.1.lock().unwrap().is_empty());
    assert_eq!(state.active().as_str(), "/initial");
    state.2.store(false, std::sync::atomic::Ordering::Release);
    for (selected, expected) in [
        ("/tmp1", "network_manager_restored"),
        ("/again", "network_manager_original_already_active"),
        ("/", "network_manager_no_active_connection"),
        ("/gone", "network_manager_restore_unconfirmed"),
        ("/manual", "network_manager_other_selection_preserved"),
    ] {
        *state.0.lock().unwrap() = "/initial".into();
        let conn = Connection::session().await.unwrap();
        let (mut client, mut child) = Socket::pair().unwrap();
        let (result, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(supervise_on(&mut child, conn), async {
                assert_eq!(client.read_u8().await.unwrap(), 1);
                assert_eq!(state.active().as_str(), "/tmp1");
                *state.0.lock().unwrap() = selected.into();
                client.shutdown().await.unwrap();
                assert_eq!(status(Some(client.read_u8().await.unwrap())), expected);
            })
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(
            state.active().as_str(),
            if selected == "/tmp1" {
                "/initial"
            } else {
                selected
            }
        );
    }
    assert_eq!(status(None), "network_manager_restore_unconfirmed");
    // Missing reader on UI crash must not prevent restoration.
    *state.0.lock().unwrap() = "/initial".into();
    let (mut client, mut child) = Socket::pair().unwrap();
    let conn = Connection::session().await.unwrap();
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(supervise_on(&mut child, conn), async move {
            assert_eq!(client.read_u8().await.unwrap(), 1);
            drop(client);
        })
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(state.active().as_str(), "/initial");
}
