use crate::{
    account,
    account_signaling::Socket,
    attempt::{Attempt, Output, StunProvider},
    audio_pipewire, audio_stream, control, native_wire,
    video_stream::VideoProtocol,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    WebRtc,
    Lowlat,
    Phaze,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::WebRtc => "WebRTC",
            Self::Lowlat => "lowlat",
            Self::Phaze => "Phaze",
        }
    }
}

pub fn run_stream(
    session: &account::Session,
    peer: &str,
    mode: Mode,
    playback: &Arc<crate::playback::Playback>,
    telemetry: &Arc<crate::telemetry::Session>,
    settings: &Arc<crate::connection_settings::Manager>,
) -> Result<String> {
    // Unlock portal-backed secrets on this blocking account worker before the
    // async ICE resolver runs. Keyring UI never runs on a media/render thread.
    let (preferences, error) = settings.view();
    ensure!(error.is_none(), "Fix connection settings before connecting");
    preferences.validate()?;
    playback.bind_input_consumer();
    crate::event_log::record(
        "INFO",
        "connection_started",
        serde_json::json!({"transport":mode.label()}),
    );
    if session.service() == account::Service::Phaze {
        return crate::interop_linux::run(session, peer, playback, telemetry, settings);
    }
    ensure!(mode != Mode::Phaze, "Sign in with a Phaze account first.");
    let socket = Socket::open(session)?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| anyhow::anyhow!("Could not generate connection ID"))?;
    let id: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let result = match mode {
        Mode::WebRtc => run_webrtc(&socket, peer, &id, playback, telemetry, settings),
        Mode::Lowlat => run_lowlat(&socket, peer, &id, playback, telemetry, settings),
        Mode::Phaze => unreachable!("Phaze handled before Parsec signaling"),
    };
    (socket.writer)(
        native_wire::envelope("offer_cancel", peer, &id, serde_json::json!({})).to_string(),
    );
    crate::event_log::record(
        if result.is_ok() { "INFO" } else { "ERROR" },
        "connection_finished",
        serde_json::json!({"transport":mode.label(),"success":result.is_ok()}),
    );
    result
}

fn create_webrtc_attempt(
    id: &str,
    output: Output,
    config: control::Config,
    playback: &Arc<crate::playback::Playback>,
    settings: Option<Arc<dyn crate::rtc_configuration::NetworkSettings>>,
    audio_budget: Option<u32>,
) -> Result<Attempt> {
    // Match the existing Windows/Android Parsec host compatibility policy.
    // This permits legacy RSA key sizes only; signature and SDP fingerprint
    // checks remain enabled; this policy is independent of rendering state.
    let attempt = Attempt::spawn_configured(
        id,
        output,
        Some(config),
        StunProvider::Parsec,
        true,
        settings,
    )?;
    attempt.start_native_media(Some(playback.clone()), audio_budget);
    Ok(attempt)
}

