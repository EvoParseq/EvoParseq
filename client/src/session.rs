//! Encoded access units go directly into the shared GPU decoder pipeline.
use crate::decoder_diagnostics::record as decoder_diagnostics;
use crate::{encoded::Video, video_windows::Pipeline, window::Window};
use anyhow::Result;
use evoparseq_core::{config::Settings, session};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
struct Displays<T> {
    first: T,
    second: Option<T>,
    right: bool,
}
impl<T: session::VideoSink> session::VideoSink for Displays<T> {
    fn panel(&self) -> Option<Arc<evoparseq_core::control::Panel>> {
        self.first.panel()
    }
    fn select_display(&mut self, second: bool) -> Result<()> {
        anyhow::ensure!(
            !second || self.second.is_some(),
            "unexpected companion video"
        );
        self.right = second;
        Ok(())
    }
    fn configuration_changed(&mut self) {
        self.first.configuration_changed();
        if let Some(other) = &mut self.second {
            other.configuration_changed();
        }
    }
    async fn frame(&mut self, b: &[u8]) -> Result<bool> {
        self.frame_timed(b, 0).await
    }
    async fn frame_timed(&mut self, b: &[u8], at: u64) -> Result<bool> {
        if self.right {
            self.second.as_mut().unwrap().frame_timed(b, at).await
        } else {
            self.first.frame_timed(b, at).await
        }
    }
    fn request_idr(&mut self) -> bool {
        self.first.request_idr() | self.second.as_mut().is_some_and(|o| o.request_idr())
    }
}
fn sink(
    pipeline: &Pipeline,
    codec: evoparseq_core::config::VideoCodec,
    panel: Arc<evoparseq_core::control::Panel>,
) -> impl session::VideoSink + '_ {
    Video::new(
        codec,
        panel,
        move |bytes: &[u8], info, at| pipeline.submit_at(bytes, info, at),
        move || pipeline.take_keyframe_request().is_some(),
        move || pipeline.encoder_rebuilt(),
    )
}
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
    let other = window
        .companion
        .get()
        .map(|w| Pipeline::start(w.clone(), crate::video_output::DisplayCatchUpPolicy::Fixed));
    let start = Instant::now();
    let result=runtime.block_on(async {
        let mut video=Displays{first:sink(&pipeline,settings.video.codec,window.panel.clone()),second:other.as_ref().map(|p|sink(p,settings.video.codec,window.panel.clone())),right:false};
        let stop=async {
            if window.closing.load(Ordering::Acquire){return Ok(())}
            let mut tick=tokio::time::interval(Duration::from_millis(50));let mut reported=false;let mut uncovered=false;let mut last=Instant::now();let mut cursor=None;let mut dimensions=None;
            loop{tick.tick().await;
                if window.closing.load(Ordering::Acquire){return Ok(())}
                let shape=window.panel.stats.lock().unwrap().as_ref().map(|s|crate::session_controls::cursor_signature(s,window.panel.cursor_ack.load(Ordering::Acquire)));
                if shape!=cursor {cursor=shape;window.refresh_cursor();if let Some(w)=window.companion.get(){w.refresh_cursor();}} if let Some(stage)=other.as_ref().and_then(Pipeline::failure){anyhow::bail!("{}",crate::presentation::video_error(stage));}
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
    if let Some(p) = &other {
        p.stop();
    }
    // Keep the HWND alive until the existing graphics worker has dropped its
    // decoder/renderer. This uses the same lifecycle cadence, never the hot path.
    runtime.block_on(async {
        while !pipeline.snapshot().resources_released
            || other
                .as_ref()
                .is_some_and(|p| !p.snapshot().resources_released)
        {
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
    fn streams_are_isolated() {
        use session::VideoSink;
        struct Count(u8);
        impl VideoSink for Count {
            async fn frame(&mut self, b: &[u8]) -> Result<bool> {
                self.0 += b[0];
                Ok(true)
            }
            fn configuration_changed(&mut self) {
                self.0 = 0;
            }
            fn request_idr(&mut self) -> bool {
                self.0 == 2
            }
        }
        let mut d = Displays {
            first: Count(0),
            second: None,
            right: false,
        };
        assert!(d.select_display(true).is_err());
        d.second = Some(Count(0));
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                d.frame(&[1]).await.unwrap();
                d.select_display(true).unwrap();
                d.frame_timed(&[2], 1).await.unwrap();
            });
        assert_eq!(d.first.0, 1);
        assert!(d.request_idr());
        d.configuration_changed();
        assert!(!d.request_idr());
        assert!(d.panel().is_none());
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
