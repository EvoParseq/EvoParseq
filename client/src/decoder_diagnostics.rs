//! Shared, allow-listed session telemetry for native desktop clients.
use std::time::Instant;
pub fn request(settings: &evoparseq_core::config::Settings, network: &crate::network::Settings) {
    log::info!(target:evoparseq_core::diagnostics::TARGET,"connection_policy route={} direct_preferred={} turn_enabled={}",settings.route,network.route.automatic(),network.turn_active());
    log::info!(target:evoparseq_core::diagnostics::TARGET,"video_request codec={:?} hdr={} ten_bit={} full_chroma={} width={} height={} fps={}",settings.video.codec,settings.video.hdr,settings.video.is_10bit(),settings.video.full_chroma,settings.video.width,settings.video.height,settings.video.fps);
}
// Explicit fields only. Snapshot also contains OS strings and adapter names.
fn decoder_sample(s: &crate::video_output::Snapshot) -> serde_json::Value {
    let sample = |t: &crate::video_output::SampleTime| (t.count > 0).then_some(t.latest_ms);
    let timing = |t: &crate::video_output::Timing| (t.count > 0).then_some(t.latest_ms);
    let t = &s.local_timing;
    let timings = serde_json::json!({"setup":timing(&t.decoder_setup),"queue":timing(&t.compressed_wait),
    "queue_count":t.compressed_wait.count,"queue_total_ns":t.compressed_wait.total_ns,
    "present_count":t.present_call.count,"present_total_ns":t.present_call.total_ns,
    "vpl_submit":sample(&t.vpl_submit),"vpl_sync":sample(&t.vpl_sync),
    "audio_wait":sample(&t.audio_wait),"audio_wait_count":t.audio_wait.count,
    "display_event_wait":sample(&t.display_event_wait),"display_event_wait_count":t.display_event_wait.count,
    "decoder_slot_wait":sample(&t.decoder_slot_wait),"decoder_slot_wait_count":t.decoder_slot_wait.count,
    "swapchain_acquire":sample(&t.swapchain_acquire),"swapchain_acquire_peak":(t.swapchain_acquire.count>0).then_some(t.swapchain_acquire_peak_ms),
    "service_count":t.decoder_service.count,
    "service_total_ns":t.decoder_service.total_ns,
    "service":timing(&t.decoder_service),"residence":timing(&t.decoder_residence),
    "handoff":timing(&t.surface_dispatch),"prepare":timing(&t.presentation_prepare),
    "present_interval":timing(&t.present_interval),"present":timing(&t.present_call)});
    let mut sample = serde_json::json!({
    "zero_copy_status":s.zero_copy_label(),"decode_submission":s.decoder_initialized.then_some("complete_picture"),"codec":s.codec,"initialized":s.decoder_initialized,"hardware":s.hardware_decode,
    "d3d11_surface":s.d3d11_decoder_surface,"low_latency_accepted":s.low_latency_request_accepted,
    "fallback":s.decoder_fallback.is_some(),"width":s.width,"height":s.height,
    "bit_depth":s.decoded_bit_depth,"matrix":s.color_matrix,"range":s.nominal_range,
    "throughput":s.throughput,"submitted":s.frames_submitted,"decoded":s.frames_decoded,
    "post_cabac_presents":s.post_cabac_presents,"present_gaps_25ms":s.present_gaps_25ms,"refresh_active_at_gap_end":s.gaps_during_refresh,
    "presented":s.frames_presented,"display_updates_skipped":s.display_updates_skipped,"compute_skips":s.compute_skips,"dropped":s.frames_dropped,"queue_depth":s.queue_depth,
    "queue_peak":s.queue_peak_depth,"queue_bytes":s.queue_bytes,"waiting_for_idr":s.waiting_for_idr,
    "recovering":s.recovering,"busy":s.presentations_busy,"not_visible":s.presentations_not_visible,
    });
    if s.last_av1_arrival.is_some() {
        sample["av1_arrival_gaps_25ms"] = serde_json::json!(s.av1_arrival_gaps);
        sample["last_av1_present_gap"] = serde_json::json!(s.av1_gap_sample);
    }
    if let Some(report) = s.rtx {
        sample["rtx_vsr"] = serde_json::json!(report);
    }
    sample["timing_ms"] = timings;
    sample["vrr"] = serde_json::json!({
        "requested":s.vrr != crate::video_output::Vrr::Off,
        "path":s.vrr,
        "panel_activation_verified":false,
        "submission_interval_p95_us":s.submission_tail.last_us.map(|v| v[0]),
        "submission_interval_p99_us":s.submission_tail.last_us.map(|v| v[1]),
    });
    sample["timing_ms"]["graphics_wait"] =
        serde_json::json!(s.native_graphics_wait.as_ref().and_then(timing));
    sample["timing_ms"]["decode_wait"] =
        serde_json::json!(s.native_decode_wait.as_ref().and_then(timing));
    sample["output_bits"] = serde_json::json!(s.display_rgb_bit_depth);
    sample
}
pub fn record(s: &crate::video_output::Snapshot, load: &evoparseq_core::load::Latest) {
    if crate::event_log::enabled() {
        let mut sample = decoder_sample(s);
        sample["process_load"] = load
            .get(Instant::now())
            .map_or(serde_json::Value::Null, |v| v.diagnostics());
        crate::event_log::record("INFO", "decoder_sample", sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn decoder_sample_excludes_private_strings_and_preserves_unknowns() {
        let mut s = crate::video_output::Snapshot {
            zero_copy_status: Some("Fallback: PrivateUser".into()),
            adapter: Some("PrivateUser".into()),
            decoder_fallback: Some("PrivateUser".into()),
            failure_hresult: Some("PrivateUser".into()),
            ..Default::default()
        };
        s.local_timing
            .decoder_service
            .record(Duration::from_millis(3));
        let sample = decoder_sample(&s);
        assert_eq!(sample["compute_skips"]["backlog"], 0);
        assert_eq!(sample["post_cabac_presents"], 0);
        assert_eq!(sample["vrr"]["requested"], false);
        assert!(sample["vrr"]["submission_interval_p99_us"].is_null());
        assert!(sample.get("rtx_vsr").is_none());
        s.rtx = Some(crate::video_output::RtxReport {
            state: "Active",
            evaluated: 1,
            ..Default::default()
        });
        let rtx = decoder_sample(&s);
        assert_eq!(rtx["rtx_vsr"]["evaluated"], 1);
        assert!(rtx["rtx_vsr"]["gpu_us_p50_p95_p99"].is_null());
        s.vrr = crate::video_output::Vrr::Dxgi;
        s.submission_tail.last_us = Some([16200, 22100]);
        let vr = decoder_sample(&s);
        assert_eq!(vr["vrr"]["path"], "dxgi");
        assert_eq!(vr["vrr"]["panel_activation_verified"], false);
        assert_eq!(vr["vrr"]["submission_interval_p95_us"], 16200);
        assert_eq!(vr["vrr"]["submission_interval_p99_us"], 22100);
        assert!(sample.get("av1_arrival_gaps_25ms").is_none());
        let now = std::time::Instant::now();
        s.last_av1_arrival = Some(now);
        s.record_av1_gap(now + Duration::from_millis(7), Duration::from_millis(27));
        let gap = decoder_sample(&s);
        assert_eq!(gap["av1_arrival_gaps_25ms"], 0);
        assert_eq!(gap["last_av1_present_gap"]["since_arrival_us"], 7000);
        assert_eq!(sample["refresh_active_at_gap_end"], 0);
        assert!(!sample.to_string().contains("PrivateUser"));
        assert_eq!(sample["zero_copy_status"], "GPU rendering");
        assert_eq!(sample["fallback"], true);
        assert!(sample["hardware"].is_null());
        for key in ["vpl_submit", "vpl_sync", "audio_wait"] {
            assert!(sample["timing_ms"][key].is_null());
        }
        s.local_timing.vpl_submit.record(Duration::from_millis(1));
        s.local_timing.vpl_sync.record(Duration::from_millis(2));
        s.local_timing.audio_wait.record(Duration::from_millis(4));
        s.local_timing
            .compressed_wait
            .record(Duration::from_millis(5));
        s.local_timing.present_call.record(Duration::from_millis(3));
        s.local_timing
            .decoder_service
            .record(Duration::from_millis(6));
        let measured = decoder_sample(&s);
        assert_eq!(measured["timing_ms"]["service_count"], 2);
        assert_eq!(measured["timing_ms"]["service_total_ns"], 9_000_000);
        assert_eq!(measured["timing_ms"]["vpl_submit"], 1.0);
        assert_eq!(measured["timing_ms"]["vpl_sync"], 2.0);
        assert_eq!(measured["timing_ms"]["audio_wait"], 4.0);
        assert_eq!(measured["timing_ms"]["audio_wait_count"], 1);
        assert_eq!(measured["timing_ms"]["queue_count"], 1);
        assert_eq!(measured["timing_ms"]["queue_total_ns"], 5_000_000);
        assert_eq!(measured["timing_ms"]["present_count"], 1);
        assert_eq!(measured["timing_ms"]["present_total_ns"], 3_000_000);
        assert!(sample["decode_submission"].is_null());
        s.decoder_initialized = true;
        assert_eq!(decoder_sample(&s)["decode_submission"], "complete_picture");
        assert!(sample["timing_ms"]["queue"].is_null());
        assert_eq!(sample["timing_ms"]["service"], 3.0);
    }
}
