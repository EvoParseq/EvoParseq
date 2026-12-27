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
    outputs: [T; 3],
    index: usize,
}
impl<T: session::VideoSink> session::VideoSink for Displays<T> {
    fn panel(&self) -> Option<Arc<evoparseq_core::control::Panel>> {
        self.outputs[0].panel()
    }
    fn select_display(&mut self, index: usize) -> Result<()> {
        anyhow::ensure!(index < self.outputs.len(), "unexpected video output");
        self.index = index;
        Ok(())
    }
    fn configuration_changed(&mut self) {
        for s in &mut self.outputs {
            s.configuration_changed();
        }
    }
    async fn frame(&mut self, b: &[u8]) -> Result<bool> {
        self.frame_timed(b, 0).await
    }
    async fn frame_timed(&mut self, b: &[u8], at: u64) -> Result<bool> {
        self.outputs[self.index].frame_timed(b, at).await
    }
    fn request_idr(&mut self) -> bool {
        let mut requested = false;
        for s in &mut self.outputs {
            requested |= s.request_idr();
        }
        requested
    }
}
#[derive(Default)]
struct Output {
    current: std::cell::RefCell<Option<Pipeline>>,
    retiring: std::cell::RefCell<Option<Pipeline>>,
    key: std::cell::Cell<bool>,
}
impl Output {
    fn sync(&self, window: Option<&Arc<Window>>) -> Result<()> {
        if self
            .retiring
            .borrow()
            .as_ref()
            .is_some_and(|p| p.snapshot().resources_released)
        {
            self.retiring.take();
        }
        let mut current = self.current.borrow_mut();
        if let Some(window) = window {
            if current.is_none() && self.retiring.borrow().is_none() {
                *current = Some(Pipeline::start(
                    window.clone(),
                    crate::video_output::DisplayCatchUpPolicy::Fixed,
                ));
                self.key.set(true);
            }
            if let Some(stage) = current.as_ref().and_then(Pipeline::failure) {
                anyhow::bail!("{}", crate::presentation::video_error(stage));
            }
        } else if let Some(old) = current.take() {
            old.stop();
            self.retiring.replace(Some(old));
        }
        Ok(())
    }
}
fn sink<'a>(
    pipeline: Option<&'a Pipeline>,
    extra: Option<&'a Output>,
    codec: evoparseq_core::config::VideoCodec,
    panel: Arc<evoparseq_core::control::Panel>,
) -> impl session::VideoSink + 'a {
    Video::new(
        codec,
        panel,
        move |bytes: &[u8], info, at| {
            if let Some(p) = pipeline {
                return p.submit_at(bytes, info, at);
            }
            extra
                .unwrap()
                .current
                .borrow()
                .as_ref()
                .is_none_or(|p| p.submit_at(bytes, info, at))
        },
        move || {
            if let Some(p) = pipeline {
                return p.take_keyframe_request().is_some();
            }
            let slot = extra.unwrap();
            slot.key.replace(false)
                || slot
                    .current
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| p.take_keyframe_request().is_some())
        },
        move || {
            if let Some(p) = pipeline {
                p.encoder_rebuilt()
            } else if let Some(p) = extra.unwrap().current.borrow().as_ref() {
                p.encoder_rebuilt()
            }
        },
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
    let others: [Output; 2] = Default::default();
    let start = Instant::now();
    let result=runtime.block_on(async{
 let mut count=0;
 let mut video=Displays{outputs:std::array::from_fn(|i|sink((i==0).then_some(&pipeline),i.checked_sub(1).map(|j|&others[j]),settings.video.codec,window.panel.clone())),index:0};
        let stop=async {
            if window.closing.load(Ordering::Acquire){return Ok(())}
            let mut tick=tokio::time::interval(Duration::from_millis(50));let mut reported=false;let mut uncovered=false;let mut last=Instant::now();let mut cursor=None;let mut dimensions=None;
            loop{tick.tick().await;
                if window.closing.load(Ordering::Acquire){return Ok(())}
                let shape=window.panel.stats.lock().unwrap().as_ref().map(|s|crate::session_controls::cursor_signature(s,window.panel.cursor_ack.load(Ordering::Acquire)));
let next=window.group_size();
 if next!=count{window.update_group();count=next;}
 for (i,p) in others.iter().enumerate(){p.sync(if i+1<count{window.companions[i].get()}else{None})?;}
 if shape!=cursor {cursor=shape;window.refresh_cursor();for w in window.companions.iter().filter_map(|s|s.get()){w.refresh_cursor();}}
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
    for p in &others {
        p.sync(None)?;
    }
    // Keep the HWND alive until the existing graphics worker has dropped its
    // decoder/renderer. This uses the same lifecycle cadence, never the hot path.
    runtime.block_on(async {
        while !pipeline.snapshot().resources_released
            || others.iter().any(|o| {
                o.retiring
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| !p.snapshot().resources_released)
            })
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
    fn readding_an_output_requires_a_fresh_decoder_and_keyframe() {
        use session::VideoSink;
        let window = Window::create_native().unwrap();
        let other = Output::default();
        let mut video = sink(None, Some(&other), Default::default(), window.panel.clone());
        assert!(!video.request_idr());
        for _ in 0..2 {
            other.sync(Some(&window)).unwrap();
            assert!(video.request_idr());
            other.sync(Some(&window)).unwrap();
            assert!(!other.key.get());
            video.configuration_changed();
            other.sync(None).unwrap();
            assert!(other.current.borrow().is_none());
            let deadline = Instant::now() + Duration::from_secs(5);
            while other.retiring.borrow().is_some() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
                other.sync(None).unwrap();
            }
        }
        window.close();
    }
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
            outputs: [Count(0), Count(0), Count(0)],
            index: 0,
        };
        assert!(d.select_display(3).is_err());
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                d.frame(&[1]).await.unwrap();
                d.select_display(2).unwrap();
                d.frame_timed(&[2], 1).await.unwrap();
            });
        assert_eq!(d.outputs[0].0, 1);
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
