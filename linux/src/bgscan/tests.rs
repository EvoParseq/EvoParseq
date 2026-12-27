use super::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str};

fn statuses(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(value["event"], "linux_wifi_guard");
            assert!(value["timestamp"].as_str().unwrap().ends_with('Z'));
            assert_eq!(value["details"].as_object().unwrap().len(), 1);
            value["details"]["status"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn independent_helper_follows_rotation_and_writes_after_ui_exit() {
    let path = scratch("helper-log");
    let previous = path.with_extension("previous");
    assert!(append_status(&path, "paused").is_err());
    std::fs::File::create(&path).unwrap();
    append_status(&path, "network_manager_pinned").unwrap();
    append_status(&path, "location_paused").unwrap();
    std::fs::rename(&path, &previous).unwrap();
    std::fs::File::create(&path).unwrap();
    append_status(&path, location::label(b'R')).unwrap();
    append_status(&path, manager::status(Some(10))).unwrap();
    assert_eq!(
        statuses(&previous),
        ["network_manager_pinned", "location_paused"]
    );
    assert_eq!(
        statuses(&path),
        ["location_paused_and_restored", "network_manager_restored"]
    );
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(previous).unwrap();
}

#[test]
fn restore_report_handles_unread_readiness_and_eof() {
    for (bytes, expected) in [
        (&[10][..], Some(10)),
        (&[0, 10], Some(10)),
        (&[1, 11], Some(11)),
        (&[1], None),
        (&[], None),
    ] {
        let (owner, mut peer) = UnixStream::pair().unwrap();
        owner.set_nonblocking(true).unwrap();
        owner.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        peer.write_all(bytes).unwrap();
        drop(peer);
        assert_eq!(read_report(owner), expected);
    }
}

pub(super) fn scratch(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("evoparseq-{label}-{}", getrandom::u64().unwrap()))
}

#[test]
fn no_helper_on_ethernet_or_without_consent() {
    let mut guard = Guard::new(false);
    guard.update(Some(std::net::Ipv4Addr::LOCALHOST.into()));
    assert!(!guard.pending && guard.worker.is_none());
    let mut guard = Guard::new(true);
    guard.update(None);
    assert!(guard.pending);
    guard.update(Some(std::net::Ipv6Addr::LOCALHOST.into()));
    assert!(!guard.pending && guard.worker.is_none());
    let exe = Path::new("/app/bin/evoparseq-linux");
    let sibling = command(true, exe);
    assert_eq!(sibling.get_program(), "/usr/bin/flatpak-spawn");
    assert_eq!(
        sibling.get_args().collect::<Vec<_>>(),
        [exe.as_os_str(), std::ffi::OsStr::new(COMMAND)]
    );
    assert_eq!(command(false, exe).get_program(), exe.as_os_str());
}

#[test]
fn helper_lifetime_is_bounded_by_its_private_channel() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        "head -c 16 >/dev/null && printf '\\001' >&0 && cat >/dev/null",
    ]);
    let mut guard = Guard::new(false);
    guard.worker = Some(spawn(cmd, std::net::Ipv4Addr::LOCALHOST.into()).unwrap());
    for _ in 0..100 {
        guard.update(None);
        if guard.confirmed {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(guard.confirmed);
    let (child, channel) = guard.worker.as_mut().unwrap();
    channel.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(child.wait().unwrap().success());
    guard.update(None);
    assert!(guard.worker.is_none());
}

const ROOT: &str = "/fi/w1/wpa_supplicant1";
const INTERFACE: &str = "/fi/w1/wpa_supplicant1/Interfaces/0";
const NETWORK: &str = "/fi/w1/wpa_supplicant1/Interfaces/0/Networks/1";
const ORIGINAL: &str = "simple:30:-65:300";

struct Supplicant;
#[zbus::interface(name = "fi.w1.wpa_supplicant1")]
impl Supplicant {
    #[zbus(property)]
    fn interfaces(&self) -> Vec<OwnedObjectPath> {
        vec![INTERFACE.try_into().unwrap()]
    }
    fn get_interface(&self, name: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        if name == "wifi" {
            Ok(INTERFACE.try_into().unwrap())
        } else {
            Err(zbus::fdo::Error::AccessDenied("denied".into()))
        }
    }
}

#[derive(Default)]
struct Wifi {
    transition: std::sync::atomic::AtomicU8,
    checked: tokio::sync::Notify,
}

struct Adapter(Arc<Wifi>);
#[zbus::interface(name = "fi.w1.wpa_supplicant1.Interface")]
impl Adapter {
    #[zbus(property)]
    fn state(&self) -> &str {
        match self.0.transition.load(std::sync::atomic::Ordering::Acquire) {
            1 => "group_handshake",
            2 => "disconnected",
            _ => "completed",
        }
    }
    #[zbus(property)]
    fn current_network(&self) -> OwnedObjectPath {
        match self.state() {
            "group_handshake" => {
                self.0.checked.notify_one();
                NETWORK
            }
            "disconnected" => "/",
            _ => NETWORK,
        }
        .try_into()
        .unwrap()
    }
}

async fn signal_change(mock: &zbus::Connection, wifi: &Wifi, step: u8) {
    wifi.transition
        .store(step, std::sync::atomic::Ordering::Release);
    mock.emit_signal(
        None::<&str>,
        INTERFACE,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(
            "fi.w1.wpa_supplicant1.Interface",
            HashMap::<&str, OwnedValue>::new(),
            vec!["State", "CurrentNetwork"],
        ),
    )
    .await
    .unwrap();
}

struct Profile(Arc<Mutex<String>>);
#[zbus::interface(name = "fi.w1.wpa_supplicant1.Network")]
impl Profile {
    #[zbus(property)]
    fn properties(&self) -> HashMap<String, OwnedValue> {
        let quoted = format!("\"{}\"", self.0.lock().unwrap());
        HashMap::from([("bgscan".into(), OwnedValue::from(Str::from(quoted)))])
    }
    #[zbus(property)]
    fn set_properties(&mut self, values: HashMap<String, OwnedValue>) {
        assert_eq!(values.len(), 1);
        let mut values = values;
        *self.0.lock().unwrap() = String::try_from(values.remove("bgscan").unwrap()).unwrap();
    }
}

// This test binary is also the child executable for the private bus fixture.
// Only the child has its system bus redirected to the isolated session bus.
#[test]
#[ignore = "launched by the isolated supplicant fixture"]
fn guard_child() {
    let Ok(owner) = std::env::var("EVOPARSEQ_FIXTURE_OWNER") else {
        return;
    };
    assert_eq!(
        std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(),
        std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap()
    );
    run(async {
        assert_eq!(Bus::connect().await?.owner, owner);
        Ok(())
    })
    .unwrap();
    // Join only in this test. Polling by taking the lock could shut out
    // the recovery worker while the old undo record is still pending.
    let file = path().unwrap();
    HELPER_LOG.set(file.with_extension("jsonl")).unwrap();
    start_recovery(file.clone()).unwrap().join().unwrap();
    assert_eq!(file.metadata().unwrap().len(), 0);
    run(async {
        assert!(matches!(probe_wifi().await, ScanSupport::Compatible));
        Ok(())
    })
    .unwrap();
    serve(|addr| {
        assert_eq!(addr, IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        Some("wifi".into())
    })
    .unwrap();
}

async fn check_child_process(bus: &Bus, policy: &Mutex<String>) {
    let dir = scratch("helper");
    let data = dir.join("EvoParseq");
    std::fs::create_dir_all(&data).unwrap();
    let file = data.join("wifi-scan-undo.json");
    let log_file = file.with_extension("jsonl");
    std::fs::File::create(&log_file).unwrap();
    // Simulate a previous simultaneous loss of UI and helper.
    let mut stale = Journal::lock(&file).unwrap();
    stale.pause(bus, INTERFACE, NETWORK).await.unwrap();
    drop(stale);
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "bgscan::tests::guard_child", "--ignored"])
        .env("XDG_DATA_HOME", &dir)
        .env("EVOPARSEQ_FIXTURE_OWNER", &bus.owner)
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").unwrap(),
        );
    let mut guard = Guard::new(false);
    guard.worker = Some(spawn(cmd, std::net::Ipv4Addr::LOCALHOST.into()).unwrap());
    timeout(Duration::from_secs(8), async {
        while !guard.confirmed {
            assert!(
                guard.worker.is_some(),
                "helper exited before confirming pause"
            );
            guard.update(None);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(policy.lock().unwrap().is_empty());
        assert_eq!(statuses(&log_file), ["supplicant_restored", "paused"]);
        drop(guard);
        while file.metadata().unwrap().len() != 0 || Journal::lock(&file).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*policy.lock().unwrap(), ORIGINAL);
    })
    .await
    .unwrap();
    assert_eq!(
        statuses(&log_file),
        ["supplicant_restored", "paused", "supplicant_restored"]
    );
    std::fs::remove_file(log_file).unwrap();
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir(data).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

