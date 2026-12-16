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
    panel: Option<Arc<evoparseq_core::control::Panel>>,
}
impl<S, R, B> VideoSink for Video<S, R, B>
where
    S: FnMut(&[u8], crate::video_stream::PacketInfo, Option<Instant>) -> bool,
    R: FnMut() -> bool,
    B: FnMut(),
{
    fn configuration_changed(&mut self) {
        (self.rebuild)();
    }
    fn panel(&self) -> Option<Arc<evoparseq_core::control::Panel>> {
        self.panel.clone()
    }
    async fn frame(&mut self, bytes: &[u8]) -> Result<bool> {
        self.frame_timed(bytes, 0).await
    }
    async fn frame_timed(&mut self, bytes: &[u8], timestamp_us: u64) -> Result<bool> {
        let info = self
            .inspector
            .receive(bytes)
            .context("Invalid EvoParseq H.264 access unit")?;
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
        Ok((self.submit)(bytes, info, at))
    }
    fn request_idr(&mut self) -> bool {
        (self.request)()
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
    let mut provider = service.provider(network);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pipeline = Pipeline::start(
        window.clone(),
        crate::video_output::DisplayCatchUpPolicy::Fixed,
    );
    let start = Instant::now();
    let result=runtime.block_on(async {
        let mut video=Video{submit:|bytes:&[u8],info,at|pipeline.submit_at(bytes,info,at),request:||pipeline.take_keyframe_request().is_some(),rebuild:||pipeline.encoder_rebuilt(),inspector:Inspector::default(),panel:Some(window.panel.clone())};
        let stop=async {
            if window.closing.load(Ordering::Acquire){return Ok(())}
            let mut tick=tokio::time::interval(Duration::from_millis(50));let mut reported=false;let mut last=Instant::now();let mut cursor=None;let mut geometry=None;
            loop{tick.tick().await;
                if window.closing.load(Ordering::Acquire){return Ok(())}
                let shape=window.panel.stats.lock().unwrap().as_ref().map(|s|crate::session_controls::cursor_signature(s,window.panel.cursor_ack.load(Ordering::Acquire)));
                if shape!=cursor {cursor=shape;window.refresh_cursor();}
                // Observe published metadata on the existing cursor tick. READY
                // can precede publication; a later size change must still reclip.
                let size=window.video_report.lock().unwrap().as_ref().and_then(|s|s.width.zip(s.height));
                if size!=geometry {geometry=size;window.refresh_capture();}
                if let Some(stage)=pipeline.failure(){anyhow::bail!("EvoParseq video failed: {stage}");}
                if last.elapsed()>=Duration::from_secs(1){
                    let snapshot=pipeline.snapshot();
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
