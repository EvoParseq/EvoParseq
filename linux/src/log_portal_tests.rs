//! Exercise the real ashpd request and response on CI's isolated session bus.
use super::{choose_log_file, log_destination};
use std::collections::HashMap;
use std::time::Duration;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

struct Chooser;

#[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
impl Chooser {
    async fn save_file(
        &self,
        _parent: &str,
        title: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
    ) -> OwnedObjectPath {
        assert_eq!(title, crate::log_export::LABEL);
        let token = <&str>::try_from(&options["handle_token"]).unwrap();
        let name = <&str>::try_from(&options["current_name"]).unwrap();
        let sender = header.sender().unwrap().as_str();
        let id = sender.trim_start_matches(':').replace('.', "_");
        let path = OwnedObjectPath::try_from(format!(
            "/org/freedesktop/portal/desktop/request/{id}/{token}"
        ))
        .unwrap();
        if name != "stall.jsonl" {
            let code = match name {
                "cancel.jsonl" => 1u32,
                "error.jsonl" => 2,
                _ => 0,
            };
            let mut fields = HashMap::new();
            if code == 0 && name != "empty.jsonl" {
                let uri = if name == "remote.jsonl" {
                    "https://example.invalid/test"
                } else {
                    "file:///tmp/test%20log.jsonl"
                };
                fields.insert("uris", Value::from(vec![uri]));
            }
            bus.emit_signal(
                Some(sender),
                path.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(code, fields),
            )
            .await
            .unwrap();
        }
        path
    }
}

#[tokio::test]
#[ignore = "requires CI's private dbus-run-session"]
async fn isolated_linux_log_dialog_retries_after_timeout_and_cancel() {
    let _portal = zbus::connection::Builder::session()
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at("/org/freedesktop/portal/desktop", Chooser)
        .unwrap()
        .build()
        .await
        .unwrap();
    let error = choose_log_file("stall.jsonl", Duration::from_millis(300))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("timed out"));
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(log_destination("cancel.jsonl").await.unwrap().is_none());
        for name in ["error.jsonl", "empty.jsonl", "remote.jsonl"] {
            assert!(log_destination(name).await.is_err());
        }
        let file = log_destination("test.jsonl").await.unwrap().unwrap();
        assert_eq!(file, std::path::Path::new("/tmp/test log.jsonl"));
    })
    .await
    .unwrap();
}
