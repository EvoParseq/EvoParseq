//! Shared negotiated access-unit validation, A/V alignment and backpressure.
use crate::video_stream::Inspector;
use anyhow::{Context, Result};
use evoparseq_core::session::VideoSink;
use std::{
    sync::{atomic::Ordering, Arc},
    time::Instant,
};
pub(crate) struct Displays<T> {
    pub(crate) outputs: [T; 3],
    pub(crate) index: usize,
}
impl<T: VideoSink> VideoSink for Displays<T> {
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
pub struct Video<S, R, B> {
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
                return Err(anyhow::Error::new(evoparseq_core::h264::MissingAv1Start {
                    key: idr,
                    sequence: parameters,
                })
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

impl<S, R, B> Video<S, R, B> {
    pub fn new(
        codec: evoparseq_core::config::VideoCodec,
        panel: Arc<evoparseq_core::control::Panel>,
        submit: S,
        request: R,
        rebuild: B,
    ) -> Self {
        Self {
            submit,
            request,
            rebuild,
            inspector: Default::default(),
            av1: Default::default(),
            codec,
            need_sequence: true,
            panel: Some(panel),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn av1_resize_does_not_submit_stale_deltas_or_block_other_outputs() {
        let submitted = std::cell::Cell::new([0; 3]);
        let counts = &submitted;
        let mut displays = Displays {
            index: 0,
            outputs: std::array::from_fn(|index| Video {
                submit: move |_: &[u8], _: crate::video_stream::PacketInfo, _: Option<Instant>| {
                    let mut frames = counts.get();
                    frames[index] += 1;
                    counts.set(frames);
                    true
                },
                request: || false,
                rebuild: || (),
                inspector: Inspector::default(),
                av1: Default::default(),
                codec: evoparseq_core::config::VideoCodec::Av1,
                need_sequence: true,
                panel: None,
            }),
        };
        let key = [10, 1, 0, 26, 1, 16, 34, 2, 0x80, 1, 34, 2, 0xe0, 2];
        let delta = [50, 1, 48];
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                for _ in 0..3 {
                    displays.configuration_changed();
                    displays.select_display(1).unwrap();
                    assert!(displays.frame(&key).await.unwrap());
                    displays.select_display(0).unwrap();
                    let error = displays.frame(&delta).await.unwrap_err();
                    let missing = error
                        .downcast_ref::<evoparseq_core::h264::MissingAv1Start>()
                        .unwrap();
                    assert!(!missing.key && !missing.sequence);
                    displays.select_display(1).unwrap();
                    assert!(displays.frame(&delta).await.unwrap());
                    displays.select_display(0).unwrap();
                    assert!(displays.frame(&key).await.unwrap());
                    assert!(displays.frame(&delta).await.unwrap());
                }
            });
        assert_eq!(submitted.get(), [6, 6, 0]);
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
}
