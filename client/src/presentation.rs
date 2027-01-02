//! Canonical product copy/layout. Adapters never invent capability or metrics.
pub const SESSION_METRICS: &str = "Decode N/A | Encode N/A | RTT N/A";
pub const STATS: &str = "Network N/A\nVideo N/A\nAudio N/A";
pub const ZERO_COPY_UNAVAILABLE:&str="Zero copy is unavailable for this decoder, video format or display. Turn off Zero copy in Settings and reconnect.";
#[test]
fn direct_failures_explain_how_to_reconnect() {
    for stage in [
        "video-zero-copy-unavailable",
        "video-direct-manager",
        "video-direct-attributes",
        "video-direct-allocate",
        "video-zero-copy-process",
    ] {
        assert_eq!(video_error(stage), ZERO_COPY_UNAVAILABLE);
    }
}
pub fn video_error(stage: &str) -> String {
    match stage {
        "video-zero-copy-unavailable"
        | "video-direct-manager"
        | "video-direct-attributes"
        | "video-direct-allocate"
        | "video-zero-copy-process" => ZERO_COPY_UNAVAILABLE.into(),
        "video-selected-gpu-unavailable-select-automatic-in-settings" => {
            "Selected decoder GPU is unavailable. Choose Automatic or another GPU in Settings."
                .into()
        }
        "video-output-ayuv-unavailable" | "video-output-set-ayuv" => {
            "The client decoder could not provide 4:4:4 video. Turn off full chroma in Settings."
                .into()
        }
        "video-output-p010-unavailable" | "video-output-set-p010" => {
            "The client decoder could not provide 10-bit video. Turn off HDR in Settings.".into()
        }
        "video-evohevc-adapter" => {
            "EvoHEVC needs an Intel or AMD GPU. Choose Automatic or a supported GPU in Settings."
                .into()
        }
        "video-evohevc-format" => "EvoHEVC requires HEVC Main 8-bit SDR at 720p or 1080p.".into(),
        "video-evohevc-init" | "video-evohevc-output" | "video-evohevc-input" => {
            "EvoHEVC could not process this stream. Select standard HEVC or H.264 in Settings."
                .into()
        }
        "video-hevc-unavailable" => {
            "No compatible HEVC decoder. Check the Windows HEVC extension and selected format."
                .into()
        }
        "video-av1-unavailable" => {
            "No compatible AV1 decoder. Check the Windows AV1 extension and selected format.".into()
        }
        "video-hdr-conversion" | "video-output-colorspace" => {
            "This display path cannot present HDR. Check Windows HDR settings.".into()
        }
        _ => format!("EvoParseq video failed: {stage}"),
    }
}
pub fn input_mode(index: usize) -> Option<u8> {
    [
        0,
        evoparseq_core::control::ABSOLUTE,
        evoparseq_core::control::RELATIVE,
    ]
    .get(index)
    .copied()
}
#[test]
fn zero_copy_labels_are_shared_and_never_expose_backend_errors() {
    let mut s = crate::video_output::Snapshot::default();
    assert_eq!(s.zero_copy_label(), None);
    for (raw, label) in [
        ("Starting", "Starting"),
        ("Active · NV12", "Active"),
        ("Active · P010", "Active"),
        ("Active", "Active"),
        ("GPU rendering", "GPU rendering"),
        ("Unavailable · normal GPU rendering", "GPU rendering"),
        ("Fallback: private details", "GPU rendering"),
    ] {
        s.zero_copy_status = Some(raw.into());
        assert_eq!(s.zero_copy_label(), Some(label));
    }
}
impl crate::video_output::Snapshot {
    /// Keep diagnostic detail local to the backend and use the same public vocabulary everywhere.
    pub fn zero_copy_label(&self) -> Option<&'static str> {
        match self.zero_copy_status.as_deref() {
            Some("Active" | "Active · NV12" | "Active · P010") => Some("Active"),
            Some("Starting") => Some("Starting"),
            Some(_) => Some("GPU rendering"),
            None => self.decoder.map(|_| "Off"),
        }
    }
}
pub fn local_metrics(snapshot: &crate::video_output::Snapshot) -> String {
    let t = &snapshot.local_timing;
    let ms = |m: &crate::video_output::Timing| {
        if m.count > 0 {
            format!("{:.2} ms", m.latest_ms)
        } else {
            "N/A".into()
        }
    };
    format!(
        "Decode {} | Present {} | Drops {}\nSubmission interval {} | Average {} | Peak {}",
        ms(&t.decoder_residence),
        ms(&t.present_call),
        snapshot.frames_dropped,
        ms(&t.present_interval),
        if t.present_interval.count > 0 {
            format!("{:.2} ms", t.present_interval.average_ms)
        } else {
            "N/A".into()
        },
        if t.present_interval.count > 0 {
            format!("{:.2} ms", t.present_interval.peak_ms)
        } else {
            "N/A".into()
        }
    )
}
pub fn connection_stats(
    panel: &evoparseq_core::control::Panel,
    report: Option<&evoparseq_core::control::Stats>,
    local: &str,
) -> String {
    use std::sync::atomic::Ordering;
    let Some(report) = report else {
        return STATS.into();
    };
    let route = panel.route.lock().unwrap();
    let route = if route.is_empty() {
        "N/A"
    } else {
        route.as_str()
    };
    format!("NETWORK\r\nRoute: {route}\r\nRecovered: {}\r\n\r\nHOST\r\n{}\r\n\r\nCLIENT\r\n{}\r\nAudio playback: {}",panel.recovered.load(Ordering::Relaxed),host_metrics(report),if local.is_empty(){SESSION_METRICS}else{local},if panel.playback.load(Ordering::Relaxed){"running"}else{"inactive"})
}
pub fn host_metrics(stats: &evoparseq_core::control::Stats) -> String {
    let ms = |v: Option<u64>| {
        v.map_or_else(
            || "N/A".to_string(),
            |n| format!("{:.2} ms", n as f64 / 1000.0),
        )
    };
    let health = stats.input_health.map_or_else(
        || "N/A".into(),
        |h| format!("{} failures | {} recoveries", h.failures, h.recoveries),
    );
    format!("Capture {} | Encode {}\r\nRTT {} | Jitter {}\r\n{:.1} Mbps | Retries {} | Parity {}\r\nInput {} | Audio {} | Display {}\r\nInput device: {health}",ms(stats.capture_us),ms(stats.encode_us),ms(stats.rtt_us),ms(stats.jitter_us),stats.bitrate as f64/1e6,stats.retries,stats.parity,["off","N/A","N/A","absolute","relative"].get(stats.input as usize).unwrap_or(&"N/A"),if stats.audio{"on"}else{"off"},if stats.display==0{"physical"}else{"virtual"})
}
#[test]
fn process_percentages_keep_missing_and_idle_distinct() {
    let mut m = ProcessMetrics {
        side: Side::Client,
        load: Default::default(),
    };
    assert_eq!(m.side.index(), 1);
    assert_eq!(Side::Host.index(), 0);
    assert!(m.summary().iter().all(|v| v.value == "N/A"));
    m.load.cpu = Some(27);
    m.load.engines[0] = Some(0);
    m.load.engines[3] = Some(352);
    m.load.engines[4] = Some(1001);
    assert_eq!(m.summary()[0].value, "2.7");
    assert_eq!(m.summary()[1].value, "35.2");
    let rows = m.engines().collect::<Vec<_>>();
    assert_eq!(rows[0].value, "0.0");
    assert_eq!(rows[3].label, "Video decode");
    assert_eq!(rows[4].value, "N/A");
}
pub struct Metric {
    pub label: &'static str,
    pub value: String,
    pub unit: &'static str,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Host,
    Client,
}
impl Side {
    pub fn index(self) -> usize {
        match self {
            Self::Host => 0,
            Self::Client => 1,
        }
    }
}
pub struct ProcessMetrics {
    pub side: Side,
    pub load: evoparseq_core::load::Load,
}
impl ProcessMetrics {
    fn new(side: Side, slot: &evoparseq_core::load::Latest, now: std::time::Instant) -> Self {
        Self {
            side,
            load: slot.get(now).map(|v| v.load).unwrap_or_default(),
        }
    }
    pub fn summary(&self) -> [Metric; 2] {
        [
            percent("Process CPU", self.load.cpu),
            percent("Process GPU", self.load.gpu()),
        ]
    }
    pub fn engines(&self) -> impl Iterator<Item = Metric> + '_ {
        [
            "3D",
            "Compute",
            "Copy",
            "Video decode",
            "Video encode",
            "Video processing",
            "Other",
        ]
        .into_iter()
        .zip(self.load.engines)
        .map(|(label, v)| percent(label, v))
    }
}
fn percent(label: &'static str, value: Option<u16>) -> Metric {
    Metric {
        label,
        value: value
            .filter(|v| *v <= 1000)
            .map_or_else(|| "N/A".into(), |v| format!("{:.1}", f64::from(v) / 10.)),
        unit: "%",
    }
}
pub struct MetricGroup {
    pub process: Option<ProcessMetrics>,
    pub title: &'static str,
    pub values: Vec<Metric>,
}
// The capture backend admits HDR only after DXGI confirms PQ/BT.2020.
// Never infer HDR from the decoder surface depth or the requested format.
pub fn mode_label(host: Option<&evoparseq_core::control::Stats>, waiting: bool) -> String {
    let Some(status) = host.and_then(|s| s.video) else {
        return "Host mode · N/A".into();
    };
    let Some(applied) = status.applied else {
        return "Host mode · N/A".into();
    };
    let video = applied.video;
    let unit = if host.is_some_and(|s| s.display == 2) {
        "Hz"
    } else {
        "FPS"
    };
    let depth = if video.is_10bit() { 10 } else { 8 };
    let range = if video.hdr { "HDR active" } else { "SDR" };
    let state = if status.rejected {
        " · Rejected"
    } else if waiting {
        " · Switching…"
    } else {
        ""
    };
    format!(
        "{} × {} · {} {unit} · {depth} bit · {range}{state}",
        video.width, video.height, video.fps
    )
}
pub fn stats_groups(
    panel: &evoparseq_core::control::Panel,
    host: Option<&evoparseq_core::control::Stats>,
    client: Option<&crate::video_output::Snapshot>,
) -> Vec<MetricGroup> {
    stats_groups_at(panel, host, client, std::time::Instant::now())
}
fn stats_groups_at(
    panel: &evoparseq_core::control::Panel,
    host: Option<&evoparseq_core::control::Stats>,
    client: Option<&crate::video_output::Snapshot>,
    now: std::time::Instant,
) -> Vec<MetricGroup> {
    use std::sync::atomic::Ordering;
    let metric = |label, value: Option<String>, unit| Metric {
        label,
        value: value.unwrap_or_else(|| "N/A".into()),
        unit,
    };
    let ms = |value: Option<u64>| value.map(|v| format!("{:.2}", v as f64 / 1000.));
    let timing = |value: Option<&crate::video_output::Timing>| {
        value
            .filter(|v| v.count > 0)
            .map(|v| format!("{:.2}", v.latest_ms))
    };
    let route = panel.route.lock().unwrap().clone();
    let (method, detail) = if route == "Tailcat" {
        let status = panel.tailcat.lock().unwrap();
        match status.as_ref() {
            Some(s)
                if now.saturating_duration_since(s.updated) < std::time::Duration::from_secs(3) =>
            {
                (
                    Some(s.method.to_owned()),
                    metric(
                        s.detail_label,
                        Some(
                            s.region_id
                                .and_then(|id| {
                                    panel
                                        .tailcat_directory
                                        .lock()
                                        .unwrap()
                                        .as_ref()?
                                        .names
                                        .get()?
                                        .get(&id)
                                        .cloned()
                                })
                                .unwrap_or_else(|| s.detail.clone()),
                        ),
                        "",
                    ),
                )
            }
            Some(_) => (
                Some("Unknown".into()),
                metric("Probe", Some("Stale".into()), ""),
            ),
            None => (
                Some("Unknown".into()),
                metric("Probe", Some("No result".into()), ""),
            ),
        }
    } else {
        let ice = *panel.ice.lock().unwrap();
        (
            ice.map(|p| p.method(host.and_then(|s| s.host_probe)).into()),
            metric("ICE pair", ice.map(|p| p.pair()), ""),
        )
    };
    let gpu = host.and_then(|h| h.encoder).and_then(|luid| {
        panel
            .gpus
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|gpus| gpus.iter().find(|g| g.luid == luid).map(|g| g.name.clone()))
    });
    let applied = host.and_then(|h| h.video).and_then(|v| v.applied);
    let health = host.and_then(|h| h.input_health);
    let input = |value: u8| {
        ["Off", "N/A", "N/A", "HID absolute", "HID relative"]
            .get(value as usize)
            .unwrap_or(&"N/A")
            .to_string()
    };
    let mut groups = vec![
        MetricGroup {
            title: "Connection",
            process: None,
            values: vec![
                metric("Route", (!route.is_empty()).then_some(route), ""),
                metric("Method", method, ""),
                detail,
                metric(
                    if applied.is_some_and(|v| v.video.evohevc) {
                        "Pacing target"
                    } else {
                        "Target bitrate"
                    },
                    host.map(|h| format!("{:.1}", h.bitrate as f64 / 1e6)),
                    "Mbps",
                ),
                metric("Round trip", ms(host.and_then(|h| h.rtt_us)), "ms"),
                metric("Jitter", ms(host.and_then(|h| h.jitter_us)), "ms"),
                metric(
                    "Recovered",
                    host.map(|_| panel.recovered.load(Ordering::Relaxed).to_string()),
                    "packets",
                ),
                metric(
                    "Retransmitted",
                    host.map(|h| h.retries.to_string()),
                    "packets",
                ),
                metric("Parity", host.map(|h| h.parity.to_string()), "packets"),
            ],
        },
        MetricGroup {
            title: "Host video",
            process: Some(ProcessMetrics::new(Side::Host, &panel.host_load, now)),
            values: vec![
                metric("Encoder GPU", gpu, ""),
                metric(
                    "HDR",
                    applied.map(|v| {
                        if v.video.hdr {
                            "Active".into()
                        } else {
                            "Off".into()
                        }
                    }),
                    "",
                ),
                metric(
                    "Stream depth",
                    applied.map(|v| {
                        if v.video.is_10bit() {
                            "10".into()
                        } else {
                            "8".into()
                        }
                    }),
                    "bit",
                ),
                metric(
                    "Video codec",
                    applied.map(|v| {
                        if v.video.evohevc {
                            "HEVC · EvoHEVC".into()
                        } else {
                            v.video.codec.label().into()
                        }
                    }),
                    "",
                ),
                metric(
                    "Encode subframe",
                    applied.map(|v| {
                        if panel.split_after_encode.load(Ordering::Relaxed) {
                            "Off · split transport"
                        } else if panel.split_picture.load(Ordering::Relaxed) {
                            if v.video.codec == evoparseq_core::config::VideoCodec::Av1 {
                                "On · tiles"
                            } else {
                                "On · slices"
                            }
                        } else {
                            "Off · full frame"
                        }
                        .into()
                    }),
                    "",
                ),
                metric(
                    "Resolution",
                    applied.map(|v| format!("{} × {}", v.video.width, v.video.height)),
                    "px",
                ),
                metric(
                    "Frame rate",
                    applied.map(|v| v.video.fps.to_string()),
                    "FPS",
                ),
                metric(
                    "Bitrate limit",
                    applied.map(|v| format!("{:.1}", v.video.bitrate as f64 / 1e6)),
                    "Mbps",
                ),
                metric(
                    "Slice rows",
                    applied.map(|v| {
                        if v.slice_rows == 0 {
                            "Encoder default".into()
                        } else {
                            v.slice_rows.to_string()
                        }
                    }),
                    "",
                ),
                metric(
                    "Settings",
                    host.and_then(|h| h.video).map(|v| {
                        if v.rejected {
                            "Rejected"
                        } else if v.pending {
                            "Pending"
                        } else if v.applied.is_none() {
                            "N/A"
                        } else if v.applied != v.requested {
                            "Adjusted"
                        } else {
                            "Applied"
                        }
                        .into()
                    }),
                    "",
                ),
                metric("Capture", ms(host.and_then(|h| h.capture_us)), "ms"),
                metric("Encode", ms(host.and_then(|h| h.encode_us)), "ms"),
            ],
        },
        MetricGroup {
            title: "Client video",
            process: Some(ProcessMetrics::new(Side::Client, &panel.client_load, now)),
            values: vec![
                metric(
                    "Transport subframe",
                    client.filter(|c| c.decoder_initialized).map(|_| {
                        if panel.split_picture.load(Ordering::Relaxed) {
                            "On · split picture"
                        } else {
                            "Off · full frame"
                        }
                        .into()
                    }),
                    "",
                ),
                metric(
                    "Decode subframe",
                    client
                        .filter(|c| c.decoder_initialized)
                        .map(|_| "Off · full frame".into()),
                    "",
                ),
                metric(
                    "Decoder",
                    client.and_then(|c| c.decoder.map(str::to_owned)),
                    "",
                ),
                metric(
                    "Zero copy",
                    client.and_then(|c| c.zero_copy_label().map(String::from)),
                    "",
                ),
                metric("VRR", client.map(|c| c.vrr.label().into()), ""),
                metric(
                    "Decoder fallback",
                    client.and_then(|c| {
                        c.decoder.map(|_| {
                            if c.decoder_fallback.is_some() {
                                "Yes".into()
                            } else {
                                "No".into()
                            }
                        })
                    }),
                    "",
                ),
                metric(
                    "Chroma",
                    client.and_then(|c| c.decoded_chroma.map(str::to_owned)),
                    "",
                ),
                metric(
                    "Bit depth",
                    client.and_then(|c| c.decoded_bit_depth.map(|d| d.to_string())),
                    "bit",
                ),
                metric("GPU", client.and_then(|c| c.adapter.clone()), ""),
                metric(
                    "Decoded FPS",
                    client
                        .and_then(|c| c.throughput)
                        .map(|r| format!("{:.1}", r.decoded_fps)),
                    "fps",
                ),
                metric(
                    "Presentation rate",
                    client
                        .and_then(|c| c.throughput)
                        .map(|r| format!("{:.1}", r.presentation_fps)),
                    "fps",
                ),
                metric(
                    "Decoder input bitrate",
                    client
                        .and_then(|c| c.throughput)
                        .and_then(|r| r.decoder_input_mbps)
                        .map(|v| format!("{v:.2}")),
                    "Mbps",
                ),
                metric(
                    "Decode",
                    timing(client.map(|c| &c.local_timing.decoder_residence)),
                    "ms",
                ),
                metric(
                    "Present call",
                    timing(client.map(|c| &c.local_timing.present_call)),
                    "ms",
                ),
                metric(
                    "Submission interval",
                    timing(client.map(|c| &c.local_timing.present_interval)),
                    "ms",
                ),
                metric(
                    "Submit P95 / P99",
                    client
                        .and_then(|c| c.submission_tail.last_us)
                        .map(|[a, b]| {
                            format!("{:.2} / {:.2}", f64::from(a) / 1000., f64::from(b) / 1000.)
                        }),
                    "ms",
                ),
                metric(
                    "Gaps ≥ 25 ms",
                    client
                        .filter(|c| c.local_timing.present_interval.count > 0)
                        .map(|c| c.present_gaps_25ms.to_string()),
                    "",
                ),
                metric(
                    "Dropped",
                    client.map(|c| c.frames_dropped.to_string()),
                    "frames",
                ),
                metric("Queue", client.map(|c| c.queue_depth.to_string()), "frames"),
            ],
        },
        MetricGroup {
            title: "Audio",
            process: None,
            values: vec![
                metric(
                    "A/V alignment (queue)",
                    panel
                        .state()
                        .audio
                        .then(|| panel.playout.lock().unwrap().alignment_ms(now))
                        .flatten()
                        .map(|ms| format!("{ms:+.2}")),
                    "ms",
                ),
                metric(
                    "Received bitrate",
                    panel
                        .state()
                        .audio
                        .then(|| {
                            let bytes = panel.audio_received_bytes.load(Ordering::Relaxed);
                            if bytes == 0 {
                                return None;
                            }
                            panel.audio_rate.lock().unwrap().sample(now, bytes)
                        })
                        .flatten()
                        .map(|rate| format!("{rate:.1}")),
                    "kb/s",
                ),
                metric(
                    "Codec",
                    host.and_then(|h| h.audio_codec).map(|c| c.label().into()),
                    "",
                ),
                metric(
                    "Host capture",
                    host.map(|h| if h.audio { "Running" } else { "Inactive" }.into()),
                    "",
                ),
                metric(
                    "Playback",
                    host.map(|_| {
                        if panel.playback.load(Ordering::Relaxed) {
                            "Running"
                        } else {
                            "Inactive"
                        }
                        .into()
                    }),
                    "",
                ),
            ],
        },
        MetricGroup {
            title: "Input and display",
            process: None,
            values: vec![
                metric("Requested input", Some(input(panel.state().input)), ""),
                metric("Active input", host.map(|h| input(h.input)), ""),
                metric(
                    "Gamepads",
                    host.and_then(|h| h.pad_protocol).map(|enabled| {
                        if enabled {
                            panel
                                .pads
                                .lock()
                                .unwrap()
                                .iter()
                                .flatten()
                                .count()
                                .to_string()
                        } else {
                            "Disabled".into()
                        }
                    }),
                    "",
                ),
                metric(
                    "Device failures",
                    health.map(|h| h.failures.to_string()),
                    "",
                ),
                metric(
                    "Device recoveries",
                    health.map(|h| h.recoveries.to_string()),
                    "",
                ),
                metric(
                    "Display",
                    host.map(|h| {
                        if h.display == 0 {
                            "Physical"
                        } else {
                            "Virtual"
                        }
                        .into()
                    }),
                    "",
                ),
            ],
        },
    ];
    if let Some(r) = client.and_then(|c| c.rtx) {
        let size = |[w, h]: [u32; 2]| format!("{w}×{h}");
        let time = |index: usize| ms(r.gpu_us_p50_p95_p99.map(|t| u64::from(t[index])));
        groups.push(MetricGroup {
            title: "RTX Video",
            process: None,
            values: vec![
                metric("RTX VSR", Some(format!("{} · Q{}", r.state, r.quality)), ""),
                metric("Source", Some(size(r.source)), ""),
                metric("Target", Some(size(r.target)), ""),
                metric("VSR GPU P50", time(0), "ms"),
                metric("VSR GPU P95", time(1), "ms"),
                metric("VSR GPU P99", time(2), "ms"),
            ],
        });
    }
    groups
}
/// Use the same letterbox as the GPU. Zero is reserved for no pointer.
pub fn absolute_pointer(
    view: crate::viewport::Viewport,
    point: (i16, i16),
    drag: bool,
) -> Option<(u16, u16)> {
    let [l, t, r, b] = view.rect()?;
    let (x, y) = (i32::from(point.0), i32::from(point.1));
    if !drag && (!(l..r).contains(&x) || !(t..b).contains(&y)) {
        return None;
    }
    let axis = |v: i32, lo: i32, hi: i32| {
        let span = (hi - lo - 1).max(1);
        (1 + ((v.clamp(lo, hi - 1) - lo) * 65534 + span / 2) / span) as u16
    };
    Some((axis(x, l, r), axis(y, t, b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_metrics_report_received_payload_and_expire_unknown_alignment() {
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        let panel = evoparseq_core::control::Panel::default();
        panel.change(|s| s.audio = true);
        let now = Instant::now();
        let value = |label| {
            stats_groups_at(&panel, None, None, now)
                .into_iter()
                .flat_map(|group| group.values)
                .find(|m| m.label == label)
                .unwrap()
                .value
        };
        assert_eq!(value("Received bitrate"), "N/A");
        assert_eq!(value("A/V alignment (queue)"), "N/A");
        panel
            .audio_rate
            .lock()
            .unwrap()
            .sample(now - Duration::from_secs(1), 0);
        panel.audio_received_bytes.store(16000, Ordering::Relaxed);
        assert_eq!(value("Received bitrate"), "128.0");
        {
            let mut audio = panel.playout.lock().unwrap();
            audio.observe(1_000_000, now + Duration::from_millis(20), now);
            audio.align(1_010_000, now);
        }
        assert_eq!(value("A/V alignment (queue)"), "+30.00");
        panel.playout.lock().unwrap().clear();
        assert_eq!(value("A/V alignment (queue)"), "N/A");
        panel.change(|s| s.audio = false);
        assert_eq!(value("Received bitrate"), "N/A");
    }
    #[test]
    fn route_card_uses_only_the_active_carrier_and_expires_old_evidence() {
        let panel = evoparseq_core::control::Panel::default();
        let now = std::time::Instant::now();
        *panel.route.lock().unwrap() = "Tailcat".into();
        let rows = |at| stats_groups_at(&panel, None, None, at).remove(0).values;
        assert_eq!(rows(now)[1].value, "Unknown");
        *panel.tailcat.lock().unwrap() = Some(evoparseq_core::control::TailcatStatus {
            method: "DERP",
            region_id: Some(1),
            detail_label: "DERP region",
            detail: "FRA".into(),
            updated: now,
        });
        let v = rows(now);
        assert_eq!(v[0].value, "Tailcat");
        assert_eq!(v[1].value, "DERP");
        assert_eq!(v[2].label, "DERP region");
        assert_eq!(v[2].value, "FRA");
        let directory = std::sync::Arc::new(evoparseq_core::control::RelayDirectory::default());
        *panel.tailcat_directory.lock().unwrap() = Some(directory.clone());
        directory
            .names
            .set([(1, "Frankfurt (FRA)".to_string())].into())
            .unwrap();
        assert_eq!(rows(now)[2].value, "Frankfurt (FRA)");
        assert_eq!(
            rows(now + std::time::Duration::from_secs(3))[1].value,
            "Unknown"
        );
        *panel.route.lock().unwrap() = "Direct".into();
        let v = rows(now);
        assert_eq!(v[0].value, "Direct");
        assert_eq!(v[1].value, "N/A");
        assert_eq!(v[2].label, "ICE pair");
    }
    #[test]
    fn card_metrics_keep_unknowns_units_and_requested_vs_effective_status() {
        for (stage, label) in [
            ("video-output-set-ayuv", "4:4:4"),
            ("video-output-p010-unavailable", "HDR"),
            ("video-av1-unavailable", "AV1"),
            ("video-hevc-unavailable", "HEVC"),
            ("video-hdr-conversion", "HDR"),
            ("other", "other"),
        ] {
            assert!(video_error(stage).contains(label));
        }
        let panel = evoparseq_core::control::Panel::default();
        let groups = stats_groups(&panel, None, None);
        assert_eq!(groups.len(), 5);
        assert!(groups
            .iter()
            .flat_map(|g| &g.values)
            .filter(|m| m.label != "Requested input")
            .all(|m| m.value == "N/A"));
        let mut host = evoparseq_core::control::Stats {
            audio_codec: Some(evoparseq_core::audio::Codec::Aac),
            capture_us: Some(725),
            rtt_us: Some(12_500),
            input: 3,
            input_health: Some(evoparseq_core::control::InputHealth {
                failures: 2,
                recoveries: 1,
            }),
            ..Default::default()
        };
        let live = evoparseq_core::control::LiveVideo::default();
        host.video = Some(evoparseq_core::control::VideoStatus {
            requested: Some(live),
            applied: Some(live),
            rejected: false,
            pending: false,
        });
        assert_eq!(mode_label(None, false), "Host mode · N/A");
        assert!(mode_label(Some(&host), false).contains("FPS · 8 bit · SDR"));
        host.display = 2;
        let mut ten = live;
        ten.video.codec = evoparseq_core::config::VideoCodec::Av1;
        ten.video.ten_bit = true;
        host.video.as_mut().unwrap().applied = Some(ten);
        ten.video.hdr = true;
        host.video.as_mut().unwrap().requested = Some(ten);
        assert!(mode_label(Some(&host), true).contains("Hz · 10 bit · SDR · Switching"));
        host.video.as_mut().unwrap().applied = Some(ten);
        assert!(mode_label(Some(&host), false).contains("10 bit · HDR active"));
        host.video.as_mut().unwrap().rejected = true;
        assert!(mode_label(Some(&host), false).ends_with("Rejected"));
        host.display = 0;
        host.video = Some(evoparseq_core::control::VideoStatus {
            requested: Some(live),
            applied: Some(live),
            ..Default::default()
        });
        let metric = |groups: Vec<MetricGroup>, label| {
            groups
                .into_iter()
                .flat_map(|g| g.values)
                .find(|m| m.label == label)
                .unwrap()
        };
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), None), "Encode subframe").value,
            "Off · full frame"
        );
        panel
            .split_picture
            .store(true, std::sync::atomic::Ordering::Relaxed);
        for (codec, label) in [
            (evoparseq_core::config::VideoCodec::Av1, "On · tiles"),
            (evoparseq_core::config::VideoCodec::Hevc, "On · slices"),
        ] {
            host.video
                .as_mut()
                .unwrap()
                .applied
                .as_mut()
                .unwrap()
                .video
                .codec = codec;
            assert_eq!(
                metric(stats_groups(&panel, Some(&host), None), "Encode subframe").value,
                label
            );
        }
        panel
            .split_after_encode
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), None), "Encode subframe").value,
            "Off · split transport"
        );
        panel
            .split_after_encode
            .store(false, std::sync::atomic::Ordering::Relaxed);
        host.video.as_mut().unwrap().applied = Some(live);
        panel
            .split_picture
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let mut client = crate::video_output::Snapshot {
            decoder: Some("Media Foundation AV1"),
            ..Default::default()
        };
        assert_eq!(
            metric(stats_groups(&panel, None, Some(&client)), "VRR").value,
            "Off"
        );
        let mut rtx = client.clone();
        let mut report = crate::video_output::RtxReport {
            quality: 2,
            state: "No upscale",
            source: [1920, 1080],
            target: [1920, 1080],
            ..Default::default()
        };
        rtx.rtx = Some(report);
        assert_eq!(
            metric(stats_groups(&panel, None, Some(&rtx)), "VSR GPU P50").value,
            "N/A"
        );
        report.state = "Active";
        report.target = [2560, 1440];
        report.gpu_us_p50_p95_p99 = Some([1100, 2100, 3100]);
        rtx.rtx = Some(report);
        for (name, value) in [
            ("RTX VSR", "Active · Q2"),
            ("Target", "2560×1440"),
            ("VSR GPU P50", "1.10"),
            ("VSR GPU P95", "2.10"),
            ("VSR GPU P99", "3.10"),
        ] {
            assert_eq!(
                metric(stats_groups(&panel, None, Some(&rtx)), name).value,
                value
            );
        }
        let mut vrr = client.clone();
        vrr.vrr = crate::video_output::Vrr::CompositorManaged;
        for _ in 0..120 {
            vrr.record_present_gap(std::time::Duration::from_millis(27), false);
        }
        for (name, value) in [
            ("VRR", "Compositor managed"),
            ("Submit P95 / P99", "27.00 / 27.00"),
            ("Gaps ≥ 25 ms", "120"),
        ] {
            assert_eq!(
                metric(stats_groups(&panel, None, Some(&vrr)), name).value,
                value
            );
        }
        assert_eq!(
            metric(stats_groups(&panel, None, Some(&client)), "Decoder").value,
            "Media Foundation AV1"
        );
        assert_eq!(
            metric(
                stats_groups(&panel, None, Some(&client)),
                "Decoder fallback"
            )
            .value,
            "No"
        );
        assert_eq!(
            metric(stats_groups(&panel, None, Some(&client)), "Zero copy").value,
            "Off"
        );
        client.zero_copy_status = Some("Active · NV12".into());
        assert_eq!(
            metric(stats_groups(&panel, None, Some(&client)), "Zero copy").value,
            "Active"
        );
        client.decoder_initialized = true;
        host.pad_protocol = Some(true);
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), Some(&client)), "Gamepads").value,
            "0"
        );
        panel
            .split_picture
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            metric(
                stats_groups(&panel, Some(&host), Some(&client)),
                "Transport subframe"
            )
            .value,
            "On · split picture"
        );
        assert_eq!(
            metric(
                stats_groups(&panel, Some(&host), Some(&client)),
                "Decode subframe"
            )
            .value,
            "Off · full frame"
        );
        panel
            .split_picture
            .store(false, std::sync::atomic::Ordering::Relaxed);
        client.decoder_fallback = Some("driver detail".into());
        assert_eq!(
            metric(
                stats_groups(&panel, None, Some(&client)),
                "Decoder fallback"
            )
            .value,
            "Yes"
        );
        client
            .local_timing
            .decoder_residence
            .record(std::time::Duration::from_micros(450));
        client.throughput = Some(crate::video_output::Throughput {
            decoded_fps: 59.94,
            presentation_fps: 58.,
            decoder_input_mbps: Some(12.345),
        });
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), Some(&client)), "Decode").value,
            "0.45"
        );
        assert_eq!(
            metric(stats_groups(&panel, None, Some(&client)), "Decoded FPS").value,
            "59.9"
        );
        assert_eq!(
            metric(
                stats_groups(&panel, None, Some(&client)),
                "Presentation rate"
            )
            .value,
            "58.0"
        );
        let bitrate = metric(
            stats_groups(&panel, None, Some(&client)),
            "Decoder input bitrate",
        );
        assert_eq!((bitrate.value, bitrate.unit), ("12.35".into(), "Mbps"));
        let capture = metric(stats_groups(&panel, Some(&host), None), "Capture");
        assert_eq!((capture.value, capture.unit), ("0.72".into(), "ms"));
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), None), "Settings").value,
            "Applied"
        );
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), None), "Codec").value,
            "AAC-LC"
        );
        host.video.as_mut().unwrap().pending = true;
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), None), "Settings").value,
            "Pending"
        );
        host.video.as_mut().unwrap().rejected = true;
        assert_eq!(
            metric(stats_groups(&panel, Some(&host), None), "Settings").value,
            "Rejected"
        );
    }
    #[test]
    fn desktop_choice_prioritizes_absolute_and_keeps_wire_values() {
        assert_eq!(input_mode(1), Some(evoparseq_core::control::ABSOLUTE));
        assert_eq!(
            (0..3).map(input_mode).collect::<Vec<_>>(),
            vec![Some(0), Some(3), Some(4)]
        );
        assert_eq!(input_mode(3), None);
    }
    #[test]
    fn desktop_pointer_excludes_bars_and_clamps_drags() {
        let v = crate::viewport::Viewport {
            source: (1920, 1080),
            client: (1024, 768),
        };
        assert_eq!(absolute_pointer(v, (0, 96), false), Some((1, 1)));
        assert_eq!(
            absolute_pointer(v, (1023, 671), false),
            Some((65535, 65535))
        );
        assert_eq!(absolute_pointer(v, (30, 95), false), None);
        assert_eq!(absolute_pointer(v, (-10, 900), true), Some((1, 65535)));
        assert_eq!(
            absolute_pointer(
                crate::viewport::Viewport {
                    client: (0, 0),
                    ..v
                },
                (0, 0),
                false
            ),
            None
        );
    }
    #[test]
    fn product_descriptors_are_protocol_specific_and_unknown_metrics_stay_unknown() {
        assert!(STATS.contains("N/A"));
        let mut stats = evoparseq_core::control::Stats::default();
        assert!(host_metrics(&stats).contains("RTT N/A"));
        assert!(host_metrics(&stats).contains("Input device: N/A"));
        stats.input_health = Some(evoparseq_core::control::InputHealth {
            failures: 2,
            recoveries: 1,
        });
        assert!(host_metrics(&stats).contains("2 failures | 1 recoveries"));
        stats.rtt_us = Some(4250);
        assert!(host_metrics(&stats).contains("4.25 ms"));
        let p = evoparseq_core::control::Panel::default();
        assert_eq!(connection_stats(&p, None, ""), STATS);
        assert!(connection_stats(&p, Some(&stats), "").contains("Route: N/A"));
        *p.route.lock().unwrap() = "TURN".into();
        assert!(connection_stats(&p, Some(&stats), "ok").contains("Route: TURN"));
        let mut snapshot = crate::video_output::Snapshot::default();
        assert!(
            local_metrics(&snapshot).contains("Submission interval N/A | Average N/A | Peak N/A")
        );
        snapshot
            .local_timing
            .present_interval
            .record(std::time::Duration::from_millis(10));
        snapshot
            .local_timing
            .present_interval
            .record(std::time::Duration::from_millis(30));
        assert!(local_metrics(&snapshot)
            .contains("Submission interval 30.00 ms | Average 20.00 ms | Peak 30.00 ms"));
    }
}
