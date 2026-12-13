//! Canonical product copy/layout. Adapters never invent capability or metrics.
pub const SESSION_METRICS: &str = "Decode N/A | Encode N/A | RTT N/A";
pub const STATS: &str = "Network N/A\nVideo N/A\nAudio N/A";
pub fn input_mode(index: usize) -> Option<u8> {
    [0, evoparseq_host::control::ABSOLUTE, 2]
        .get(index)
        .copied()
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
    panel: &evoparseq_host::control::Panel,
    report: Option<&evoparseq_host::control::Stats>,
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
pub fn host_metrics(stats: &evoparseq_host::control::Stats) -> String {
    let ms = |v: Option<u64>| {
        v.map_or_else(
            || "N/A".to_string(),
            |n| format!("{:.2} ms", n as f64 / 1000.0),
        )
    };
    format!("Capture {} | Encode {}\r\nRTT {} | Jitter {}\r\n{:.1} Mbps | Retries {} | Parity {}\r\nInput {} | Audio {} | Display {}",ms(stats.capture_us),ms(stats.encode_us),ms(stats.rtt_us),ms(stats.jitter_us),stats.bitrate as f64/1e6,stats.retries,stats.parity,["off","N/A","HID","absolute"].get(stats.input as usize).unwrap_or(&"N/A"),if stats.audio{"on"}else{"off"},if stats.display==0{"physical"}else{"virtual"})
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
    fn desktop_choice_prioritizes_absolute_and_keeps_wire_values() {
        assert_eq!(input_mode(1), Some(evoparseq_host::control::ABSOLUTE));
        assert_eq!(
            (0..3).map(input_mode).collect::<Vec<_>>(),
            vec![Some(0), Some(3), Some(2)]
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
        let mut stats = evoparseq_host::control::Stats::default();
        assert!(host_metrics(&stats).contains("RTT N/A"));
        stats.rtt_us = Some(4250);
        assert!(host_metrics(&stats).contains("4.25 ms"));
        let p = evoparseq_host::control::Panel::default();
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