// CI runs isolated_linux_ tests in a dedicated dbus-run-session. Never access
// the system bus, a real profile or a real wireless adapter in this fixture.
#[tokio::test]
#[ignore = "requires a private session bus"]
async fn isolated_linux_bgscan_restores_on_eof_and_respects_new_owners() {
    let policy = Arc::new(Mutex::new(ORIGINAL.to_owned()));
    let wifi = Arc::new(Wifi::default());
    let mock = zbus::connection::Builder::session()
        .unwrap()
        .name("fi.w1.wpa_supplicant1")
        .unwrap()
        .serve_at(ROOT, Supplicant)
        .unwrap()
        .serve_at(INTERFACE, Adapter(wifi.clone()))
        .unwrap()
        .serve_at(NETWORK, Profile(policy.clone()))
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut bus = Bus::open(zbus::Connection::session().await.unwrap())
        .await
        .unwrap();
    check_child_process(&bus, &policy).await;
    assert!(matches!(
        bus.probe().await.unwrap(),
        ScanSupport::Compatible
    ));
    let err = bus.interface("denied").await.unwrap_err();
    assert!(matches!(bus::failure(&err), ScanSupport::Denied));
    let file = scratch("watch");
    let mut journal = Journal::lock(&file).unwrap();
    for edit in [None, Some("simple:10:-70:90")] {
        let (mut client, mut child) = Socket::pair().unwrap();
        let observed = policy.clone();
        let (result, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(
                supervise(&bus, &mut journal, "wifi", &mut child),
                async move {
                    let mut status = [0];
                    client.read_exact(&mut status).await.unwrap();
                    assert_eq!(status, [1]);
                    assert!(observed.lock().unwrap().is_empty());
                    if let Some(new_policy) = edit {
                        *observed.lock().unwrap() = new_policy.to_owned();
                    }
                    // Crash equivalent. No orderly shutdown message.
                    drop(client);
                }
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(*policy.lock().unwrap(), edit.unwrap_or(ORIGINAL));
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
    let (mut client, mut child) = Socket::pair().unwrap();
    let denied = supervise(&bus, &mut journal, "denied", &mut child).await;
    keep_location(&mut child, false, denied).await.unwrap_err();
    assert_eq!(client.read_u8().await.unwrap(), 0);
    let denied = supervise(&bus, &mut journal, "denied", &mut child).await;
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(keep_location(&mut child, true, denied), async move {
            assert_eq!(client.read_u8().await.unwrap(), 2);
            drop(client);
        })
    })
    .await
    .unwrap();
    assert!(result.is_err());
    *policy.lock().unwrap() = ORIGINAL.into();
    journal.pause(&bus, INTERFACE, NETWORK).await.unwrap();
    assert!(journal.pending().unwrap());
    drop(journal);
    assert!(policy.lock().unwrap().is_empty());
    assert!(matches!(
        bus.probe().await.unwrap(),
        ScanSupport::Unavailable
    ));
    let mut journal = Journal::lock(&file).unwrap();
    journal.restore(&bus).await.unwrap();
    assert_eq!(*policy.lock().unwrap(), ORIGINAL);
    journal.pause(&bus, INTERFACE, NETWORK).await.unwrap();
    bus.id.push('0');
    journal.restore(&bus).await.unwrap();
    bus.id.pop();
    assert!(policy.lock().unwrap().is_empty());
    assert!(journal.pause(&bus, INTERFACE, NETWORK).await.is_err());
    *policy.lock().unwrap() = ORIGINAL.into();
    let (mut client, mut child) = Socket::pair().unwrap();
    let (ended, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(supervise(&bus, &mut journal, "wifi", &mut child), async {
            assert_eq!(client.read_u8().await.unwrap(), 1);
            signal_change(&mock, &wifi, 1).await;
            wifi.checked.notified().await;
            assert!(policy.lock().unwrap().is_empty());
            signal_change(&mock, &wifi, 2).await;
        })
    })
    .await
    .unwrap();
    ended.unwrap();
    assert_eq!(*policy.lock().unwrap(), ORIGINAL);
    drop(journal);
    std::fs::remove_file(file).unwrap();
}
