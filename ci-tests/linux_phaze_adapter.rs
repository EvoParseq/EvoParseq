//! Synthetic Linux Phaze adapter lifecycle; no network, compositor or decoder.
use super::*;
use crate::interop_client::Platform;
use crate::session_controls::Command;
use evoparseq_host_interop::{CursorFormat, CursorImage, Output};
use std::sync::Arc;

fn fixture(run: impl FnOnce(&mut Adapter<'_>, &mut interop_client::State)) {
    let ctx = crate::playback::Wake::default();
    let playback = Playback::new(ctx);
    let telemetry = telemetry::Session::new(crate::connection::Mode::Phaze);
    playback.attach_displays(&telemetry.displays, 0);
    *telemetry.displays.primary.lock().unwrap() = Arc::downgrade(&playback);
    playback.set_input_geometry((1920, 1080));
    let path = std::env::temp_dir().join(format!(
        "evoparseq-phaze-contract-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let manager = Manager::open(path.clone());
    let mut adapter = Adapter {
        playback: &playback,
        telemetry: &telemetry,
        manager: &manager,
        desktop: Default::default(),
        secondary: Default::default(),
        owner: None,
        drag_origin: None,
        events: Default::default(),
        clipboard: Default::default(),
        peers: Default::default(),
        next: Instant::now(),
        authenticated: false,
        paste_after_send: false,
        paste_ready: false,
    };
    let mut state = interop_client::State {
        stream: crate::interop_session::Stream::new(VideoConfig {
            hevc: false,
            ..Default::default()
        }),
        received: 128,
        sent: 64,
        rtt: Some(Duration::from_millis(5)),
        fec: None,
        audio_bytes: 32,
        routing: Default::default(),
        hid_devices: (false, false),
    };
    run(&mut adapter, &mut state);
    telemetry.displays.clear();
    if path.exists() {
        std::fs::remove_file(path).unwrap();
    }
}
fn output(id: u32, active: bool) -> Output {
    Output {
        id,
        name: format!("Synthetic {id}"),
        width: 1920,
        height: 1080,
        active,
        primary: id == 1,
        physical_size: [0, 0],
        refresh_fields: Default::default(),
    }
}

#[test]
fn linux_phaze_callbacks_keep_display_cursor_clipboard_and_admin_state_consistent() {
    fixture(|adapter, _| {
        adapter.stage("signaling_connected");
        assert!(!adapter.authenticated);
        adapter.stage("dtls_authenticated");
        assert!(adapter.authenticated);
        adapter.outputs(&[output(1, true), output(2, false), output(3, true)]);
        {
            let host = adapter.telemetry.host.lock().unwrap();
            assert_eq!(
                host.outputs
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>(),
                ["1", "3"]
            );
            assert_eq!(host.revision, 1);
        }
        adapter.stream_request_sent(3, VideoConfig::default());
        {
            let host = adapter.telemetry.host.lock().unwrap();
            assert_eq!(host.phaze_output.as_deref(), Some("3"));
            assert!(!host.pending);
            assert_eq!(host.revision, 2);
        }
        adapter.cursor_mode(true, false);
        assert_eq!(adapter.playback.phaze_pointer_mode(), (true, false));
        adapter.cursor_mode(false, true);
        assert_eq!(adapter.playback.phaze_pointer_mode(), (false, true));
        adapter.cursor_image(CursorImage {
            format: CursorFormat::Rgba,
            size: (1, 1),
            hotspot: (0, 0),
            bytes: &[1, 2, 3, 255],
        });
        assert!(adapter.playback.cursor_image().is_some());
        adapter.cursor_image(CursorImage {
            format: CursorFormat::Rgba,
            size: (1, 1),
            hotspot: (0, 0),
            bytes: &[],
        });
        assert!(adapter.playback.cursor_image().is_none());
        adapter.clipboard("denied");
        assert!(adapter.clipboard.local_changed("denied"));
        adapter
            .playback
            .clipboard_allowed
            .store(true, Ordering::Release);
        adapter.clipboard("accepted");
        assert!(!adapter.clipboard.local_changed("accepted"));
        adapter.paste_after_send = true;
        adapter.control_sent(&ClientControl::Clipboard("local".into()), false);
        assert!(!adapter.paste_ready);
        assert!(adapter.clipboard.local_changed("local"));
        adapter.paste_after_send = true;
        adapter.control_sent(&ClientControl::Clipboard("local".into()), true);
        assert!(adapter.paste_ready);
        assert!(!adapter.clipboard.local_changed("local"));
        adapter.peer_state(
            7,
            serde_json::from_str(
                r#"{"guests":[{"id":7,"user_name":"fixture","has_control":true,"admin":true}]}"#,
            )
            .unwrap(),
        );
        assert!(adapter.telemetry.host.lock().unwrap().windows);
        adapter.peer_state(7, Default::default());
        assert!(!adapter.telemetry.host.lock().unwrap().windows);
        adapter.reset_video();
        let _ = adapter.take_recovery();
        assert!(!adapter.take_recovery());
    });
}

#[test]
fn linux_phaze_poll_keeps_clipboard_focus_and_disconnect_permissions() {
    fixture(|adapter, state| {
        let mut input = InputBatch::default();
        let mut controls = Vec::new();
        state.routing.select("TURN / TLS", true);
        assert!(
            adapter
                .poll(state, None, &mut input, &mut controls)
                .unwrap()
        );
        let sample = adapter.telemetry.bus.read().unwrap();
        assert_eq!(sample.route, "Unknown");
        assert_eq!(sample.received, None);
        assert!(!adapter.playback.input_ready());
        state.fec = Some(evoparseq_host_interop::FecDelivery {
            recovered: 3,
            ..Default::default()
        });
        adapter.stage("dtls_authenticated");
        state.routing.stage("dtls_authenticated");
        adapter.next = Instant::now();
        assert!(
            adapter
                .poll(state, Some(1), &mut input, &mut controls)
                .unwrap()
        );
        let sample = adapter.telemetry.bus.read().unwrap();
        assert_eq!(sample.route, "TURN");
        assert_eq!(sample.received, Some(128));
        assert_eq!(sample.phaze_fec, state.fec);
        assert_eq!(sample.turn_protocol.as_deref(), Some("TLS"));
        assert!(adapter.playback.input_ready());
        adapter.playback.push_input(Desktop::Focus(true));
        adapter
            .playback
            .clipboard_allowed
            .store(true, Ordering::Release);
        adapter.playback.push_session(Command::Clipboard {
            text: "synthetic".into(),
            paste: true,
        });
        assert!(
            adapter
                .poll(state, Some(1), &mut input, &mut controls)
                .unwrap()
        );
        assert!(matches!(&controls[..],[ClientControl::Clipboard(text)]if text=="synthetic"));
        assert!(adapter.paste_after_send);
        adapter.control_sent(&controls[0], true);
        controls.clear();
        input.clear();
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(
            !input.is_empty(),
            "paste must inject input only after successful clipboard send"
        );
        adapter.playback.push_session(Command::Clipboard {
            text: "pending".into(),
            paste: true,
        });
        adapter.playback.push_input(Desktop::Focus(false));
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(controls.is_empty());
        assert!(!adapter.paste_after_send);
        adapter.playback.push_session(Command::Disconnect);
        assert!(
            !adapter
                .poll(state, Some(1), &mut input, &mut controls)
                .unwrap()
        );
        adapter.playback.stop();
        assert!(
            !adapter
                .poll(state, Some(1), &mut input, &mut controls)
                .unwrap()
        );
    });
}

#[test]
fn linux_phaze_secondary_lifecycle_rejects_duplicate_and_hid_display_requests() {
    fixture(|adapter, state| {
        let mut input = InputBatch::default();
        let mut controls = Vec::new();
        adapter.outputs(&[output(1, true), output(2, true), output(3, true)]);
        adapter.playback.push_session(Command::AddPhazeDisplay(2));
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(adapter.telemetry.displays.has_phaze_output(2));
        assert!(matches!(
            adapter.display_command(),
            Some(DisplayCommand::Open(2, _))
        ));
        adapter.playback.push_session(Command::AddPhazeDisplay(2));
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(
            adapter
                .telemetry
                .host
                .lock()
                .unwrap()
                .status
                .contains("already open")
        );
        state.hid_devices = (true, false);
        adapter.playback.push_session(Command::AddPhazeDisplay(3));
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(
            adapter
                .telemetry
                .host
                .lock()
                .unwrap()
                .status
                .contains("normal input")
        );
        assert!(!adapter.telemetry.displays.has_phaze_output(3));
        state.hid_devices = (false, false);
        adapter
            .playback
            .push_session(Command::SelectDisplay("2".into()));
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(
            adapter
                .telemetry
                .host
                .lock()
                .unwrap()
                .status
                .contains("already open")
        );
        let peer = adapter.telemetry.displays.get(1).unwrap().playback.clone();
        peer.set_input_geometry((1280, 720));
        adapter.secondary_cursor_mode(2, true, false);
        assert_eq!(peer.phaze_pointer_mode(), (true, false));
        adapter.secondary_video(2, &[0, 0, 1, 0x65, 0x80], true);
        adapter.secondary_cursor_mode(999, true, false);
        adapter.secondary_video(999, &[], false);
        adapter.secondary_lost(999);
        assert!(adapter.telemetry.displays.has_phaze_output(2));
        adapter.secondary_lost(2);
        assert!(!adapter.telemetry.displays.has_phaze_output(2));
        adapter
            .playback
            .push_session(Command::SelectDisplay("3".into()));
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert_eq!(state.stream.take_request().unwrap().0, 3);
        adapter.playback.push_session(Command::SecureAttention);
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(controls.is_empty());
        adapter.peer_state(
            7,
            serde_json::from_str(
                r#"{"guests":[{"id":7,"user_name":"fixture","has_control":true,"admin":true}]}"#,
            )
            .unwrap(),
        );
        adapter.playback.push_session(Command::SecureAttention);
        adapter
            .poll(state, Some(1), &mut input, &mut controls)
            .unwrap();
        assert!(matches!(&controls[..], [ClientControl::SecureAttention]));
    });
}
