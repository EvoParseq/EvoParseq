//! Encoded access units go directly into the shared GPU decoder pipeline.
use crate::{video_stream::Inspector, video_windows::Pipeline, window::Window};
use anyhow::{Context, Result};
use evoparseq_core::{
    config::Settings,
    session::{self, VideoSink},
};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
struct Video<S, R, B> {
    submit: S,
    request: R,
    rebuild: B,
    inspector: Inspector,
    av1: evoparseq_core::h264::Av1Inspector,
    codec: evoparseq_core::config::VideoCodec,
    need_sequence: bool,
    panel: Option<Arc<evoparseq_core::control::Panel>>,
}
impl<S, R, B> VideoSink for Video<S, R, B>
where
    S: FnMut(&[u8], crate::video_stream::PacketInfo, Option<Instant>) -> bool,
    R: FnMut() -> bool,
    B: FnMut(),
{
    fn configuration_changed(&mut self) {
        self.av1 = Default::default();
        self.need_sequence = true;
        (self.rebuild)();
    }
    fn panel(&self) -> Option<Arc<evoparseq_core::control::Panel>> {
        self.panel.clone()
    }
    async fn frame(&mut self, bytes: &[u8]) -> Result<bool> {
        self.frame_timed(bytes, 0).await
    }
    async fn frame_timed(&mut self, bytes: &[u8], timestamp_us: u64) -> Result<bool> {
        use crate::video_stream::{Codec, PacketInfo};
        use evoparseq_core::config::VideoCodec;
        let info = if self.codec == VideoCodec::Av1 {
            let (idr, parameters) = self
                .av1
                .inspect(bytes)
                .context(evoparseq_core::h264::InvalidAv1)?;
            if self.need_sequence && !(idr && parameters) {
                return Err(anyhow::anyhow!(
                    "AV1 startup requires a sequence header and key picture"
                )
                .context(evoparseq_core::h264::InvalidAv1));
            }
            PacketInfo {
                codec: Codec::Av1,
                idr,
                picture: true,
                parameters,
            }
        } else {
            self.inspector.enable_hevc(self.codec == VideoCodec::Hevc);
            self.inspector
                .receive(bytes)
                .filter(|i| (i.codec == Codec::Hevc) == (self.codec == VideoCodec::Hevc))
                .context("Invalid negotiated video access unit")?
        };
        let at = self
            .panel
            .as_ref()
            .filter(|p| p.state().audio && timestamp_us > 0)
            .and_then(|p| {
                p.playout
                    .lock()
                    .unwrap()
                    .align(timestamp_us, Instant::now())
            });
        if let Some(panel) = &self.panel {
            panel.synchronizing.store(at.is_some(), Ordering::Relaxed);
        }
        let accepted = (self.submit)(bytes, info, at);
        if accepted {
            self.need_sequence = false;
        }
        Ok(accepted)
    }
    fn request_idr(&mut self) -> bool {
        (self.request)()
    }
}
// Explicit fields only. Snapshot also contains OS strings and adapter names.
fn decoder_sample(s: &crate::video_output::Snapshot) -> serde_json::Value {
    let sample = |t: &crate::video_output::SampleTime| (t.count > 0).then_some(t.latest_ms);
    let timing = |t: &crate::video_output::Timing| (t.count > 0).then_some(t.latest_ms);
    let t = &s.local_timing;
    let timings = serde_json::json!({"setup":timing(&t.decoder_setup),"queue":timing(&t.compressed_wait),
    "vpl_submit":sample(&t.vpl_submit),"vpl_sync":sample(&t.vpl_sync),
    "audio_wait":sample(&t.audio_wait),"audio_wait_count":t.audio_wait.count,
    "service_count":t.decoder_service.count,
    "service_total_ns":t.decoder_service.total_ns,
    "service":timing(&t.decoder_service),"residence":timing(&t.decoder_residence),
    "handoff":timing(&t.surface_dispatch),"prepare":timing(&t.presentation_prepare),
    "present_interval":timing(&t.present_interval),"present":timing(&t.present_call)});
    let mut sample = serde_json::json!({
    "decode_submission":s.decoder_initialized.then_some("complete_picture"),"codec":s.codec,"initialized":s.decoder_initialized,"hardware":s.hardware_decode,
    "d3d11_surface":s.d3d11_decoder_surface,"low_latency_accepted":s.low_latency_request_accepted,
    "fallback":s.decoder_fallback.is_some(),"width":s.width,"height":s.height,
    "bit_depth":s.decoded_bit_depth,"matrix":s.color_matrix,"range":s.nominal_range,
    "throughput":s.throughput,"submitted":s.frames_submitted,"decoded":s.frames_decoded,
    "post_cabac_presents":s.post_cabac_presents,"present_gaps_25ms":s.present_gaps_25ms,"refresh_active_at_gap_end":s.gaps_during_refresh,
    "presented":s.frames_presented,"display_updates_skipped":s.display_updates_skipped,"compute_skips":s.compute_skips,"dropped":s.frames_dropped,"queue_depth":s.queue_depth,
    "queue_peak":s.queue_peak_depth,"queue_bytes":s.queue_bytes,"waiting_for_idr":s.waiting_for_idr,
    "recovering":s.recovering,"busy":s.presentations_busy,"not_visible":s.presentations_not_visible,
    });
    sample["timing_ms"] = timings;
    sample
}
fn decoder_diagnostics(s: &crate::video_output::Snapshot, load: &evoparseq_core::load::Latest) {
    if crate::event_log::enabled() {
        let mut sample = decoder_sample(s);
        sample["process_load"] = load
            .get(Instant::now())
            .map_or(serde_json::Value::Null, |v| v.diagnostics());
        crate::event_log::record("INFO", "decoder_sample", sample);
    }
}
pub fn run(
    settings: Settings,
    network: crate::network::Settings,
    service: crate::network::Service,
    window: Arc<Window>,
) -> Result<()> {
    settings.validate()?;
    network.validate()?;
    log::info!(target:evoparseq_core::diagnostics::TARGET,"connection_policy route={} direct_preferred={} turn_enabled={}",settings.route,network.route == crate::network::Route::Automatic,network.enabled);
    log::info!(target:evoparseq_core::diagnostics::TARGET,"video_request codec={:?} hdr={} ten_bit={} full_chroma={} width={} height={} fps={}",settings.video.codec,settings.video.hdr,settings.video.is_10bit(),settings.video.full_chroma,settings.video.width,settings.video.height,settings.video.fps);
    let mut provider = service.provider(network);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _pad_guard = crate::controller::start(window.clone());
    let _load_guard = evoparseq_core::load_windows::start(&window.panel.client_load);
    let pipeline = Pipeline::start(
        window.clone(),
        crate::video_output::DisplayCatchUpPolicy::Fixed,
    );
    let start = Instant::now();
    let result=runtime.block_on(async {
        let mut video=Video{submit:|bytes:&[u8],info,at|pipeline.submit_at(bytes,info,at),request:||pipeline.take_keyframe_request().is_some(),rebuild:||pipeline.encoder_rebuilt(),inspector:Inspector::default(),av1:Default::default(),codec:settings.video.codec,need_sequence:true,panel:Some(window.panel.clone())};
        let stop=async {
            if window.closing.load(Ordering::Acquire){return Ok(())}
            let mut tick=tokio::time::interval(Duration::from_millis(50));let mut reported=false;let mut uncovered=false;let mut last=Instant::now();let mut cursor=None;let mut dimensions=None;
            loop{tick.tick().await;
                if window.closing.load(Ordering::Acquire){return Ok(())}
                let shape=window.panel.stats.lock().unwrap().as_ref().map(|s|crate::session_controls::cursor_signature(s,window.panel.cursor_ack.load(Ordering::Acquire)));
                if shape!=cursor {cursor=shape;window.refresh_cursor();}
                if let Some(stage)=pipeline.failure(){decoder_diagnostics(&pipeline.snapshot(),&window.panel.client_load);anyhow::bail!("{}",crate::presentation::video_error(stage));}
                if last.elapsed()>=Duration::from_secs(1){
                    let snapshot=pipeline.snapshot();
                    // A covered swapchain can report NotVisible instead of
                    // first presentation. Never let the startup tile hold it there.
                    if !reported && !uncovered && snapshot.presentations_not_visible>0{
                        window.uncover_video();
                        uncovered=true;
                    }
                    let size=snapshot.width.zip(snapshot.height);
                    if size!=dimensions {dimensions=size;window.refresh_capture();}
                    decoder_diagnostics(&snapshot,&window.panel.client_load);
                    let text=crate::presentation::local_metrics(&snapshot);
                    log::info!(target:evoparseq_core::diagnostics::TARGET,"client_timing {text}");
                    *window.local.lock().unwrap()=text;
                    last=Instant::now();
                }
                if !reported && window.ready(){reported=true;log::info!(target:evoparseq_core::diagnostics::TARGET,"first_presentation_elapsed_ms={}",start.elapsed().as_millis());}
            }
        };
        session::receive_into_with_turn(&settings,&mut video,stop,&mut provider).await
    });
    pipeline.stop();
    // Keep the HWND alive until the existing graphics worker has dropped its
    // decoder/renderer. This uses the same lifecycle cadence, never the hot path.
    runtime.block_on(async {
        while !pipeline.snapshot().resources_released {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    window.close();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoder_sample_excludes_private_strings_and_preserves_unknowns() {
        let mut s = crate::video_output::Snapshot {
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
        assert_eq!(sample["refresh_active_at_gap_end"], 0);
        assert!(!sample.to_string().contains("PrivateUser"));
        assert_eq!(sample["fallback"], true);
        assert!(sample["hardware"].is_null());
        for key in ["vpl_submit", "vpl_sync", "audio_wait"] {
            assert!(sample["timing_ms"][key].is_null());
        }
        s.local_timing.vpl_submit.record(Duration::from_millis(1));
        s.local_timing.vpl_sync.record(Duration::from_millis(2));
        s.local_timing.audio_wait.record(Duration::from_millis(4));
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
        assert!(sample["decode_submission"].is_null());
        s.decoder_initialized = true;
        assert_eq!(decoder_sample(&s)["decode_submission"], "complete_picture");
        assert!(sample["timing_ms"]["queue"].is_null());
        assert_eq!(sample["timing_ms"]["service"], 3.0);
    }
    #[test]
    fn av1_requires_a_valid_key_picture_after_each_rebuild() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut video = Video {
            submit: |_: &[u8], _: crate::video_stream::PacketInfo, _: Option<Instant>| true,
            request: || false,
            rebuild: || (),
            inspector: Inspector::default(),
            av1: Default::default(),
            codec: evoparseq_core::config::VideoCodec::Av1,
            need_sequence: true,
            panel: None,
        };
        let delta = [50, 1, 48];
        for _ in 0..2 {
            for bad in [&delta[..], &[50, 1, 16], &[10, 1, 0, 50, 1, 48]] {
                assert!(runtime
                    .block_on(video.frame(bad))
                    .unwrap_err()
                    .is::<evoparseq_core::h264::InvalidAv1>());
            }
            assert!(runtime
                .block_on(video.frame(&[10, 1, 0, 26, 1, 16, 34, 2, 0x80, 1, 34, 2, 0xe0, 2]))
                .unwrap());
            assert!(runtime.block_on(video.frame(&delta)).unwrap());
            video.configuration_changed();
        }
    }
    #[test]
    fn encoded_sink_retains_validation_and_backpressure() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut frames = Vec::new();
        {
            let mut video = Video {
                submit: |bytes: &[u8], info: crate::video_stream::PacketInfo, _at| {
                    frames.push((bytes.to_vec(), info.idr));
                    frames.len() == 1
                },
                request: || true,
                rebuild: || (),
                inspector: Inspector::default(),
                av1: Default::default(),
                codec: Default::default(),
                need_sequence: true,
                panel: None,
            };
            assert!(runtime
                .block_on(video.frame(&[0, 0, 1, 0x65, 0x88, 0x84]))
                .unwrap());
            assert!(!runtime
                .block_on(video.frame(&[0, 0, 1, 0x41, 0x88]))
                .unwrap());
            assert!(runtime.block_on(video.frame(&[99])).is_err());
            assert!(video.request_idr());
        }
        assert_eq!(frames.len(), 2);
        assert!(frames[0].1);
        assert!(!frames[1].1);
    }
    #[test]
    fn cancellation_before_connect_avoids_network_and_releases_the_video_window() {
        let window = Window::create_native().unwrap();
        window.closing.store(true, Ordering::Release);
        let settings = Settings {
            defaults: Default::default(),
            encoder: None,
            slice_rows: 0,
            permissions: Default::default(),
            identity: "absent-isolated-fixture.dpapi".into(),
            peer: nostr::prelude::Keys::generate().public_key().to_hex(),
            peers: Vec::new(),
            relays: None,
            video: Default::default(),
            route: "automatic".into(),
        };
        run(
            settings,
            Default::default(),
            Default::default(),
            window.clone(),
        )
        .unwrap();
        assert!(window.handle().is_null());
    }
}
