use super::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str};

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
    assert_eq!(sibling.get_args().collect::<Vec<_>>(), [exe.as_os_str()]);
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

struct Wifi;
#[zbus::interface(name = "fi.w1.wpa_supplicant1.Interface")]
impl Wifi {
    #[zbus(property)]
    fn state(&self) -> &str {
        "completed"
    }
    #[zbus(property)]
    fn current_network(&self) -> OwnedObjectPath {
        NETWORK.try_into().unwrap()
    }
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
    fn set_properties(&mut self, mut values: HashMap<String, OwnedValue>) {
        assert_eq!(values.len(), 1);
        *self.0.lock().unwrap() = String::try_from(values.remove("bgscan").unwrap()).unwrap();
    }
}

// CI runs isolated_linux_ tests in a dedicated dbus-run-session. Never access
// the system bus, a real profile or a real wireless adapter in this fixture.
#[tokio::test]
#[ignore = "requires a private session bus"]
async fn isolated_linux_bgscan_restores_on_eof_and_respects_new_owners() {
    let policy = Arc::new(Mutex::new(ORIGINAL.to_owned()));
    let _mock = zbus::connection::Builder::session()
        .unwrap()
        .name("fi.w1.wpa_supplicant1")
        .unwrap()
        .serve_at(ROOT, Supplicant)
        .unwrap()
        .serve_at(INTERFACE, Wifi)
        .unwrap()
        .serve_at(NETWORK, Profile(policy.clone()))
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut bus = Bus::open(zbus::Connection::session().await.unwrap())
        .await
        .unwrap();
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
    supervise(&bus, &mut journal, "denied", &mut child)
        .await
        .unwrap_err();
    assert_eq!(client.read_u8().await.unwrap(), 0);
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
    assert!(policy.lock().unwrap().is_empty());
    assert!(journal.pause(&bus, INTERFACE, NETWORK).await.is_err());
    drop(journal);
    std::fs::remove_file(file).unwrap();
}
