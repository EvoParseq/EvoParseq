//! Side channels share only the authenticated DTLS session with video.
#[cfg(any(windows, test))]
use crate::sound;
#[cfg(any(feature = "host-capture", test))]
use crate::{congestion::Controller, control::State, media::Worker, repair::Repair};
use crate::{
    control::{Panel, Stats},
    protocol::{newer, Channel, Header},
};
#[cfg(any(feature = "host-capture", test))]
use anyhow::ensure;
use anyhow::Result;
use dtls::conn::DTLSConn;
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

pub async fn send(conn: &DTLSConn, channel: Channel, sequence: u32, bytes: &[u8]) -> Result<()> {
    send_tagged(conn, channel, sequence, 0, bytes).await
}
const ENCODER_ISSUE: u32 = 0x45505112;
#[cfg(any(feature = "host-capture", test))]
pub async fn send_encoder_issue(conn: &DTLSConn, issue: crate::config::EncoderIssue) -> Result<()> {
    send_tagged(conn, Channel::Control, 0, ENCODER_ISSUE, &issue.packet()).await
}
// Only host -> client Control status uses this reserved frame field.
// Legacy and unknown tags never assert a selected probe.
#[cfg(any(feature = "host-capture", test))]
pub async fn send_status(conn: &DTLSConn, sequence: u32, report: &Stats) -> Result<()> {
    send_tagged(
        conn,
        Channel::Control,
        sequence,
        status_tag(report.host_probe, report.fixed_fps),
        &crate::control::status_bytes(report)?,
    )
    .await
}
#[cfg(any(feature = "host-capture", test))]
fn status_tag(probe: Option<bool>, fixed: Option<bool>) -> u32 {
    // Separate the extended tags from the legacy route and encoder error tags.
    match fixed {
        Some(enabled) => {
            0x45505120 | (u32::from(enabled) << 2) | probe.map_or(0, |v| 1 + u32::from(v))
        }
        None => probe.map_or(0, |v| 0x45505110 + u32::from(v)),
    }
}
fn status_flags(tag: u32) -> (Option<bool>, Option<bool>) {
    match tag {
        0x45505110 | 0x45505111 => (Some(tag == 0x45505111), None),
        0x45505120..=0x45505122 | 0x45505124..=0x45505126 => {
            ((tag & 3 != 0).then_some(tag & 3 == 2), Some(tag & 4 != 0))
        }
        _ => (None, None),
    }
}
#[test]
fn encoder_errors_require_a_tagged_control_packet() {
    use crate::config::EncoderIssue;
    let mut receiver = Receiver::default();
    let mut h = Header {
        channel: Channel::Control,
        keyframe: false,
        sequence: 0,
        frame: ENCODER_ISSUE,
        part: 0,
        parts: 1,
        timestamp_us: 0,
        generation: 0,
        budget_10ms: 0,
    };
    let packet = EncoderIssue::HdrDisplay.packet();
    let err = receiver.receive(h, &packet).unwrap_err();
    assert_eq!(
        err.downcast_ref::<EncoderIssue>(),
        Some(&EncoderIssue::HdrDisplay)
    );
    assert!(receiver.receive(h, &[2, 0]).is_err());
    h.channel = Channel::Cursor;
    assert!(receiver.receive(h, &packet).is_ok());
}
#[test]
fn route_metadata_preserves_unknown_legacy_and_future_tags() {
    for value in [None, Some(false), Some(true)] {
        for fixed in [None, Some(false), Some(true)] {
            assert_eq!(status_flags(status_tag(value, fixed)), (value, fixed));
        }
    }
    for tag in [0, u32::MAX, ENCODER_ISSUE, 0x45505123, 0x45505127] {
        assert_eq!(status_flags(tag), (None, None));
    }
}
async fn send_tagged(
    conn: &DTLSConn,
    channel: Channel,
    sequence: u32,
    frame: u32,
    bytes: &[u8],
) -> Result<()> {
    let mut packet = Vec::with_capacity(crate::protocol::HEADER + bytes.len());
    Header {
        channel,
        keyframe: false,
        sequence,
        frame,
        part: 0,
        parts: 1,
        timestamp_us: 0,
        generation: 0,
        budget_10ms: 0,
    }
    .encode(bytes, &mut packet)?;
    conn.write(&packet, Some(Duration::from_secs(2)))
        .await
        .inspect_err(|e| crate::diagnostics::transport_error("side_write", e))?;
    Ok(())
}
// Keep the same keyboard/mouse wait alive across pad changes. Alternate
// priority on ties so neither source can starve the other's release.
async fn next_input(
    panel: &Panel,
    state: std::pin::Pin<&mut impl std::future::Future<Output = crate::control::State>>,
    pad_first: bool,
) -> Option<crate::control::State> {
    if pad_first {
        tokio::select! {
            biased;
            _ = panel.pads_changed.notified() => None,
            value = state => Some(value),
        }
    } else {
        tokio::select! {
            biased;
            value = state => Some(value),
            _ = panel.pads_changed.notified() => None,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn pad_activity_preserves_heartbeat_and_releases() {
    let panel = Panel::default();
    let mut state = std::pin::pin!(panel.next());
    let mut last = tokio::time::Instant::now();
    let mut pad_first = true;
    let mut beats = 0;
    for _ in 0..150 {
        tokio::time::advance(Duration::from_millis(8)).await;
        panel.pads_changed.notify_one();
        if next_input(&panel, state.as_mut(), pad_first)
            .await
            .is_some()
        {
            assert!(last.elapsed() <= Duration::from_millis(168));
            last = tokio::time::Instant::now();
            beats += 1;
            state.set(panel.next());
            pad_first = true;
        } else {
            pad_first = false;
        }
    }
    assert!(beats >= 7);
    panel.change(|s| s.input = crate::control::ABSOLUTE);
    panel.pads_changed.notify_one();
    assert!(next_input(&panel, state.as_mut(), true).await.is_none());
    panel.pads_changed.notify_one();
    let active = next_input(&panel, state.as_mut(), false).await.unwrap();
    assert_eq!(active.input, crate::control::ABSOLUTE);
    state.set(panel.next());
    panel.change(|s| s.input = 0);
    assert!(next_input(&panel, state.as_mut(), true).await.is_none());
    assert_eq!(
        next_input(&panel, state.as_mut(), false)
            .await
            .unwrap()
            .input,
        0
    );
}

fn configuration_packet(
    value: crate::control::LiveVideo,
    sizes: [u32; 2],
) -> Result<([u8; 32], usize)> {
    let mut bytes = [0; 32];
    bytes[..24].copy_from_slice(&value.encode()?);
    if sizes == [0; 2] {
        return Ok((bytes, 24));
    }
    for (dst, size) in bytes[24..].chunks_exact_mut(4).zip(sizes) {
        dst.copy_from_slice(&size.to_be_bytes());
    }
    Ok((bytes, 32))
}
#[cfg(any(feature = "host-capture", test))]
fn decode_configuration(
    bytes: &[u8],
) -> Result<(crate::control::LiveVideo, [crate::control::LiveVideo; 2])> {
    ensure!(
        matches!(bytes.len(), 24 | 32),
        "Invalid display configuration length"
    );
    let primary = crate::control::LiveVideo::decode(&bytes[..24])?;
    let mut children = [primary; 2];
    for (child, word) in children.iter_mut().zip(bytes[24..].chunks_exact(4)) {
        *child = primary.companion(u32::from_be_bytes(word.try_into()?))?;
    }
    Ok((primary, children))
}
#[test]
fn independent_resolutions_are_validated_before_changing_workers() -> Result<()> {
    let panel = Panel::default();
    let primary = crate::control::LiveVideo {
        video: Default::default(),
        slice_rows: 0,
    };
    panel.configure_group(primary, [Some((1280, 720)), Some((2560, 1440))])?;
    let (main, sizes) = panel.video_group().unwrap();
    let (mut bytes, len) = configuration_packet(main, sizes)?;
    assert_eq!(len, 32);
    let (first, [second, third]) = decode_configuration(&bytes)?;
    assert_eq!(first, primary);
    assert_eq!((second.video.width, third.video.height), (1280, 1440));
    assert_eq!(third.video.fps, first.video.fps);
    assert!(panel
        .configure_group(primary, [None, Some((1279, 720))])
        .is_err());
    assert_eq!(panel.video_group(), Some((main, sizes)));
    bytes[31] |= 1;
    assert!(decode_configuration(&bytes).is_err());
    assert!(decode_configuration(&bytes[..28]).is_err());
    let (plain, n) = configuration_packet(main, [0; 2])?;
    assert_eq!(n, 24);
    assert_eq!(decode_configuration(&plain[..n])?, (main, [main; 2]));
    Ok(())
}

pub async fn controls(conn: &DTLSConn, panel: Option<Arc<Panel>>) -> Result<()> {
    let Some(panel) = panel else {
        return std::future::pending().await;
    };
    let mut seq = 0u32;
    let mut last_configuration = None;
    let mut pending = std::pin::pin!(panel.next());
    let mut pad_first = false;
    loop {
        let Some(state) = next_input(&panel, pending.as_mut(), pad_first).await else {
            pad_first = false;
            let pads = *panel.pads.lock().unwrap();
            let bytes = crate::gamepad::encode(pads);
            send(conn, Channel::Control, seq, &bytes).await?;
            seq = seq.wrapping_add(1);
            continue;
        };
        pending.set(panel.next());
        pad_first = true;
        let bytes = state.encode_cadence(panel.fixed_fps.load(Ordering::Acquire));
        send(conn, Channel::Control, seq, &bytes).await?;
        seq = seq.wrapping_add(1);
        let revision = panel.cursor_ack.load(Ordering::Acquire);
        if revision != 0 {
            let mut ack = *b"ECA10000";
            ack[4..].copy_from_slice(&revision.to_be_bytes());
            send(conn, Channel::Control, seq, &ack).await?;
            seq = seq.wrapping_add(1);
        }
        if let Some((wanted, mut sizes)) = panel.video_group() {
            let count = panel.active_display_count();
            sizes[count - 1..].fill(0);
            let (status, remote) = panel
                .stats
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| (s.video, s.companion_sizes))
                .unwrap_or_default();
            if remote.is_none() {
                sizes = [0; 2];
            }
            let acknowledged = status.is_some_and(|s| {
                s.requested == Some(wanted) && (s.applied.is_some() || s.rejected)
            }) && remote.is_none_or(|actual| {
                sizes[..count - 1].iter().enumerate().all(|(i, &size)| {
                    actual[i].0
                        == if size == 0 {
                            wanted.packed_size()
                        } else {
                            size
                        }
                })
            });
            if !acknowledged
                && last_configuration.is_none_or(|(last, at)| {
                    last != (wanted, sizes)
                        || std::time::Instant::elapsed(&at) >= Duration::from_millis(150)
                })
            {
                let (packet, len) = configuration_packet(wanted, sizes)?;
                send(conn, Channel::Control, seq, &packet[..len]).await?;
                seq = seq.wrapping_add(1);
                last_configuration = Some(((wanted, sizes), std::time::Instant::now()));
            }
        }
    }
}
#[cfg(any(feature = "host-capture", test))]
pub fn audio_wire_rate(audio: &crate::audio::Packet, datagram: u16) -> Result<u64> {
    audio.validate()?;
    ensure!(
        (576..=1100).contains(&datagram),
        "invalid audio datagram limit"
    );
    let samples = match audio.codec {
        crate::audio::Codec::Pcm => audio.bytes.len() / 4,
        crate::audio::Codec::Aac => crate::audio::AAC_SAMPLES,
    };
    let wire = audio.bytes.len()
        + audio
            .bytes
            .len()
            .div_ceil(usize::from(datagram) - crate::protocol::HEADER)
            * (crate::protocol::HEADER + 64);
    Ok((wire as u64)
        .saturating_mul(8)
        .saturating_mul(crate::audio::RATE)
        / (samples as u64).max(1))
}
#[cfg(any(feature = "host-capture", test))]
pub async fn send_audio(
    conn: &DTLSConn,
    audio: &crate::audio::Packet,
    datagram: u16,
    frame: u32,
    sequence: &mut u32,
    pacer: &mut crate::recovery::Pacer,
    start: std::time::Instant,
) -> Result<()> {
    audio.validate()?;
    if crate::clock::now_100ns()? / 10 > audio.timestamp_us.saturating_add(150_000) {
        return Ok(());
    }
    ensure!(
        (576..=1100).contains(&datagram),
        "invalid audio datagram limit"
    );
    let limit = usize::from(datagram) - crate::protocol::HEADER;
    let parts = audio.bytes.len().div_ceil(limit);
    ensure!(parts <= 16, "too many audio fragments");
    let mut packet = Vec::with_capacity(usize::from(datagram));
    for (part, bytes) in audio.bytes.chunks(limit).enumerate() {
        Header {
            channel: Channel::Audio,
            keyframe: false,
            sequence: *sequence,
            frame,
            part: part as u16,
            parts: parts as u16,
            timestamp_us: audio.timestamp_us,
            generation: audio.codec as u32,
            budget_10ms: 0,
        }
        .encode(bytes, &mut packet)?;
        let now = crate::clock::now_100ns()? / 10;
        let Some(left) =
            crate::deadline::remaining(now, audio.timestamp_us.saturating_add(150_000))
        else {
            return Ok(());
        };
        let deadline = std::time::Instant::now() + left;
        loop {
            let now = start.elapsed().as_micros() as u64;
            let at = pacer.schedule(now, packet.len() + 64)?;
            if at <= now {
                break;
            }
            let wake = start + Duration::from_micros(at);
            if wake >= deadline {
                return Ok(());
            }
            tokio::time::sleep_until(tokio::time::Instant::from_std(wake)).await;
            // Recheck/consume the reservation after waking, just like video.
        }
        let sent = crate::deadline::host_send(conn, &packet, deadline).await?;
        *sequence = sequence.wrapping_add(1);
        if !sent {
            return Ok(());
        }
    }
    Ok(())
}
#[derive(Default)]
#[cfg(any(feature = "host-capture", test))]
pub struct Host {
    pub(crate) requested_rate: Option<u32>,
    #[cfg(feature = "devices")]
    pads: Option<crate::devices::pads::Worker>,
    #[cfg(feature = "devices")]
    motors: crate::gamepad::Motors,
    #[cfg(feature = "devices")]
    motor_seen: bool,
    last_pad: Option<u32>,
    input_enabled: bool,
    absolute_drag: bool,
    pub(crate) load: crate::load::Latest,
    last: Option<u32>,
    cursor_feedback: crate::cursor::Feedback,
    cursor: crate::cursor::Poll,
    custom: Option<(u32, std::sync::Arc<crate::cursor_image::Image>, Vec<u8>)>,
    cursor_serial: u32,
    cursor_ack: u32,
    next_image: u64,
    #[cfg(windows)]
    standard_shape: Option<u8>,
    cursor_offset: usize,
    #[cfg(feature = "devices")]
    input: Option<crate::devices::InputWorker>,
    audio: Option<sound::Task>,
    audio_codec: crate::audio::Codec,
}
#[cfg(any(feature = "host-capture", test))]
pub(crate) async fn spectator_change(
    policy: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> bool {
    let Some(rx) = policy else {
        return std::future::pending().await;
    };
    if rx.changed().await.is_err() {
        *policy = None;
        return true;
    }
    *rx.borrow_and_update()
}
#[cfg(any(feature = "host-capture", test))]
impl Host {
    pub(crate) fn set_permission(&mut self, worker: &mut Worker, allowed: bool) {
        worker.permissions.input = allowed;
        self.cursor_feedback.invalidate();
        self.absolute_drag = false;
        self.input_enabled = false;
        #[cfg(feature = "devices")]
        {
            if let Some(input) = &self.input {
                input.send(State::default());
            }
            self.pads = None;
            self.motors = [0; 4];
        }
    }
    pub fn apply(
        &mut self,
        worker: &Worker,
        seq: u32,
        bytes: &[u8],
        tx: &tokio::sync::mpsc::Sender<crate::audio::Packet>,
    ) -> Result<()> {
        // Pad snapshots have independent freshness. Reordering cannot suppress
        // a keyboard release or a configuration change on the same channel.
        if bytes.starts_with(crate::gamepad::TAG) {
            if self.last_pad.is_none_or(|last| newer(seq, last))
                && self.input_enabled
                && worker.permissions.input
            {
                let Some(pads) = crate::gamepad::decode(bytes) else {
                    return Ok(());
                };
                self.last_pad = Some(seq);
                #[cfg(feature = "devices")]
                {
                    if self.pads.is_none() && pads != [None; 4] {
                        self.pads = crate::devices::pads::Worker::start();
                    }
                    if let Some(worker) = &self.pads {
                        worker.send(pads);
                    }
                }
                #[cfg(not(feature = "devices"))]
                let _ = pads;
            }
            return Ok(());
        }
        if self.last.is_some_and(|last| !newer(seq, last)) {
            return Ok(());
        }
        if bytes.len() == 8 && &bytes[..4] == b"ECA1" {
            self.cursor_ack = u32::from_be_bytes(bytes[4..].try_into()?);
            self.last = Some(seq);
            return Ok(());
        }
        if matches!(bytes.len(), 24 | 32) {
            let (request, children) = decode_configuration(bytes)?;
            for (other, child) in worker.extra.iter().zip(children) {
                other.configuration.request(child)?;
            }
            worker.configuration.request(request)?;
            self.requested_rate = Some(request.video.bitrate);
            self.last = Some(seq);
            return Ok(());
        }
        let s = State::decode(bytes)?.allowed(worker.permissions);
        let fixed = bytes[2] & 0x80 != 0;
        if worker.meters.fixed_fps.load(Ordering::Acquire) != fixed {
            worker.set_fixed_fps(fixed);
            log::info!(target:crate::diagnostics::TARGET,"fixed_fps={fixed}");
        }
        self.absolute_drag = s.input == crate::control::ABSOLUTE && s.buttons & 1 != 0;
        if self.input_enabled != (s.input != 0) {
            self.input_enabled = s.input != 0;
            self.last_pad = Some(seq);
            #[cfg(feature = "devices")]
            if !self.input_enabled {
                self.pads = None;
                self.motors = [0; 4];
            }
        }
        self.last = Some(seq);
        #[cfg(feature = "devices")]
        if s.input != 0 || self.input.is_some() {
            self.input
                .get_or_insert_with(|| crate::devices::InputWorker::spawn(worker.meters.clone()))
                .send(s);
        }
        let primary = if crate::control::display_count(s.display) > 1 {
            2
        } else {
            s.display
        };
        worker.meters.desired.store(primary, Ordering::Relaxed);
        worker
            .meters
            .requested_group
            .store(s.display, Ordering::Release);
        if self.audio_codec != s.codec {
            self.audio = None;
            self.audio_codec = s.codec;
        }
        if s.audio {
            self.audio
                .get_or_insert_with(|| sound::Task::capture(tx.clone(), s.codec));
        } else {
            self.audio = None;
        }
        Ok(())
    }
    pub fn cursor_pending(&self) -> bool {
        self.custom.as_ref().is_some_and(|(revision, _, bytes)| {
            *revision != self.cursor_ack && self.cursor_offset < bytes.len()
        })
    }
    pub fn cursor_packet(&self, datagram: u16, packet: &mut Vec<u8>) -> Result<usize> {
        ensure!(
            (576..=1100).contains(&datagram),
            "invalid cursor datagram limit"
        );
        let (revision, _, bytes) = self
            .custom
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no cursor image"))?;
        let limit = usize::from(datagram) - crate::protocol::HEADER;
        let end = (self.cursor_offset + limit).min(bytes.len());
        Header {
            channel: Channel::Cursor,
            keyframe: false,
            sequence: (self.cursor_offset / limit) as u32,
            frame: *revision,
            part: (self.cursor_offset / limit) as u16,
            parts: bytes.len().div_ceil(limit) as u16,
            timestamp_us: 0,
            generation: 0,
            budget_10ms: 0,
        }
        .encode(&bytes[self.cursor_offset..end], packet)?;
        Ok(end)
    }
    pub fn cursor_sent(&mut self, offset: usize) {
        self.cursor_offset = offset;
    }
    pub fn report(
        &mut self,
        now: u64,
        worker: &Worker,
        c: &Controller,
        r: &Repair,
    ) -> Option<(u32, Stats)> {
        self.last?;
        let (source, multiple) = pointer_source(&worker.meters);
        let bounds = *source.output.lock().unwrap();
        #[cfg(all(feature = "devices", windows))]
        let native = bounds.and_then(|bounds| {
            source
                .driver_pointer
                .lock()
                .unwrap()
                .as_mut()?
                .sample(bounds)
        });
        #[cfg(not(all(feature = "devices", windows)))]
        let native: Option<(
            crate::cursor::Sample,
            Option<Arc<crate::cursor_image::Image>>,
        )> = None;
        let driver_hidden = native.as_ref().is_some_and(|(s, _)| s.code == Some(0));
        let native = visible_pointer(native, multiple, || {
            self.cursor.read(now, crate::cursor::sample)
        });
        let cursor = native
            .as_ref()
            .map(|(s, _)| *s)
            .unwrap_or_else(|| self.cursor.read(now, crate::cursor::sample));
        let composition = if native.is_some() {
            2
        } else {
            drag_composition(
                self.absolute_drag && multiple && driver_hidden,
                cursor,
                bounds,
                source.cursor_composition.load(Ordering::Acquire),
            )
        };
        #[cfg(windows)]
        let standard = native
            .is_none()
            .then_some(cursor.shape)
            .flatten()
            .filter(|_| cursor.code != Some(0));
        #[cfg(windows)]
        let changed = self.standard_shape != standard;
        #[cfg(not(windows))]
        let changed = false;
        if changed || now >= self.next_image {
            self.next_image = now.saturating_add(50_000);
            #[cfg(windows)]
            let image = if let Some((_, image)) = native {
                image
            } else if standard.is_some() && !changed {
                self.custom.as_ref().map(|(_, image, _)| image.clone())
            } else if cursor.code != Some(0) {
                crate::cursor_image::platform::capture()
                    .ok()
                    .map(std::sync::Arc::new)
            } else {
                None
            };
            #[cfg(windows)]
            {
                self.standard_shape = standard;
            }
            #[cfg(not(windows))]
            let image = None;
            if self.custom.as_ref().map(|(_, image, _)| image) != image.as_ref() {
                self.cursor_serial = self.cursor_serial.wrapping_add(1).max(1);
                self.custom = image.and_then(|image| {
                    image
                        .encode()
                        .ok()
                        .map(|bytes| (self.cursor_serial, image, bytes))
                });
                self.cursor_offset = 0;
                self.cursor_feedback.invalidate();
            }
        }
        #[cfg(feature = "devices")]
        let motors = if worker.permissions.input && self.input_enabled {
            if let Some(pads) = &self.pads {
                let current = *pads.motors.lock().unwrap();
                if current != self.motors {
                    self.motors = current;
                    self.cursor_feedback.invalidate();
                }
            }
            self.pads.as_ref().map(|_| self.motors)
        } else {
            None
        };
        #[cfg(not(feature = "devices"))]
        let motors = None;
        let seq = self.cursor_feedback.report(now, cursor, composition)?;
        #[cfg(feature = "devices")]
        if !self.motor_seen && motors.is_some_and(|levels| levels != [0; 4]) {
            self.motor_seen = true;
            log::info!(target:crate::diagnostics::TARGET,"controller_feedback=host_requested");
        }
        if self
            .custom
            .as_ref()
            .is_some_and(|(_, _, bytes)| self.cursor_offset >= bytes.len())
        {
            self.cursor_offset = 0;
        }
        let sample = |n: u32| (n > 0).then_some(u64::from(n));
        let p = worker.permissions;
        #[cfg(feature = "devices")]
        let input = self.input.as_ref().map_or(0, |i| i.mode());
        #[cfg(not(feature = "devices"))]
        let input = 0;
        #[cfg(feature = "devices")]
        let input_health = self.input.as_ref().map(|i| i.health());
        #[cfg(not(feature = "devices"))]
        let input_health = None;
        let load = self.load.take();
        if let Some(sample) = load {
            log::info!(target:crate::diagnostics::TARGET,"host_process_load cpu_tenths_pct={:?} gpu_peak_tenths_pct={:?} engines_3d_compute_copy_decode_encode_processing_other_tenths_pct={:?}",sample.cpu,sample.gpu(),sample.engines);
        }
        Some((
            seq,
            Stats {
                fixed_fps: Some(worker.meters.fixed_fps.load(Ordering::Acquire)),
                pad_protocol: cfg!(feature = "devices")
                    .then_some(worker.permissions.input && self.input_enabled),
                motors,
                host_probe: worker.host_probe,
                hidden_during_drag: false,
                load,
                capture_health: Some(worker.meters.capture_progress.snapshot()),
                audio_codec: self
                    .audio
                    .as_ref()
                    .filter(|a| a.live.load(Ordering::Relaxed))
                    .map(|_| self.audio_codec),
                video: Some(worker.configuration.status()),
                companion_sizes: (!worker.extra.is_empty()).then(|| {
                    std::array::from_fn(|i| {
                        worker
                            .extra
                            .get(i)
                            .map(|child| child.configuration.status().into())
                            .unwrap_or_default()
                    })
                }),
                encoder: *worker.meters.active_gpu.lock().unwrap(),
                input_health,
                cursor_embedded: match composition {
                    1 => Some(true),
                    2 => Some(false),
                    _ => None,
                },
                cursor_position: crate::cursor::normalized(cursor.position, bounds),
                cursor: cursor.code,
                cursor_shape: cursor.shape,
                cursor_revision: self.custom.as_ref().map(|(revision, _, _)| *revision),
                input,
                display: worker.meters.active.load(Ordering::Relaxed),
                audio: self
                    .audio
                    .as_ref()
                    .is_some_and(|a| a.live.load(Ordering::Relaxed)),
                permissions: [p.input, p.audio, p.display],
                capture_us: sample(worker.meters.capture.load(Ordering::Relaxed)),
                encode_us: sample(worker.meters.encode.load(Ordering::Relaxed)),
                rtt_us: c.rtt_us(),
                jitter_us: c.jitter_us(),
                bitrate: c.bitrate(),
                parity: r.parity,
                retries: r.retries,
            },
        ))
    }
}
#[derive(Default)]
pub struct Receiver {
    pub panel: Option<Arc<Panel>>,
    #[cfg(windows)]
    playback: Option<sound::Playback>,
    last: Option<u32>,
    motor_seen: bool,
    last_sample: Option<std::time::Instant>,
    repair_path: Option<(std::time::Instant, u64, u64)>,
    audio_seq: Option<u32>,
    audio_assembly: crate::audio::Assembly,
    cursor_assembly: crate::cursor_image::Receiver,
    started: Option<std::time::Instant>,
}
impl Receiver {
    pub(crate) fn repair_path(&self) -> Option<(u64, u64)> {
        let (at, rtt, jitter) = self.repair_path?;
        (at.elapsed() < Duration::from_secs(2)).then_some((rtt, jitter))
    }
    pub fn receive(&mut self, h: Header, payload: &[u8]) -> Result<()> {
        if h.channel == Channel::Control && h.frame == ENCODER_ISSUE {
            let issue = crate::config::EncoderIssue::parse(payload)?;
            log::warn!(target:crate::diagnostics::TARGET,"remote_encoder_issue={issue:?}");
            return Err(issue.into());
        }
        let Some(panel) = &self.panel else {
            return Ok(());
        };
        match h.channel {
            Channel::Cursor => {
                let now = self
                    .started
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    .as_micros() as u64;
                if let Some(image) = self.cursor_assembly.push(h, payload, now)? {
                    *panel.cursor_image.lock().unwrap() = Some((h.frame, image));
                    panel.cursor_ack.store(h.frame, Ordering::Release);
                }
            }
            Channel::Control => {
                if self.last.is_none_or(|seq| newer(h.sequence, seq)) {
                    let mut report: Stats = serde_json::from_slice(payload)?;
                    (report.host_probe, report.fixed_fps) = status_flags(h.frame);
                    if report.cursor == Some(0) {
                        let state = panel.state();
                        report.hidden_during_drag =
                            state.input == crate::control::ABSOLUTE && state.buttons & 1 != 0;
                    }
                    if !self.motor_seen && report.motors.is_some_and(|levels| levels != [0; 4]) {
                        self.motor_seen = true;
                        log::info!(target:crate::diagnostics::TARGET,"controller_feedback=client_received");
                    }
                    *panel.pad_status.lock().unwrap() =
                        crate::gamepad::Status::from_report(&report, std::time::Instant::now());
                    if let Some(load) = report.load {
                        panel.host_load.publish(crate::load::Sample {
                            at: std::time::Instant::now(),
                            interval: Duration::ZERO,
                            load,
                        });
                    }
                    if self.last.is_none() {
                        if let Some(path) = *panel.ice.lock().unwrap() {
                            log::info!(target:crate::diagnostics::TARGET,"ice_confirmed_method={} client_predicted={} host_predicted={:?}",path.method(report.host_probe),path.predicted,report.host_probe);
                        }
                    }
                    self.last = Some(h.sequence);
                    self.repair_path = report
                        .rtt_us
                        .zip(report.jitter_us)
                        .map(|(r, j)| (std::time::Instant::now(), r, j));
                    #[cfg(windows)]
                    if !report.audio || !panel.state().audio {
                        self.playback = None;
                    }
                    if log::log_enabled!(target:crate::diagnostics::TARGET,log::Level::Info)
                        && self
                            .last_sample
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                    {
                        self.last_sample = Some(std::time::Instant::now());
                        if let Some(video) = report.video {
                            let mode = |v: crate::control::LiveVideo| {
                                (
                                    v.video.width,
                                    v.video.height,
                                    v.video.fps,
                                    v.video.hdr,
                                    v.video.is_10bit(),
                                )
                            };
                            log::info!(target:crate::diagnostics::TARGET,"host_mode fields=width,height,fps,hdr,ten_bit requested={:?} applied={:?} pending={} rejected={}",video.requested.map(mode),video.applied.map(mode),video.pending,video.rejected);
                        }
                        log::info!(target:crate::diagnostics::TARGET,"host_stats bitrate={} capture_us={:?} encode_us={:?} rtt_us={:?} jitter_us={:?} retries={} parity={} input={} audio={} display={} requested_input={} input_allowed={} input_failures={:?} input_recoveries={:?} capture_health={:?} cursor={:?} cursor_shape={:?} cursor_embedded={:?} host_selected_predicted={:?}",report.bitrate,report.capture_us,report.encode_us,report.rtt_us,report.jitter_us,report.retries,report.parity,report.input,report.audio,report.display,panel.state().input,report.permissions[0],report.input_health.map(|h|h.failures),report.input_health.map(|h|h.recoveries),report.capture_health,report.cursor,report.cursor_shape,report.cursor_embedded,report.host_probe);
                    }
                    #[cfg(windows)]
                    panel.playback.store(
                        self.playback
                            .as_ref()
                            .is_some_and(|p| p.task.live.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    if !report.permissions[2] && panel.multiple_displays.load(Ordering::Acquire) {
                        panel.negotiate_displays(false);
                    }
                    panel.publish_report(report);
                }
            }
            Channel::Audio => {
                let now = self
                    .started
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    .as_micros() as u64;
                if let Some(packet) = self.audio_assembly.push(h, payload, now)? {
                    if panel.state().audio
                        && panel.state().codec == packet.codec
                        && self.audio_seq.is_none_or(|seq| newer(h.frame, seq))
                    {
                        self.audio_seq = Some(h.frame);
                        panel
                            .audio_received_bytes
                            .fetch_add(packet.bytes.len() as u64, Ordering::Relaxed);
                        #[cfg(target_os = "linux")]
                        if let Some(submit) = panel.audio_sink.get() {
                            submit(packet);
                        }
                        #[cfg(windows)]
                        self.playback
                            .get_or_insert_with(|| sound::Playback::open(panel.clone()))
                            .submit(packet);
                    }
                }
            }
            _ => anyhow::bail!("unexpected service channel"),
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_path_samples_do_not_shorten_video_recovery() {
        let mut r = Receiver::default();
        assert_eq!(r.repair_path(), None);
        let now = std::time::Instant::now();
        r.repair_path = Some((now, 5000, 1000));
        assert_eq!(r.repair_path(), Some((5000, 1000)));
        r.repair_path = Some((now - Duration::from_secs(3), 5000, 1000));
        assert_eq!(r.repair_path(), None);
    }
    #[test]
    fn drag_context_expires_only_on_newer_feedback() {
        use crate::control::{ABSOLUTE, RELATIVE};
        let panel = Arc::new(Panel::default());
        let mut receiver = Receiver {
            panel: Some(panel.clone()),
            ..Default::default()
        };
        let mut send = |sequence, cursor| {
            let header = Header {
                channel: Channel::Control,
                keyframe: false,
                sequence,
                frame: 0,
                part: 0,
                parts: 1,
                timestamp_us: 0,
                generation: 0,
                budget_10ms: 0,
            };
            let report = Stats {
                cursor: Some(cursor),
                permissions: [true, false, false],
                ..Default::default()
            };
            receiver
                .receive(header, &serde_json::to_vec(&report).unwrap())
                .unwrap();
            let guard = panel.stats.lock().unwrap();
            let stats = guard.as_ref().unwrap();
            (stats.cursor, stats.hidden_during_drag)
        };
        panel.change(|s| {
            s.input = ABSOLUTE;
            s.buttons = 1;
        });
        assert_eq!(send(2, 0), (Some(0), true));
        panel.change(|s| s.buttons = 0);
        assert_eq!(send(1, 1), (Some(0), true));
        assert_eq!(send(3, 0), (Some(0), false));
        panel.change(|s| s.buttons = 1);
        assert_eq!(send(4, 15), (Some(15), false));
        panel.change(|s| s.input = RELATIVE);
        assert_eq!(send(5, 0), (Some(0), false));
    }
    #[test]
    fn asynchronous_cursor_reports_are_fresh_without_another_input_command() {
        let panel = Arc::new(Panel::default());
        let mut receiver = Receiver {
            panel: Some(panel.clone()),
            ..Default::default()
        };
        let mut feedback = crate::cursor::Feedback::default();
        let cursor = crate::cursor::Sample::new(true, Some(1));
        let header = |sequence| Header {
            channel: Channel::Control,
            keyframe: false,
            sequence,
            frame: 0,
            part: 0,
            parts: 1,
            timestamp_us: 0,
            generation: 0,
            budget_10ms: 0,
        };
        for (now, composition, embedded) in [(0, 1, true), (50_000, 2, false)] {
            let seq = feedback.report(now, cursor, composition).unwrap();
            let report = Stats {
                pad_protocol: Some(true),
                motors: Some([47; 4]),
                rtt_us: Some(5000),
                jitter_us: Some(900),
                permissions: [true, false, false],
                cursor_embedded: Some(embedded),
                cursor: Some(1),
                ..Default::default()
            };
            receiver
                .receive(header(seq), &serde_json::to_vec(&report).unwrap())
                .unwrap();
            assert_eq!(
                panel
                    .pad_status
                    .lock()
                    .unwrap()
                    .unwrap()
                    .feedback(std::time::Instant::now()),
                [47; 4]
            );
            assert_eq!(
                panel
                    .stats
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .cursor_embedded,
                Some(embedded)
            );
        }
        let stale = Stats {
            cursor_embedded: Some(true),
            ..Default::default()
        };
        receiver
            .receive(header(0), &serde_json::to_vec(&stale).unwrap())
            .unwrap();
        assert_eq!(receiver.repair_path(), Some((5000, 900)));
        assert_eq!(
            panel
                .stats
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .cursor_embedded,
            Some(false)
        );
    }
    #[test]
    fn cursor_fragments_use_negotiated_mtu_pacing_state_and_acknowledgement() {
        let image = crate::cursor_image::Image {
            width: 64,
            height: 64,
            hotspot: (31, 17),
            color: vec![127; 64 * 64 * 4],
            mask: vec![0; 64 * 8],
        };
        let bytes = image.encode().unwrap();
        let mut host = Host {
            custom: Some((7, std::sync::Arc::new(image.clone()), bytes)),
            ..Default::default()
        };
        let panel = Arc::new(Panel::default());
        let mut receiver = Receiver {
            panel: Some(panel.clone()),
            ..Default::default()
        };
        let mut packets = Vec::new();
        while host.cursor_pending() {
            let mut packet = Vec::new();
            let offset = host.cursor_packet(576, &mut packet).unwrap();
            assert!(packet.len() <= 576);
            assert!(
                host.cursor_pending(),
                "building a packet must not advance the sender"
            );
            host.cursor_sent(offset);
            packets.push(packet);
        }
        for packet in packets.iter().rev() {
            let (header, payload) = Header::decode(packet).unwrap();
            receiver.receive(header, payload).unwrap();
        }
        assert_eq!(*panel.cursor_image.lock().unwrap(), Some((7, image)));
        assert_eq!(panel.cursor_ack.load(Ordering::Acquire), 7);
        let worker = Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let mut ack = *b"ECA10000";
        ack[4..].copy_from_slice(&7u32.to_be_bytes());
        host.apply(&worker, 12, &ack, &tx).unwrap();
        host.cursor_offset = 0;
        assert!(!host.cursor_pending());
        ack[4..].copy_from_slice(&1u32.to_be_bytes());
        host.apply(&worker, 11, &ack, &tx).unwrap();
        assert!(
            !host.cursor_pending(),
            "stale acknowledgements must not resurrect a completed cursor"
        );
        assert!(Host::default().cursor_packet(576, &mut Vec::new()).is_err());
    }
    struct NoFrames;
    impl crate::media::Source for NoFrames {
        fn poll(&mut self) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn request_keyframe(&self) -> Result<()> {
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            Ok(())
        }
    }
    #[test]
    fn fixed_cadence_is_negotiated_and_survives_reordering() -> Result<()> {
        let panel = Panel::default();
        panel.set_fixed_fps(true);
        assert!(!panel.fixed_fps.load(Ordering::Acquire));
        *panel.stats.lock().unwrap() = Some(Stats {
            fixed_fps: Some(false),
            ..Default::default()
        });
        panel.set_fixed_fps(true);
        assert!(panel.fixed_fps.load(Ordering::Acquire));
        let mut host = Host::default();
        let worker = Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let state = State::default();
        let bytes = state.encode_cadence(true);
        assert_eq!(State::decode(&bytes)?, state);
        host.apply(&worker, 2, &bytes, &tx)?;
        host.apply(&worker, 1, &state.encode(), &tx)?;
        assert!(worker.meters.fixed_fps.load(Ordering::Acquire));
        host.apply(&worker, 3, &state.encode(), &tx)?;
        assert!(!worker.meters.fixed_fps.load(Ordering::Acquire));
        Ok(())
    }
    #[test]
    fn group_updates_preserve_other_outputs_and_reject_malformed_sizes() -> Result<()> {
        let mut host = Host::default();
        let open = || Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let mut worker = open();
        worker.extra.extend([open(), open()]);
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let first = crate::control::LiveVideo {
            video: Default::default(),
            slice_rows: 0,
        };
        let size = (1280 << 16) | 720;
        let (mut packet, _) = configuration_packet(first, [size, 0])?;
        host.apply(&worker, 1, &packet, &tx)?;
        assert_eq!(worker.configuration.status().requested, Some(first));
        let status = worker.extra[0].configuration.status();
        let ack = crate::control::CompanionMode::from(status);
        assert_eq!(ack.0, size);
        assert!(ack.2);
        assert_eq!(
            worker.extra[1].configuration.status().requested,
            Some(first)
        );
        packet[31] = 1;
        assert!(host.apply(&worker, 2, &packet, &tx).is_err());
        assert_eq!(worker.extra[0].configuration.status(), status);
        host.apply(&worker, 3, &first.encode()?, &tx)?;
        assert_eq!(
            worker.extra[0].configuration.status().requested,
            Some(first)
        );
        Ok(())
    }
    #[test]
    fn only_a_fresh_configuration_updates_the_requested_rate() -> Result<()> {
        let mut host = Host::default();
        let worker = Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let mut request = crate::control::LiveVideo {
            video: Default::default(),
            slice_rows: 0,
        };
        request.video.bitrate = 3_500_000;
        host.apply(&worker, 8, &request.encode()?, &tx)?;
        request.video.bitrate = 50_000_000;
        host.apply(&worker, 7, &request.encode()?, &tx)?;
        assert_eq!(host.requested_rate, Some(3_500_000));
        host.apply(&worker, 9, &request.encode()?, &tx)?;
        assert_eq!(host.requested_rate, Some(50_000_000));
        Ok(())
    }
    #[test]
    fn controller_reports_require_permission_and_track_independent_sequences() {
        let mut host = Host {
            last: Some(10),
            ..Default::default()
        };
        let mut worker = Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let bytes = crate::gamepad::encode([None; 4]);
        host.apply(&worker, 20, &bytes, &tx).unwrap();
        assert_eq!(host.last_pad, None);
        worker.permissions.input = true;
        host.apply(&worker, 20, &bytes, &tx).unwrap();
        assert_eq!(host.last_pad, None);
        host.input_enabled = true;
        host.apply(&worker, 20, &bytes, &tx).unwrap();
        host.apply(&worker, 22, &bytes[..8], &tx).unwrap();
        host.apply(&worker, 19, &bytes, &tx).unwrap();
        assert_eq!(host.last_pad, Some(20));
        assert_eq!(host.last, Some(10));
        host.apply(&worker, 21, &State::default().encode(), &tx)
            .unwrap();
        assert!(!host.input_enabled);
    }
    #[test]
    fn spectator_revocation_blocks_all_controls_even_for_legacy_clients() {
        let mut host = Host {
            input_enabled: true,
            absolute_drag: true,
            ..Default::default()
        };
        let mut worker = Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let (tx, _) = tokio::sync::mpsc::channel(1);
        host.set_permission(&mut worker, false);
        assert!(!host.absolute_drag && !host.input_enabled);
        let state = State {
            input: crate::control::RELATIVE,
            buttons: 1,
            ..Default::default()
        };
        host.apply(&worker, 1, &state.encode(), &tx).unwrap();
        host.apply(&worker, 2, &crate::gamepad::encode([None; 4]), &tx)
            .unwrap();
        assert!(!host.input_enabled && host.last_pad.is_none());
        let c = Controller::new(1_000_000, 0).unwrap();
        assert!(
            !host
                .report(1, &worker, &c, &Repair::default())
                .unwrap()
                .1
                .permissions[0]
        );
        host.set_permission(&mut worker, true);
        assert!(
            host.report(2, &worker, &c, &Repair::default())
                .unwrap()
                .1
                .permissions[0]
        );
    }
    #[tokio::test]
    async fn policy_closure_fails_closed() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let mut policy = Some(rx);
        tx.send(true).unwrap();
        assert!(spectator_change(&mut policy).await);
        tx.send(false).unwrap();
        assert!(!spectator_change(&mut policy).await);
        drop(tx);
        assert!(spectator_change(&mut policy).await);
        assert!(policy.is_none());
    }
    #[test]
    fn denied_controls_do_not_open_devices_or_override_newer_state() {
        let mut host = Host::default();
        let worker = Worker::spawn(|| -> Result<NoFrames> { anyhow::bail!("synthetic") });
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let c = Controller::new(1_000_000, 0).unwrap();
        let r = Repair::default();
        assert!(host.report(0, &worker, &c, &r).is_none());
        let s = State {
            display: 2,
            input: crate::control::RELATIVE,
            audio: true,
            ..Default::default()
        };
        host.apply(&worker, 12, &s.encode(), &tx).unwrap();
        host.apply(&worker, 11, &[], &tx).unwrap();
        worker.meters.capture_progress.waiting();
        worker.meters.capture_progress.timeout();
        let load = crate::load::Load {
            cpu: Some(23),
            engines: [Some(320); 7],
        };
        host.load.publish(crate::load::Sample {
            at: std::time::Instant::now(),
            interval: Duration::from_secs(1),
            load,
        });
        let (seq, report) = host.report(0, &worker, &c, &r).unwrap();
        assert_eq!(report.load, Some(load));
        assert!(host.load.take().is_none());
        assert_eq!(
            report.capture_health,
            Some(crate::control::CaptureHealth {
                stage: crate::control::CaptureStage::WaitingDesktop,
                timeouts: 1
            })
        );
        assert_eq!(host.last, Some(12)); // Stale command 11 cannot replace accepted input.
        assert_eq!(seq, 0); // Host reports have their own monotonic serial.
        assert_eq!(report.permissions, [false; 3]);
        assert!(!report.audio);
        assert_eq!(report.input, 0);
        assert_eq!(worker.meters.desired.load(Ordering::Relaxed), 0);
        assert!(host.report(1, &worker, &c, &r).is_none());
        let panel = Arc::new(Panel::default());
        let mut receiver = Receiver {
            panel: Some(panel.clone()),
            ..Default::default()
        };
        let h = Header {
            channel: Channel::Control,
            keyframe: false,
            sequence: seq,
            frame: 0,
            part: 0,
            parts: 1,
            timestamp_us: 0,
            generation: 0,
            budget_10ms: 0,
        };
        let payload = crate::control::status_bytes(&report).unwrap();
        assert!(payload.len() <= 544);
        panel.negotiate_displays(true);
        panel.change(|s| s.display = 5);
        receiver.receive(h, &payload).unwrap();
        assert_eq!(panel.state().display, 2);
        assert!(!panel.multiple_displays.load(Ordering::Acquire));
        assert_eq!(
            panel.host_load.get(std::time::Instant::now()).unwrap().load,
            load
        );
        assert_eq!(
            panel.stats.lock().unwrap().as_ref().unwrap().capture_health,
            report.capture_health
        );
        receiver.receive(h, &[]).unwrap();
        assert_eq!(
            panel.stats.lock().unwrap().as_ref().unwrap().bitrate,
            1_000_000
        );
        assert!(receiver
            .receive(
                Header {
                    channel: Channel::Audio,
                    ..h
                },
                &[0]
            )
            .is_err());
    }
}

// Snapshot the owner before locking its pointer channel. A removed output
// must not keep supplying hidden/embedded status to a surviving window.
#[cfg(any(feature = "host-capture", test))]
fn pointer_source(root: &Arc<crate::media::Meters>) -> (Arc<crate::media::Meters>, bool) {
    let peers = root.companions.lock().unwrap();
    let index = usize::from(root.pointer_output.load(Ordering::Acquire));
    let source = index
        .checked_sub(1)
        .and_then(|i| peers.get(i))
        .unwrap_or(root);
    (source.clone(), !peers.is_empty())
}
#[cfg(any(feature = "host-capture", test))]
fn visible_pointer<T>(
    native: Option<(crate::cursor::Sample, T)>,
    multiple: bool,
    system: impl FnOnce() -> crate::cursor::Sample,
) -> Option<(crate::cursor::Sample, T)> {
    // A monitor can report hidden during handoff while the global cursor is visible.
    if multiple
        && native.as_ref().is_some_and(|(s, _)| s.code == Some(0))
        && system().code.is_some_and(|code| code != 0)
    {
        return None;
    }
    native
}
#[test]
fn pointer_follows_the_selected_display_and_its_composition() {
    use crate::{cursor::Sample, media::Meters};
    let root = Arc::new(Meters::default());
    let second = Arc::new(Meters::default());
    let third = Arc::new(Meters::default());
    second.set_cursor_composition(1);
    third.set_cursor_composition(2);
    root.companions
        .lock()
        .unwrap()
        .extend([second.clone(), third.clone()]);
    assert!(Arc::ptr_eq(&pointer_source(&root).0, &root));
    for (index, expected) in [(1, &second), (2, &third)] {
        root.pointer_output.store(index, Ordering::Release);
        let (source, multi) = pointer_source(&root);
        assert!(multi && Arc::ptr_eq(&source, expected));
        assert_eq!(source.cursor_composition.load(Ordering::Acquire), index);
    }
    root.companions.lock().unwrap().clear();
    let (source, multi) = pointer_source(&root);
    assert!(!multi && Arc::ptr_eq(&source, &root));
    let hidden = Some((Sample::new(false, None), 0));
    let visible = Sample::new(true, Some(1));
    assert_eq!(visible_pointer(hidden, true, || visible), None);
    assert_eq!(visible_pointer(hidden, false, || panic!()), hidden);
    assert_eq!(
        visible_pointer(hidden, true, || Sample::new(false, None)),
        hidden
    );
    assert_eq!(visible_pointer(hidden, true, Sample::default), hidden);
    assert_eq!(
        visible_pointer(Some((visible, 42)), true, || panic!()),
        Some((visible, 42))
    );
}

// A VDD can withdraw its cursor plane while Windows still shows the
// pointer over that output during a window move. Prefer the host cursor
// only for that drag, never on a handoff to an adjacent output.
#[cfg(any(feature = "host-capture", test))]
fn drag_composition(
    drag_without_plane: bool,
    cursor: crate::cursor::Sample,
    bounds: Option<[i32; 4]>,
    fallback: u8,
) -> u8 {
    if drag_without_plane
        && cursor.code.is_some_and(|n| n != 0)
        && crate::cursor::normalized(cursor.position, bounds).is_some()
    {
        1
    } else {
        fallback
    }
}
#[test]
fn dragged_window_only_suppresses_duplicate_on_owning_output() {
    use crate::cursor::Sample;
    let bounds = Some([-1920, 0, 0, 1080]);
    let cursor = Sample {
        position: Some((-1, 100)),
        ..Sample::new(true, Some(1))
    };
    assert_eq!(drag_composition(true, cursor, bounds, 2), 1);
    assert_eq!(drag_composition(false, cursor, bounds, 2), 2);
    assert_eq!(drag_composition(true, cursor, None, 0), 0);
    assert_eq!(
        drag_composition(
            true,
            Sample {
                position: Some((0, 100)),
                ..cursor
            },
            bounds,
            2
        ),
        2
    );
    assert_eq!(
        drag_composition(
            true,
            Sample {
                code: Some(0),
                ..cursor
            },
            bounds,
            2
        ),
        2
    );
    assert_eq!(
        drag_composition(
            true,
            Sample {
                position: None,
                ..cursor
            },
            bounds,
            2
        ),
        2
    );
}
