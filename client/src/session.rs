//! Encoded access units go directly into the shared GPU decoder pipeline.
use crate::decoder_diagnostics::record as decoder_diagnostics;
use crate::{encoded::Video, video_windows::Pipeline, window::Window};
use anyhow::Result;
use evoparseq_core::{config::Settings, session};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
pub fn run(
    settings: Settings,
    network: crate::network::Settings,
    service: crate::network::Service,
    window: Arc<Window>,
) -> Result<()> {
    settings.validate()?;
    network.validate()?;
    crate::decoder_diagnostics::request(&settings, &network);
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
        let mut video=Video::new(settings.video.codec,window.panel.clone(),|bytes:&[u8],info,at|pipeline.submit_at(bytes,info,at),||pipeline.take_keyframe_request().is_some(),||pipeline.encoder_rebuilt());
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