fn run_webrtc(
    socket: &Socket,
    peer: &str,
    id: &str,
    playback: &Arc<crate::playback::Playback>,
    telemetry: &Arc<crate::telemetry::Session>,
    settings: &Arc<crate::connection_settings::Manager>,
) -> Result<String> {
    let writer = socket.writer.clone();
    let target = peer.to_owned();
    let offer_id = id.to_owned();
    let output = Output::new(Arc::new(move |description| {
        Ok(description.is_some_and(|description| {
            writer(native_wire::offer(
                &target,
                &offer_id,
                &description.credentials,
            ))
        }))
    }));
    let config = control::Config {
        video_protocol: VideoProtocol {
            version: 1,
            message_size: 11,
            version_offset: 0,
            flag_offset: 4,
        },
        allow_hevc: playback.hevc(),
        ten_bit: playback.ten_bit(),
        chroma_444: playback.full_chroma(),
    };
    let audio_config =
        audio_pipewire::Config::new(&settings.view().0, crate::audio_layout::Layout::STEREO);
    let mut attempt = create_webrtc_attempt(
        id,
        output,
        config.clone(),
        playback,
        Some(settings.clone()),
        Some(audio_config.maximum_ms),
    )?;
    attempt.set_linux_telemetry(telemetry.bus.clone(), telemetry.generation);
    attempt.set_linux_displays(&telemetry.displays);
    let receiver = attempt
        .audio_receiver()
        .context("Audio pipeline unavailable")?;
    let mut input = Input::default();
    let mut diagnostics = crate::telemetry::Control::default();
    let result = observe(
        Mode::WebRtc,
        receiver,
        playback,
        telemetry,
        audio_config,
        |signaling_closed| {
            if !*signaling_closed {
                for _ in 0..64 {
                    match socket.next() {
                        Ok(Some(text)) => {
                            ensure!(
                                !native_wire::incoming(&text, id, &attempt)?,
                                "The host closed the connection"
                            );
                        }
                        Ok(None) => break,
                        Err(_) if attempt.control_ready() => {
                            *signaling_closed = true;
                            break;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            while let Some(event) = attempt.pop_event() {
                if event["type"] == 8 {
                    ensure!(
                        (socket.writer)(native_wire::candidate(&event, peer, id)),
                        "Could not send a local candidate"
                    );
                }
            }
            if let Some(code) = attempt.host_status() {
                bail!("The host refused or ended the connection (status {code})");
            }
            if let Some(generation) = playback.take_keyframe_request()? {
                if let Err(error) = attempt.send_binary(0, config.keyframe_request()) {
                    playback.keyframe_request_failed(generation);
                    return Err(error);
                }
            }
            for _ in 0..16 {
                let Some((channel, text, payload)) = attempt.pop_binary() else {
                    break;
                };
                if channel == 0 && !text {
                    input.cursor_frame(&payload, playback);
                    diagnostics.receive(&payload, telemetry);
                    if payload.get(12) == Some(&9) {
                        continue;
                    }
                    if let Ok(message) = control::decode(&payload) {
                        if let control::Message::Status(code) = &message {
                            ensure!(*code == 0, "The host ended the connection (status {code})");
                        }
                        input.clipboard_frame(&message, &payload, playback);
                        input.host_control(&message, playback);
                    }
                }
            }
            if let Some(stage) = attempt.failure_stage() {
                bail!("WebRTC connection failed ({stage})");
            }
            diagnostics.update(attempt.control_ready(), telemetry, |bytes| {
                attempt.send_binary(0, bytes)
            })?;
            telemetry.displays.poll(playback, |bytes| {
                attempt.send_binary(0, bytes::Bytes::copy_from_slice(bytes))
            })?;
            input.pump(
                playback,
                attempt.control_ready(),
                |bytes| attempt.send_binary(0, bytes::Bytes::copy_from_slice(bytes)),
                |command| {
                    diagnostics.command(
                        command,
                        telemetry,
                        playback.input_geometry(),
                        |bytes| attempt.send_binary(0, bytes),
                    )?;
                    telemetry.sync_input(playback);
                    Ok(())
                },
            )?;
            Ok((
                attempt.control_ready(),
                attempt.video_snapshot(),
                false,
                input.wait,
            ))
        },
    );
    let result = result.map_err(|error| {
        let state = attempt.snapshot();
        let message = format!(
            "{error}. Offer ready: {}; remote description: {}; ICE candidates (local/remote): {}/{}; open channels: {}; transport: {}; native media: {}; failure channel: {}; control receipts: {} / {} bytes; max C/V/A: {}",
            state["offer_ready"],
            state["remote_description_set"],
            state["local_candidates"],
            state["remote_candidates"],
            state["channels_open"],
            state["transport_states"],
            state["unavailable_media_bypasses_control_queue"],
            state["failure_channel"],
            state["queued_messages"],
            state["queued_message_bytes"],
            state["channel_max_message_bytes"],
        );
        eprintln!("{message}");
        anyhow::anyhow!(message)
    });
    input.release(playback, |bytes| {
        attempt.send_binary(0, bytes::Bytes::copy_from_slice(bytes))
    });
    diagnostics.stop(telemetry, |bytes| attempt.send_binary(0, bytes));
    attempt.disconnect();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_playback_keeps_host_certificate_policy_and_native_media_delivery() {
        let playback = crate::playback::Playback::new(crate::playback::Wake::default());
        let output = Output::new(Arc::new(|_| Ok(true)));
        let config = control::Config {
            video_protocol: VideoProtocol {
                version: 1,
                message_size: 11,
                version_offset: 0,
                flag_offset: 4,
            },
            allow_hevc: false,
            ten_bit: false,
            chroma_444: false,
        };
        let mut attempt = create_webrtc_attempt(
            "linux-certificate-policy",
            output,
            config,
            &playback,
            None,
            Some(100),
        )
        .unwrap();
        let report = attempt.snapshot();
        assert_eq!(report["legacy_rsa_1024_enabled"], true);
        assert_eq!(report["unavailable_media_bypasses_control_queue"], true);
        attempt.cancel();
        attempt.wait_finished(Duration::from_secs(12)).unwrap();
        assert!(
            playback.stopped(),
            "the real native sink must be bound to the connection"
        );
    }
}

fn run_lowlat(
    socket: &Socket,
    peer: &str,
    id: &str,
    playback: &Arc<crate::playback::Playback>,
    telemetry: &Arc<crate::telemetry::Session>,
    settings: &Arc<crate::connection_settings::Manager>,
) -> Result<String> {
    use evoparseq_lowlat::{
        lowlat::{Event, Route},
        signaling::Signaling,
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (route, mut relays, preferences) = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(15),
            crate::lowlat_routes::route(settings),
        )
        .await
        .context("LOWLAT route resolution timed out")?
    })?;
    let layout = if preferences.experimental_surround_audio {
        crate::audio_device::default_layout().unwrap_or(crate::audio_layout::Layout::STEREO)
    } else {
        crate::audio_layout::Layout::STEREO
    };
    let audio_config = audio_pipewire::Config::new(&preferences, layout);
    let mut wire_id = id.to_owned();
    let mut answered_at: Option<Instant> = None;
    let mut deadline = Instant::now() + Duration::from_secs(30);
    let mut direct = matches!(&route, Route::Direct { .. });
    let mut retries = 0;
    let mut hid = crate::hid_policy::Router {
        mouse: preferences.hid_mouse_enabled(),
        keyboard: preferences.hid_keyboard_enabled(),
        ..Default::default()
    };
    telemetry
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .hid_mouse = hid.mouse;
    let mut session = crate::lowlat_ingress::session(
        playback.hevc(),
        playback.ten_bit(),
        playback.full_chroma(),
        preferences.allow_raw_audio,
        layout,
    )?;
    session.set_linux_qos(preferences.experimental_tcp_qos);
    session.enable_hid_input(hid.mouse, hid.keyboard);
    session.wake_consumer(std::thread::current());
    let credentials = session.offer(&wire_id, route)?;
    let mut source = session.take_media()?;
    let mut signaling = Signaling::new(peer, &wire_id)?;
    ensure!(
        (socket.writer)(signaling.offer(&credentials).to_string()),
        "Could not send LOWLAT offer"
    );
    let audio = audio_stream::Pipeline::start_with_layout(Some(audio_config.maximum_ms), layout);
    let sender = audio.sender().context("Audio pipeline unavailable")?;
    let mut ingress = crate::lowlat_ingress::VideoState::new(
        playback.hevc(),
        playback.ten_bit(),
        playback.full_chroma(),
    );
    let mut established = false;
    let mut input = Input::default();
    let mut hid_previous = [(false, 0); 2];
    let mut diagnostics = crate::telemetry::Control::default();
    diagnostics.hid_mouse = hid.mouse;
    let result = observe(
        Mode::Lowlat,
        audio.native_receiver(),
        playback,
        telemetry,
        audio_config,
        |signaling_closed| {
            if !*signaling_closed {
                for _ in 0..64 {
                    match socket.next() {
                        Ok(Some(text)) => {
                            signaling.receive(&text, &mut session)?;
                            let value: serde_json::Value = serde_json::from_str(&text)?;
                            if value["action"] == "answer_relay"
                                && value["payload"]["attempt_id"].as_str() == Some(wire_id.as_str())
                            {
                                answered_at.get_or_insert_with(Instant::now);
                            }
                        }
                        Ok(None) => break,
                        Err(_) if established => {
                            *signaling_closed = true;
                            break;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            let mut ended = false;
            for _ in 0..64 {
                let Some(event) = session.poll()? else { break };
                if let Some(candidate) = signaling.candidate(&event) {
                    ensure!(
                        (socket.writer)(candidate.to_string()),
                        "Could not send LOWLAT candidate"
                    );
                }
                match event {
                    Event::Established { .. } => established = true,
                    Event::ExternalControl { bytes } => {
                        input.cursor_frame(&bytes, playback);
                        diagnostics.receive(&bytes, telemetry);
                        if bytes.get(12) == Some(&9) {
                            continue;
                        }
                        if let Ok(message) = control::decode(&bytes) {
                            if let control::Message::Status(code) = &message {
                                ensure!(
                                    *code == 0,
                                    "The host ended the connection (status {code})"
                                );
                            }
                            input.clipboard_frame(&message, &bytes, playback);
                            input.host_control(&message, playback);
                        }
                    }
                    Event::Ended { outcome } => {
                        ensure!(!established, "LOWLAT connection ended: {outcome:?}");
                        ended = true;
                    }
                    Event::IoFailure { stage, kind, .. } => {
                        ensure!(
                            !established,
                            "LOWLAT IO failed: {} ({kind:?})",
                            stage.name()
                        );
                        ended = true;
                    }
                    _ => {}
                }
            }
            if crate::lowlat_routes::retry_due(
                established,
                ended,
                Instant::now() >= deadline,
                answered_at.filter(|_| direct).map(|at| at.elapsed()),
            ) {
                ensure!(retries < 32, "LOWLAT configured route attempts exhausted");
                if relays.is_none() {
                    relays = Some(runtime.block_on(async {
                        tokio::time::timeout(
                            Duration::from_secs(15),
                            crate::lowlat_routes::relay_route(settings, &preferences),
                        )
                        .await
                        .context("LOWLAT relay resolution timed out")?
                    })?);
                }
                if playback.stopped() {
                    return Ok((false, ingress.snapshot(), false, Duration::from_millis(10)));
                }
                let route = relays
                    .as_mut()
                    .and_then(|routes| routes.pop_front())
                    .context("LOWLAT configured routes exhausted")?;
                session.close();
                ensure!(
                    (socket.writer)(
                        native_wire::envelope(
                            "offer_cancel",
                            peer,
                            &wire_id,
                            serde_json::json!({})
                        )
                        .to_string()
                    ),
                    "Could not withdraw LOWLAT offer"
                );
                wire_id = crate::lowlat_routes::native_attempt_id()?;
                session = crate::lowlat_ingress::session(
                    playback.hevc(),
                    playback.ten_bit(),
                    playback.full_chroma(),
                    preferences.allow_raw_audio,
                    layout,
                )?;
                session.set_linux_qos(preferences.experimental_tcp_qos);
                session.enable_hid_input(hid.mouse, hid.keyboard);
                session.wake_consumer(std::thread::current());
                let credentials = session.offer(&wire_id, route)?;
                source = session.take_media()?;
                signaling = Signaling::new(peer, &wire_id)?;
                ensure!(
                    (socket.writer)(signaling.offer(&credentials).to_string()),
                    "Could not send LOWLAT relay offer"
                );
                direct = false;
                retries += 1;
                answered_at = None;
                deadline = Instant::now() + Duration::from_secs(30);
                return Ok((false, ingress.snapshot(), true, Duration::from_millis(10)));
            }
            if let Some(generation) = playback.take_keyframe_request()? {
                ingress.wait_for_keyframe();
                if !session.request_keyframe_format(false) {
                    playback.keyframe_request_failed(generation);
                    anyhow::bail!("LOWLAT could not request a video resume keyframe");
                }
            }
            diagnostics.update(established, telemetry, |bytes| session.send_frame(&bytes))?;
            if telemetry.sample_due() {
                let lowlat = session.snapshot();
                let framing = ingress.snapshot();
                let mut sample = crate::stats::Sample {
                    state: if lowlat.connected {
                        "connected"
                    } else {
                        "connecting"
                    }
                    .into(),
                    rtt_ms: lowlat.rtt_ms,
                    received: Some(lowlat.udp_received),
                    sent: Some(lowlat.udp_sent),
                    audio_bytes: lowlat.channels[2].bytes,
                    codec: framing.codec,
                    profile: framing.sps_profile_idc,
                    hevc_advertised: playback.hevc(),
                    ..Default::default()
                };
                sample.lowlat = Some(lowlat);
                telemetry.bus.publish(telemetry.generation, sample);
            }
            telemetry
                .displays
                .poll(playback, |bytes| session.send_frame(bytes))?;
            let more_displays = telemetry.displays.lowlat(&mut source)?;
            let session_ref = std::cell::RefCell::new(&mut session);
            let hid_active = if hid.mouse || hid.keyboard {
                session_ref.borrow().hid_input_state()
            } else {
                [(false, 0); 2]
            };
            for (index, (enabled, device)) in [(hid.mouse, "mouse"), (hid.keyboard, "keyboard")]
                .into_iter()
                .enumerate()
            {
                if enabled && hid_previous[index] != hid_active[index] {
                    crate::event_log::record(
                        if hid_active[index].1 == 0 {
                            "INFO"
                        } else {
                            "ERROR"
                        },
                        "hid_input_state_changed",
                        serde_json::json!({"device":device,"active":hid_active[index].0,"error":hid_active[index].1}),
                    );
                    hid_previous[index] = hid_active[index];
                }
            }
            let primary = hid.mouse
                && telemetry
                    .host
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .primary_ready;
            input.pump(
                playback,
                established,
                |bytes| {
                    hid.send(
                        bytes,
                        playback.input_geometry(),
                        primary,
                        hid_active,
                        |bytes| session_ref.borrow_mut().send_frame(bytes),
                    )
                },
                |command| {
                    diagnostics.command(
                        command,
                        telemetry,
                        playback.input_geometry(),
                        |bytes| session_ref.borrow_mut().send_frame(&bytes),
                    )?;
                    telemetry.sync_input(playback);
                    Ok(())
                },
            )?;
            let pumped =
                crate::lowlat_ingress::pump(&mut source, &mut ingress, playback.as_ref(), &sender)?;
            Ok((
                established,
                ingress.snapshot(),
                pumped.more_pending() || more_displays,
                input.wait,
            ))
        },
    );
    input.release(playback, |bytes| session.send_frame(bytes));
    diagnostics.stop(telemetry, |bytes| session.send_frame(&bytes));
    session.close();
    (socket.writer)(
        native_wire::envelope("offer_cancel", peer, &wire_id, serde_json::json!({})).to_string(),
    );
    result
}

fn observe(
    mode: Mode,
    receiver: audio_stream::NativeReceiver,
    playback: &Arc<crate::playback::Playback>,
    telemetry: &Arc<crate::telemetry::Session>,
    audio_config: audio_pipewire::Config,
    mut poll: impl FnMut(&mut bool) -> Result<(bool, crate::video_stream::Snapshot, bool, Duration)>,
) -> Result<String> {
    let _output = audio_pipewire::Output::start(&receiver, telemetry.output.clone(), audio_config)?;
    telemetry.set_audio(receiver);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut signaling_closed = false;
    let mut keyframe_received = false;
    let mut connected = false;
    let lowlat = mode == Mode::Lowlat;
    let mode = mode.label();
    let mut ready_at = None;
    loop {
        if playback.stopped() {
            return Ok(format!("{mode} stream disconnected"));
        }
        playback.poll_gpu();
        let (ready, video, more_pending, wait) = poll(&mut signaling_closed)?;
        connected |= ready;
        let now = Instant::now();
        if ready {
            ready_at.get_or_insert(now);
        }
        keyframe_received |= ready && video.parameter_sets_and_idr_observed;
        if !keyframe_received
            && if lowlat {
                ready_at.is_some_and(|at| now.duration_since(at) >= Duration::from_secs(20))
            } else {
                now >= deadline
            }
        {
            if connected {
                bail!("{mode} connected, but no complete video keyframe arrived within 20 seconds");
            }
            bail!("{mode} connection timed out");
        }
        if !more_pending {
            std::thread::park_timeout(wait.min(Duration::from_millis(10)));
        }
    }
}

/// Transport binding only: state, framing, release policy and geometry are shared.
struct Input {
    engine: crate::desktop_input::Engine,
    owner: usize,
    drag_origin: Option<usize>,
    pads: crate::gamepad::Manager,
    clipboard: crate::clipboard_sync::State,
    poller: crate::gamepad::polling::Poller,
    devices: Option<crate::gamepad_linux::Devices>,
    wait: Duration,
    events: std::collections::VecDeque<crate::input_handoff::Event>,
}
impl Default for Input {
    fn default() -> Self {
        #[cfg(not(test))]
        let devices = crate::gamepad_linux::Devices::new().ok();
        #[cfg(test)]
        let devices = None; // Isolated protocol tests never open real controllers.
        if devices.is_none() {
            crate::event_log::record(
                "WARN",
                "controller_backend_unavailable",
                serde_json::json!({}),
            );
        }
        Self {
            engine: Default::default(),
            owner: 1,
            drag_origin: None,
            pads: Default::default(),
            clipboard: Default::default(),
            poller: Default::default(),
            devices,
            wait: crate::gamepad::DISCOVERY,
            events: Default::default(),
        }
    }
}
impl Input {
    fn clipboard_frame(
        &mut self,
        message: &control::Message,
        bytes: &[u8],
        playback: &crate::playback::Playback,
    ) {
        let active = playback
            .displays()
            .and_then(|d| {
                d.get(
                    d.owner
                        .load(std::sync::atomic::Ordering::Acquire)
                        .saturating_sub(1),
                )
            })
            .map(|c| c.playback.clone());
        let playback = active.as_deref().unwrap_or(playback);
        if let control::Message::Buffer {
            event,
            payload: Some(range),
        } = message
        {
            if event["type"] == 3 && event["id"] == 7 {
                let bytes = &bytes[range.clone()];
                if let Ok(text) = std::str::from_utf8(bytes.strip_suffix(&[0]).unwrap_or(bytes)) {
                    let allowed = playback
                        .clipboard_allowed
                        .load(std::sync::atomic::Ordering::Acquire);
                    self.clipboard
                        .receive(text, allowed, |text| playback.clipboard_write(text));
                }
            }
        }
    }
    fn host_control(&mut self, message: &control::Message, playback: &crate::playback::Playback) {
        if let control::Message::Rumble { pad, low, high } = message {
            if let Some(devices) = &mut self.devices {
                self.pads.feedback(*pad, *low, *high, devices);
            }
        }
        let _ = playback;
    }
    fn cursor_frame(&mut self, bytes: &[u8], primary: &crate::playback::Playback) {
        let Ok(cursor) = evoparseq_lowlat::lowlat::cursor_message(bytes) else {
            return;
        };
        let update = cursor.update;
        let displays = primary.displays();
        let secondary = displays
            .as_ref()
            .and_then(|d| d.get(usize::from(update.stream)));
        let target = if update.stream == 0 {
            primary
        } else if let Some(channel) = &secondary {
            channel.playback.as_ref()
        } else {
            return;
        };
        if target.owns_input() {
            self.engine.host_cursor(
                update.relative,
                update.hidden,
                i32::from(update.x),
                i32::from(update.y),
            );
        }
        let capture = crate::desktop_input::relative_capture(update.relative, update.hidden);
        target.host_cursor(capture, i32::from(update.x), i32::from(update.y));
        target
            .host_relative
            .store(update.relative, std::sync::atomic::Ordering::Release);
    }

    fn pump(
        &mut self,
        playback: &crate::playback::Playback,
        ready: bool,
        mut send: impl FnMut(&[u8]) -> Result<()>,
        mut command: impl FnMut(crate::session_controls::Command) -> Result<()>,
    ) -> Result<()> {
        self.pump_one(playback, ready, &mut send, &mut command)?;
        if let Some(displays) = playback.displays() {
            for stream in 1..crate::display_stream::STREAMS {
                if let Some(channel) = displays.get(stream) {
                    if self
                        .pump_one(&channel.playback, ready, &mut send, &mut command)
                        .is_err()
                    {
                        channel.playback.stop();
                        crate::event_log::record(
                            "ERROR",
                            "additional_display_input_failed",
                            serde_json::json!({"stream":stream}),
                        );
                    }
                }
            }
        }
        Ok(())
    }
    fn desktop_event(
        &mut self,
        root: &crate::playback::Playback,
        stream: usize,
        event: crate::desktop_input::Event,
        send: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        use crate::desktop_input::Event;
        let other = (stream != root.stream())
            .then(|| root.display(stream))
            .flatten();
        let target = if stream == root.stream() {
            root
        } else if let Some(p) = &other {
            p.as_ref()
        } else {
            return Ok(());
        };
        if matches!(event, Event::Focus(true)) {
            if self.owner != stream + 1 {
                self.engine
                    .event(Event::Release, Instant::now(), &mut *send)?;
                self.owner = stream + 1;
            }
        } else if self.owner != stream + 1 {
            return Ok(());
        }
        if self.drag_origin.is_some() && matches!(event, Event::Pointer(_)) {
            return Ok(());
        }
        self.engine.geometry(target.input_geometry());
        if let Some((capture, x, y)) = target.cursor_state() {
            self.engine.host_cursor(capture, false, x, y);
        }
        if matches!(event, Event::Focus(false) | Event::Release) {
            self.clipboard.revoke();
        }
        self.engine.event(event, Instant::now(), |b| {
            Self::send_pointer(stream, b, send)
        })
    }
    fn send_pointer(
        stream: usize,
        bytes: &[u8],
        send: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if stream != 0 && bytes.len() == 13 && bytes[12] == 3 {
            send(&crate::display_stream::motion(stream, bytes)?)
        } else {
            send(bytes)
        }
    }
    fn drag_event(
        &mut self,
        root: &crate::playback::Playback,
        stream: usize,
        mut pointer: crate::desktop_input::Pointer,
        phase: crate::input_handoff::DragPhase,
        send: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        use crate::{desktop_input::Event, input_handoff::DragPhase};
        if phase == DragPhase::Begin {
            if self.drag_origin.is_some() || self.owner != stream + 1 {
                return Ok(());
            }
            self.drag_origin = Some(stream);
        }
        let Some(origin) = self.drag_origin else {
            return Ok(());
        };
        let other = (stream != root.stream())
            .then(|| root.display(stream))
            .flatten();
        let target = if stream == root.stream() {
            Some(root)
        } else {
            other.as_deref()
        };
        let cancelled = phase == DragPhase::Cancel || target.is_none_or(|p| p.stopped());
        if cancelled {
            pointer.buttons = 0;
            pointer.moved = false;
            pointer.relative = false;
            self.engine
                .event(Event::Pointer(pointer), Instant::now(), &mut *send)?;
            self.engine
                .event(Event::Release, Instant::now(), &mut *send)?;
        } else if let Some(target) = target {
            self.engine.geometry(target.input_geometry());
            pointer.buttons = if phase == DragPhase::Drop { 0 } else { 1 };
            pointer.relative = false;
            self.engine
                .event(Event::Pointer(pointer), Instant::now(), |b| {
                    Self::send_pointer(stream, b, send)
                })?;
        }
        if cancelled || phase == DragPhase::Drop {
            self.clipboard.revoke();
            self.drag_origin = None;
            let source = if origin == root.stream() {
                None
            } else {
                root.display(origin)
            };
            let source = if origin == root.stream() {
                Some(root)
            } else {
                source.as_deref()
            };
            if let Some(source) = source {
                source
                    .clipboard_allowed
                    .store(false, std::sync::atomic::Ordering::Release);
                source.deactivate_input();
                source
                    .native_drag
                    .store(false, std::sync::atomic::Ordering::Release);
            }
            if !cancelled && let Some(target) = target {
                // DnD can consume modifier releases. Retire them before the
                // target resumes ordinary input; the mouse is already up.
                self.engine
                    .event(Event::Release, Instant::now(), &mut *send)?;
                self.engine
                    .event(Event::Focus(true), Instant::now(), &mut *send)?;
                self.owner = stream + 1;
                target.activate_input();
                target
                    .drag_activation
                    .store(true, std::sync::atomic::Ordering::Release);
                target.repaint();
            }
        }
        Ok(())
    }
    fn pump_one(
        &mut self,
        playback: &crate::playback::Playback,
        ready: bool,
        mut send: impl FnMut(&[u8]) -> Result<()>,
        mut session_command: impl FnMut(crate::session_controls::Command) -> Result<()>,
    ) -> Result<()> {
        playback.set_input_ready(ready);
        if !ready {
            return Ok(());
        }
        if let Err(error) = playback.input.take(&mut self.events) {
            if playback.stream() == 0 || playback.owns_input() {
                let _ = self.engine.event(
                    crate::desktop_input::Event::Release,
                    Instant::now(),
                    &mut send,
                );
            }
            return Err(error);
        }
        while let Some(event) = self.events.pop_front() {
            match event {
                crate::input_handoff::Event::Desktop(event) => {
                    self.desktop_event(playback, playback.stream(), event, &mut send)?;
                }
                crate::input_handoff::Event::DisplayDesktop { stream, event } => {
                    self.desktop_event(playback, stream, event, &mut send)?;
                }
                crate::input_handoff::Event::DisplayDrag {
                    stream,
                    pointer,
                    phase,
                } => {
                    self.drag_event(playback, stream, pointer, phase, &mut send)?;
                }
                crate::input_handoff::Event::Session(
                    crate::session_controls::Command::Clipboard { text, paste },
                ) => {
                    if !playback.owns_input() {
                        continue;
                    }
                    self.engine.geometry(playback.input_geometry());
                    let allowed = ready
                        && playback
                            .clipboard_allowed
                            .load(std::sync::atomic::Ordering::Acquire);
                    self.clipboard.local(text, allowed, &mut send)?;
                    if allowed && paste {
                        for down in [true, false] {
                            self.engine.event(
                                crate::desktop_input::Event::Key {
                                    usage: 25,
                                    mods: 2,
                                    down,
                                },
                                Instant::now(),
                                &mut send,
                            )?;
                        }
                    }
                }
                crate::input_handoff::Event::Session(command) => session_command(command)?,
                _ => {}
            }
        }
        if playback.stream() == 0 {
            if let Some(devices) = &mut self.devices {
                self.wait = self.poller.tick(
                    &mut self.pads,
                    devices,
                    ready
                        && (playback
                            .pad_focus
                            .load(std::sync::atomic::Ordering::Acquire)
                            || playback.displays().is_some_and(|d| {
                                (1..crate::display_stream::STREAMS)
                                    .filter_map(|s| d.get(s))
                                    .any(|c| {
                                        c.playback
                                            .pad_focus
                                            .load(std::sync::atomic::Ordering::Acquire)
                                    })
                            })),
                    Instant::now(),
                    &mut send,
                )?;
            }
        }
        Ok(())
    }
    fn release(
        &mut self,
        playback: &crate::playback::Playback,
        mut send: impl FnMut(&[u8]) -> Result<()>,
    ) {
        if let Some(devices) = &mut self.devices {
            let _ = self.pads.disconnect(devices, &mut send);
        }
        playback.controller_focus(false);
        playback.set_input_ready(false);
        playback.set_capture(false);
        let _ = self
            .engine
            .event(crate::desktop_input::Event::Release, Instant::now(), send);
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;
    use crate::desktop_input::{Event, Pointer};
    #[test]
    fn linux_screen_handoff_routes_first_click_and_ignores_late_old_focus_loss() {
        let ctx = crate::playback::Wake::default();
        let displays = Arc::new(crate::display_routes::Displays::default());
        let primary = crate::playback::Playback::new(ctx.clone());
        primary.attach_displays(&displays, 0);
        primary.set_input_geometry((1920, 1080));
        primary.activate_input();
        displays.open(1, &ctx).unwrap();
        let secondary = displays.get(1).unwrap().playback.clone();
        secondary.set_input_geometry((1280, 720));
        let mut input = Input::default();
        primary.push_input(Event::Focus(true));
        input.pump(&primary, true, |_| Ok(()), |_| Ok(())).unwrap();
        secondary.activate_input();
        secondary.push_input(Event::Focus(true));
        secondary.push_input(Event::Pointer(Pointer {
            x: 100.,
            y: 80.,
            relative: false,
            moved: true,
            viewport: (1280, 720),
            buttons: 1,
            wheel: (0, 0),
        }));
        primary.push_input(Event::Focus(false));
        let mut frames = Vec::new();
        input
            .pump(
                &primary,
                true,
                |b| {
                    frames.push(b.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        let motion = frames
            .iter()
            .position(|b| b[12] == 26)
            .expect("first click has target motion");
        let click = frames
            .iter()
            .position(|b| b[12] == 1)
            .expect("first click is sent");
        assert!(motion < click);
        assert_eq!(&frames[motion][..4], &2i32.to_be_bytes());
        primary.push_input(Event::Focus(false));
        secondary.push_input(Event::Key {
            usage: 4,
            mods: 0,
            down: true,
        });
        frames.clear();
        input
            .pump(
                &primary,
                true,
                |b| {
                    frames.push(b.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert!(
            frames
                .iter()
                .any(|b| b.as_slice() == control::header(0, 4, 0, 1).as_ref())
        );
        assert!(!frames.iter().any(|b| b[12] == 24));
    }
    #[test]
    fn linux_normal_input_uses_shared_key_pointer_and_release_frames() {
        let playback = crate::playback::Playback::new(crate::playback::Wake::default());
        playback.set_input_geometry((1920, 1080));
        let mut input = Input::default();
        let mut cursor = vec![0; 34];
        cursor[12] = 9;
        cursor[32..34].copy_from_slice(&256i16.to_be_bytes());
        input.cursor_frame(&cursor, &playback);
        assert!(playback.capture());
        playback.push_input(Event::Focus(true));
        playback.push_input(Event::Key {
            usage: 4,
            mods: 0,
            down: true,
        });
        playback.push_input(Event::Pointer(Pointer {
            x: 3.,
            y: -2.,
            relative: true,
            moved: true,
            viewport: (1280, 720),
            buttons: 1,
            wheel: (0, 0),
        }));
        let mut frames = Vec::new();
        input
            .pump(
                &playback,
                true,
                |bytes| {
                    frames.push(bytes.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(frames[0], control::header(0, 4, 0, 1));
        assert_eq!(frames[1], control::header(3, 1, 3, -2));
        assert_eq!(frames[2], control::header(1, 1, 1, 0));
        playback.push_input(Event::Focus(false));
        input
            .pump(
                &playback,
                true,
                |bytes| {
                    frames.push(bytes.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(frames.last().unwrap(), &control::header(24, 0, 0, 0));
        let before = frames.len();
        playback.push_input(Event::Key {
            usage: 4,
            mods: 0,
            down: true,
        });
        input
            .pump(
                &playback,
                true,
                |bytes| {
                    frames.push(bytes.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(
            frames.len(),
            before,
            "focus loss must gate subsequent input"
        );
        input.release(&playback, |bytes| {
            frames.push(bytes.to_vec());
            Ok(())
        });
        assert!(!playback.capture() && !playback.input_ready());
        assert_eq!(frames.last().unwrap(), &control::header(24, 0, 0, 0));
    }
    #[test]
    fn linux_input_overload_releases_host_instead_of_losing_button_edges() {
        let playback = crate::playback::Playback::new(crate::playback::Wake::default());
        let mut input = Input::default();
        for _ in 0..129 {
            playback.push_input(Event::Key {
                usage: 4,
                mods: 0,
                down: true,
            });
        }
        let mut frames = Vec::new();
        assert!(
            input
                .pump(
                    &playback,
                    true,
                    |bytes| {
                        frames.push(bytes.to_vec());
                        Ok(())
                    },
                    |_| Ok(())
                )
                .is_err()
        );
        assert_eq!(frames, vec![control::header(24, 0, 0, 0).to_vec()]);
    }
}

#[cfg(test)]
mod clipboard_tests {
    use super::*;
    #[test]
    fn linux_clipboard_text_precedes_paste_and_focus_loss_blocks_transfer() {
        let playback = crate::playback::Playback::new(crate::playback::Wake::default());
        playback
            .clipboard_allowed
            .store(true, std::sync::atomic::Ordering::Release);
        playback.push_input(crate::desktop_input::Event::Focus(true));
        playback.push_session(crate::session_controls::Command::Clipboard {
            text: "fixture á 🦀".into(),
            paste: true,
        });
        let mut input = Input::default();
        let mut frames = Vec::new();
        input
            .pump(
                &playback,
                true,
                |frame| {
                    frames.push(frame.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0][12], 17);
        assert_eq!(frames[1][12], 0);
        assert_eq!(frames[2][12], 0);
        assert_eq!(&frames[1][..4], &25i32.to_be_bytes());
        playback
            .clipboard_allowed
            .store(false, std::sync::atomic::Ordering::Release);
        playback.push_session(crate::session_controls::Command::Clipboard {
            text: "private-local".into(),
            paste: true,
        });
        input
            .pump(
                &playback,
                true,
                |_| panic!("unfocused clipboard"),
                |_| Ok(()),
            )
            .unwrap();
    }
}

#[cfg(test)]
mod native_drag_wire_tests {
    use super::*;
    use crate::{
        desktop_input::{Event, Pointer},
        input_handoff::{DragPhase, Event as Handoff},
    };
    #[test]
    fn linux_native_drag_retains_button_across_streams_and_orders_drop_before_next_click() {
        let ctx = crate::playback::Wake::default();
        let root = crate::playback::Playback::new(ctx.clone());
        let displays = std::sync::Arc::new(crate::display_routes::Displays::default());
        root.attach_displays(&displays, 0);
        *displays.primary.lock().unwrap() = std::sync::Arc::downgrade(&root);
        displays.open(1, &ctx).unwrap();
        let peer = displays.get(1).unwrap().playback.clone();
        root.set_input_geometry((1920, 1080));
        peer.set_input_geometry((1280, 720));
        root.activate_input();
        root.clipboard_allowed
            .store(true, std::sync::atomic::Ordering::Release);
        root.push_input(Event::Focus(true));
        let pointer = |x, y, buttons| Pointer {
            x,
            y,
            relative: false,
            moved: true,
            viewport: (640, 360),
            buttons,
            wheel: (0, 0),
        };
        root.push_routed(Handoff::DisplayDrag {
            stream: 0,
            pointer: pointer(100., 80., 1),
            phase: DragPhase::Begin,
        });
        root.push_routed(Handoff::DisplayDrag {
            stream: 1,
            pointer: pointer(320., 180., 1),
            phase: DragPhase::Motion,
        });
        root.push_routed(Handoff::DisplayDrag {
            stream: 1,
            pointer: pointer(350., 200., 0),
            phase: DragPhase::Drop,
        });
        let mut frames = Vec::new();
        let mut input = Input::default();
        input
            .pump(
                &root,
                true,
                |b| {
                    frames.push(b.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        let downs = frames
            .iter()
            .filter(|b| b.as_slice() == control::header(1, 1, 1, 0).as_ref())
            .count();
        let ups = frames
            .iter()
            .filter(|b| b.as_slice() == control::header(1, 1, 0, 0).as_ref())
            .count();
        assert_eq!((downs, ups), (1, 1));
        let cross = frames.iter().position(|b| b[12] == 26).unwrap();
        let up = frames
            .iter()
            .position(|b| b.as_slice() == control::header(1, 1, 0, 0).as_ref())
            .unwrap();
        assert!(cross < up);
        assert!(peer.input_active() && !root.input_active());
        assert!(
            !root
                .clipboard_allowed
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert!(
            peer.drag_activation
                .load(std::sync::atomic::Ordering::Acquire)
        );
        frames.clear();
        peer.push_input(Event::Focus(true));
        peer.push_input(Event::Pointer(pointer(360., 210., 1)));
        // A late source focus-loss must not release the peer's new click.
        root.push_input(Event::Focus(false));
        input
            .pump(
                &root,
                true,
                |b| {
                    frames.push(b.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(frames.iter().filter(|b| b[12] == 1).count(), 1);
        assert_eq!(
            frames.last().unwrap().as_slice(),
            control::header(1, 1, 1, 0).as_ref()
        );
        frames.clear();
        peer.push_input(Event::Pointer(pointer(360., 210., 0)));
        peer.push_input(Event::Focus(false));
        input
            .pump(
                &root,
                true,
                |b| {
                    frames.push(b.to_vec());
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
        assert!(
            frames
                .iter()
                .any(|b| b.as_slice() == control::header(1, 1, 0, 0).as_ref())
        );
    }
    #[test]
    fn linux_native_drag_cancel_and_closed_target_release_held_buttons() {
        for closed in [false, true] {
            let ctx = crate::playback::Wake::default();
            let root = crate::playback::Playback::new(ctx.clone());
            let displays = std::sync::Arc::new(crate::display_routes::Displays::default());
            root.attach_displays(&displays, 0);
            *displays.primary.lock().unwrap() = std::sync::Arc::downgrade(&root);
            displays.open(1, &ctx).unwrap();
            root.set_input_geometry((800, 600));
            root.activate_input();
            root.push_input(Event::Focus(true));
            let pointer = Pointer {
                x: 100.,
                y: 100.,
                relative: false,
                moved: true,
                viewport: (800, 600),
                buttons: 1,
                wheel: (0, 0),
            };
            root.push_routed(Handoff::DisplayDrag {
                stream: 0,
                pointer,
                phase: DragPhase::Begin,
            });
            root.push_routed(Handoff::DisplayDrag {
                stream: if closed { 2 } else { 0 },
                pointer,
                phase: if closed {
                    DragPhase::Drop
                } else {
                    DragPhase::Cancel
                },
            });
            let mut input = Input::default();
            let mut frames = Vec::new();
            input
                .pump(
                    &root,
                    true,
                    |b| {
                        frames.push(b.to_vec());
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
            assert!(
                frames
                    .iter()
                    .any(|b| b.as_slice() == control::header(1, 1, 0, 0).as_ref())
            );
            assert!(!root.input_active() && input.drag_origin.is_none());
        }
    }
}
