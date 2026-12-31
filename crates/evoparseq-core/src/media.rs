//! One bounded handoff between a thread-affine platform source and the network.
//! Static dispatch keeps policy testable without a second queue or runtime.
use crate::control::{LiveVideo, VideoStatus};
use anyhow::Result;
#[derive(Debug)]
pub struct ReconfigurationLost;
impl std::fmt::Display for ReconfigurationLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("video configuration failed and previous capture could not be restored")
    }
}
impl std::error::Error for ReconfigurationLost {}
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};

pub trait Source {
    /// Changes when capture/encoding resources are replaced without a new
    /// negotiated format (for example after a display topology transition).
    fn epoch(&self) -> u32 {
        0
    }
    fn timestamp_us(&self) -> Option<u64> {
        None
    }
    fn poll(&mut self) -> Result<Option<Vec<u8>>>;
    fn drain_picture(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn request_keyframe(&self) -> Result<()>;
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()>;
    fn configure(&mut self, _: LiveVideo) -> Result<()> {
        anyhow::bail!("live video configuration unsupported")
    }
    fn slice_rows(&self) -> u32 {
        0
    }
}
#[derive(Debug)]
pub struct Frame {
    pub output_index: usize,
    pub ready_at: Option<std::time::Instant>,
    pub timestamp_us: Option<u64>,
    pub bytes: Vec<u8>,
    pub configuration: Option<LiveVideo>,
    pub generation: u32,
}
#[derive(Default)]
pub struct Configuration {
    desired: std::sync::Mutex<VideoStatus>,
    dirty: AtomicBool,
}
impl Configuration {
    pub fn request(&self, value: LiveVideo) -> Result<()> {
        value.validate()?;
        let mut state = self.desired.lock().unwrap();
        anyhow::ensure!(
            state.applied.is_none_or(|v| (
                v.video.evohevc,
                v.video.codec,
                v.video.hdr,
                v.video.ten_bit,
                v.video.full_chroma
            ) == (
                value.video.evohevc,
                value.video.codec,
                value.video.hdr,
                value.video.ten_bit,
                value.video.full_chroma
            )),
            "codec change requires reconnect"
        );
        if state.requested != Some(value) {
            state.requested = Some(value);
            state.rejected = false;
            state.pending = true;
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }
    pub fn status(&self) -> VideoStatus {
        *self.desired.lock().unwrap()
    }
    fn complete(&self, requested: LiveVideo, applied: Option<LiveVideo>) {
        let mut status = self.desired.lock().unwrap();
        if let Some(applied) = applied {
            status.applied = Some(applied);
        }
        if status.requested == Some(requested) {
            status.rejected = applied.is_none();
            status.pending = false;
        }
    }
}
#[derive(Default)]
pub struct Meters {
    #[cfg(all(windows, feature = "devices"))]
    pub(crate) driver_pointer: std::sync::Mutex<Option<crate::vdd::Pointer>>,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) capture_spacing_us: AtomicU32,
    pub fixed_fps: AtomicBool,
    pub av1_full: AtomicBool,
    #[cfg(all(windows, feature = "native-encoders"))]
    pub(crate) amf_hevc_full: AtomicBool,
    #[cfg(all(windows, feature = "native-encoders"))]
    pub(crate) amf_avc_full: AtomicBool,
    pub cursor_composition: std::sync::atomic::AtomicU8,
    pub cursor_changed: tokio::sync::Notify,
    pub slice_rows: AtomicU32,
    pub encoder: Option<crate::connection_settings::GpuPreference>,
    pub active_gpu: std::sync::Mutex<Option<u64>>,
    pub companions: std::sync::Mutex<Vec<Arc<Meters>>>,
    pub pointer_output: std::sync::atomic::AtomicU8,
    pub requested_group: std::sync::atomic::AtomicU8,
    pub output: std::sync::Mutex<Option<[i32; 4]>>,
    pub desired: std::sync::atomic::AtomicU8,
    pub active: std::sync::atomic::AtomicU8,
    pub capture_progress: CaptureProgress,
    pub capture: AtomicU32,
    pub encode: AtomicU32,
    pub acquire_peak: AtomicU32,
    pub prepare_peak: AtomicU32,
    pub encode_peak: AtomicU32,
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
impl Meters {
    pub(crate) fn record_encode(&self, us: u32) {
        self.encode.store(us, Ordering::Relaxed);
        self.encode_peak.fetch_max(us, Ordering::Relaxed);
    }
    // At most one outstanding hint. It describes the next capture, not
    // cumulative delay. A generation change cancels any old hint.
    pub(crate) fn suggest_spacing(&self, extra: u32) {
        if extra != 0 {
            self.capture_spacing_us.fetch_max(extra, Ordering::Relaxed);
        }
    }
    pub(crate) fn take_spacing(&self) -> u32 {
        self.capture_spacing_us.swap(0, Ordering::Relaxed)
    }
}
#[test]
fn spacing_hints_coalesce_without_erasure_or_delay_accumulation() {
    let meters = Meters::default();
    for extra in [1000, 4000, 3000, 0] {
        meters.suggest_spacing(extra);
    }
    assert_eq!(meters.take_spacing(), 4000);
    assert_eq!(meters.take_spacing(), 0);
}
impl Meters {
    pub fn set_cursor_composition(&self, value: u8) {
        if self.cursor_composition.load(Ordering::Relaxed) != value
            && self.cursor_composition.swap(value, Ordering::Release) != value
        {
            self.cursor_changed.notify_one();
        }
    }
}
/// Diagnostic state changes only during open/first capture and DXGI waits.
#[derive(Default)]
pub struct CaptureProgress {
    stage: std::sync::atomic::AtomicU8,
    timeouts: AtomicU32,
}
impl CaptureProgress {
    pub fn preparing(&self) {
        self.stage.store(0, Ordering::Relaxed);
        self.timeouts.store(0, Ordering::Relaxed);
    }
    pub fn waiting(&self) {
        self.stage.store(1, Ordering::Relaxed);
    }
    pub fn captured(&self) {
        self.stage.store(2, Ordering::Relaxed);
    }
    pub fn timeout(&self) {
        self.timeouts.fetch_add(1, Ordering::Relaxed);
    }
    pub fn snapshot(&self) -> crate::control::CaptureHealth {
        use crate::control::CaptureStage;
        crate::control::CaptureHealth {
            stage: match self.stage.load(Ordering::Relaxed) {
                1 => CaptureStage::WaitingDesktop,
                2 => CaptureStage::Captured,
                _ => CaptureStage::Preparing,
            },
            timeouts: self.timeouts.load(Ordering::Relaxed),
        }
    }
}
pub struct Worker {
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) extra: Vec<Worker>,
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) continuation: Option<usize>,
    #[cfg(any(feature = "host-capture", test))]
    generations: [u32; 3],
    #[cfg(any(feature = "host-capture", test))]
    combined: u32,
    #[cfg(any(test, all(feature = "host-capture", feature = "devices")))]
    group_mode: Option<u8>,
    pub spectator: Option<tokio::sync::watch::Receiver<bool>>,
    pub host_probe: Option<bool>,
    pub permissions: crate::control::Permissions,
    pub meters: Arc<Meters>,
    pub frames: tokio::sync::mpsc::Receiver<Result<Frame>>,
    pub configuration: Arc<Configuration>,
    pub force: Arc<AtomicBool>,
    pub bitrate: Arc<AtomicU32>,
    thread: Option<std::thread::JoinHandle<()>>,
}
fn wait_for_space<T>(runtime: &tokio::runtime::Handle, tx: &tokio::sync::mpsc::Sender<T>) -> bool {
    runtime.block_on(tx.reserve()).is_ok() && !tx.is_closed()
}
#[test]
fn full_slot_wakes_on_consume_or_close() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for close in [true, false] {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(1).unwrap();
        let handle = rt.handle().clone();
        let join = std::thread::spawn(move || {
            let available = wait_for_space(&handle, &tx);
            if available {
                tx.try_send(2).unwrap();
            }
            available
        });
        if close {
            rx.close();
        } else {
            assert_eq!(rx.blocking_recv(), Some(1));
        }
        assert_eq!(join.join().unwrap(), !close);
        if !close {
            assert_eq!(rx.blocking_recv(), Some(2));
        }
    }
}
#[cfg(any(feature = "host-capture", test))]
impl Worker {
    #[cfg(any(test, all(feature = "host-capture", feature = "devices")))]
    pub(crate) fn resize_group(
        &mut self,
        mode: u8,
        video: crate::config::Video,
        rate: u32,
        mut open: impl FnMut(crate::config::Stream) -> Self,
    ) {
        let count = crate::control::display_count(mode) - 1;
        // Called on every idle turn. Preserve an unchanged group, but reset the
        // reference epoch even for a same-size explicit display mode change.
        let previous = self.group_mode.replace(mode);
        if self.extra.len() == count && previous.is_none_or(|old| old == mode) {
            return;
        }
        self.extra.truncate(count);
        while self.extra.len() < count {
            self.extra.push(open(crate::config::Stream {
                display: 2,
                video,
                slice_rows: self.meters.slice_rows.load(Ordering::Relaxed),
                encoder: self.meters.encoder.clone(),
                port_mapping: false,
            }));
        }
        if usize::from(self.meters.pointer_output.load(Ordering::Acquire)) > count {
            self.meters.pointer_output.store(0, Ordering::Release);
        }
        self.generations.fill(0);
        self.combined = self.combined.wrapping_add(1);
        self.continuation = None;
        *self.meters.companions.lock().unwrap() =
            self.extra.iter().map(|w| w.meters.clone()).collect();
        self.set_fixed_fps(self.meters.fixed_fps.load(Ordering::Acquire));
        self.set_rate(rate);
        self.refresh_all();
    }
    pub(crate) fn set_fixed_fps(&self, fixed: bool) {
        for w in std::iter::once(self).chain(&self.extra) {
            w.meters.fixed_fps.store(fixed, Ordering::Release);
        }
    }
    pub(crate) fn set_rate(&self, rate: u32) {
        let each = (rate / (1 + self.extra.len() as u32)).max(1);
        for w in std::iter::once(self).chain(&self.extra) {
            w.bitrate.store(each, Ordering::Relaxed);
        }
    }
    pub(crate) fn refresh_all(&self) {
        self.force.store(true, Ordering::Release);
        for w in &self.extra {
            if self.meters.av1_full.load(Ordering::Acquire) {
                w.meters.av1_full.store(true, Ordering::Release);
            }
            w.force.store(true, Ordering::Release);
        }
    }
    pub(crate) async fn receive(&mut self) -> Option<Result<Frame>> {
        let (index, next) = if let Some(i) = self.continuation {
            let stream = if i == 0 {
                &mut self.frames
            } else {
                &mut self.extra[i - 1].frames
            };
            (i, stream.recv().await)
        } else {
            match self.extra.as_mut_slice() {
                [] => (0, self.frames.recv().await),
                [b] => tokio::select! {a=self.frames.recv()=>(0,a),b=b.frames.recv()=>(1,b)},
                [b, c] => {
                    tokio::select! {a=self.frames.recv()=>(0,a),b=b.frames.recv()=>(1,b),c=c.frames.recv()=>(2,c)}
                }
                _ => unreachable!("three display limit"),
            }
        };
        let mut frame = match next? {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };

        self.continuation = matches!(
            crate::subframe::flags(&frame.bytes),
            Ok(Some((_, false, _)))
        )
        .then_some(index);
        if self.extra.is_empty() && self.combined == self.generations[0] {
            self.combined = frame.generation;
            self.generations[0] = frame.generation;
        } else if self.generations[index] != frame.generation {
            self.generations[index] = frame.generation;
            self.combined = self.combined.wrapping_add(1);
            self.refresh_all();
        }
        frame.output_index = index;
        frame.generation = self.combined;
        Some(Ok(frame))
    }
}
impl Worker {
    pub fn spawn<S: Source + 'static>(open: impl FnOnce() -> Result<S> + Send + 'static) -> Self {
        Self::spawn_config(open, None)
    }
    pub fn spawn_config<S: Source + 'static>(
        open: impl FnOnce() -> Result<S> + Send + 'static,
        initial: Option<LiveVideo>,
    ) -> Self {
        let (tx, frames) = tokio::sync::mpsc::channel(1);
        let force = Arc::new(AtomicBool::new(false));
        let bitrate = Arc::new(AtomicU32::new(0));
        let worker_bitrate = bitrate.clone();
        // Only fixed-QP full pictures. A subframe producer must drain all
        // pieces without interposing another wait between slices.
        let runtime = initial
            .filter(|v| v.video.evohevc)
            .and_then(|_| tokio::runtime::Handle::try_current().ok());
        let worker_force = force.clone();
        let configuration = Arc::new(Configuration::default());
        let requested = configuration.clone();
        let thread = std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                // Construction and destruction both occur on the media thread;
                // the source itself does not need Send or an unsafe Send impl.
                use crate::diagnostics::MediaStage;
                use anyhow::Context as _;
                let mut source = open().context(MediaStage("capture_open"))?;
                let mut epoch = source.epoch();
                let mut current = initial.map(|mut value| {
                    value.slice_rows = source.slice_rows();
                    value
                });
                let mut generation = 0u32;
                if let Some(initial) = initial {
                    let mut status = requested.desired.lock().unwrap();
                    status.requested.get_or_insert(initial);
                    status.applied = current;
                    status.rejected = false;
                }
                while !tx.is_closed() {
                    // One producer. Once space is available no competing
                    // sender can take it. Channel closure wakes shutdown.
                    if runtime
                        .as_ref()
                        .is_some_and(|rt| tx.capacity() == 0 && !wait_for_space(rt, &tx))
                    {
                        return Ok(());
                    }
                    if requested.dirty.swap(false, Ordering::Acquire) {
                        if let Some(next) = requested.status().requested {
                            if current != Some(next) {
                                match source.configure(next) {
                                    Ok(()) => {
                                        if epoch != source.epoch()
                                            || current.is_none_or(|old| {
                                                (
                                                    old.video.width,
                                                    old.video.height,
                                                    old.video.fps,
                                                    old.slice_rows,
                                                ) != (
                                                    next.video.width,
                                                    next.video.height,
                                                    next.video.fps,
                                                    next.slice_rows,
                                                )
                                            })
                                        {
                                            generation = generation.wrapping_add(1);
                                            source
                                                .request_keyframe()
                                                .context(MediaStage("capture_keyframe"))?;
                                        }
                                        epoch = source.epoch();
                                        current = Some(LiveVideo {
                                            slice_rows: source.slice_rows(),
                                            ..next
                                        });
                                        requested.complete(next, current);
                                    }
                                    Err(error) => {
                                        if error.is::<ReconfigurationLost>() {
                                            return Err(error);
                                        }
                                        requested.complete(next, None);
                                        log::warn!(target:crate::diagnostics::TARGET,"video_configuration=rejected previous_stream=retained");
                                    }
                                }
                            } else {
                                requested.complete(next, current);
                            }
                        }
                    }
                    let rate = worker_bitrate.swap(0, Ordering::Relaxed);
                    if rate > 0 {
                        source
                            .set_bitrate(rate)
                            .context(MediaStage("capture_bitrate"))?;
                    }
                    if worker_force.swap(false, Ordering::Acquire) {
                        source
                            .request_keyframe()
                            .context(MediaStage("capture_keyframe"))?;
                    }
                    if epoch != source.epoch() {
                        epoch = source.epoch();
                        generation = generation.wrapping_add(1);
                        source
                            .request_keyframe()
                            .context(MediaStage("capture_keyframe"))?;
                    }
                    let mut piece = source.poll().context(MediaStage("capture_poll"))?;
                    while let Some(bytes) = piece {
                        if tx
                            .blocking_send(Ok(Frame {
                                ready_at: (runtime.is_some() && log::log_enabled!(target:crate::diagnostics::TARGET,log::Level::Info)).then(std::time::Instant::now),
                                output_index: 0,
                                timestamp_us: source.timestamp_us(),
                                bytes,
                                configuration: current,
                                generation,
                            }))
                            .is_err()
                        {
                            return Ok(());
                        }
                        piece = source
                            .drain_picture()
                            .context(MediaStage("capture_drain"))?;
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                let _ = tx.blocking_send(Err(error));
            }
        });
        Self {
            #[cfg(any(feature = "host-capture", test))]
            extra: Vec::new(),
            #[cfg(any(feature = "host-capture", test))]
            continuation: None,
            #[cfg(any(feature = "host-capture", test))]
            generations: [0; 3],
            #[cfg(any(feature = "host-capture", test))]
            combined: 0,
            #[cfg(any(test, all(feature = "host-capture", feature = "devices")))]
            group_mode: None,
            host_probe: None,
            spectator: None,
            permissions: Default::default(),
            meters: Default::default(),
            frames,
            configuration,
            force,
            bitrate,
            thread: Some(thread),
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // Channel closure is the single shutdown signal for both poll and reserve.
        // Close before join, including when a network future is cancelled.
        // This releases a producer blocked on the one-slot handoff.
        self.frames.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cursor_composition_changes_coalesce_without_per_frame_wakes() {
        use futures_util::FutureExt;
        let meters = Meters::default();
        assert!(meters.cursor_changed.notified().now_or_never().is_none());
        meters.set_cursor_composition(1);
        assert_eq!(meters.cursor_changed.notified().now_or_never(), Some(()));
        for _ in 0..144 {
            meters.set_cursor_composition(1);
        }
        assert!(meters.cursor_changed.notified().now_or_never().is_none());
        meters.set_cursor_composition(2);
        meters.set_cursor_composition(0);
        assert_eq!(meters.cursor_composition.load(Ordering::Acquire), 0);
        assert_eq!(meters.cursor_changed.notified().now_or_never(), Some(()));
        assert!(meters.cursor_changed.notified().now_or_never().is_none());
    }
    #[test]
    fn encode_samples_keep_a_window_peak_and_a_latest_value() {
        let m = Meters::default();
        for n in [900, 1500, 800] {
            m.record_encode(n);
        }
        assert_eq!(m.encode.load(Ordering::Relaxed), 800);
        assert_eq!(m.encode_peak.swap(0, Ordering::Relaxed), 1500);
        m.record_encode(250);
        assert_eq!(m.encode_peak.load(Ordering::Relaxed), 250);
    }
    #[test]
    fn first_frame_progress_distinguishes_dxgi_waits_and_capture_recovery() {
        use crate::control::CaptureStage;
        let progress = CaptureProgress::default();
        assert_eq!(progress.snapshot().stage, CaptureStage::Preparing);
        progress.waiting();
        progress.timeout();
        progress.timeout();
        assert_eq!(
            progress.snapshot(),
            crate::control::CaptureHealth {
                stage: CaptureStage::WaitingDesktop,
                timeouts: 2
            }
        );
        progress.captured();
        progress.timeout();
        assert_eq!(
            progress.snapshot(),
            crate::control::CaptureHealth {
                stage: CaptureStage::Captured,
                timeouts: 3
            }
        );
        progress.preparing();
        assert_eq!(
            progress.snapshot(),
            crate::control::CaptureHealth {
                stage: CaptureStage::Preparing,
                timeouts: 0
            }
        );
    }
    struct Restarting {
        epoch: u32,
        commands: std::sync::mpsc::Receiver<bool>,
        idrs: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Source for Restarting {
        fn epoch(&self) -> u32 {
            self.epoch
        }
        fn poll(&mut self) -> Result<Option<Vec<u8>>> {
            match self
                .commands
                .recv_timeout(std::time::Duration::from_millis(5))
            {
                Ok(true) => {
                    self.epoch = self.epoch.wrapping_add(1);
                    Ok(None)
                }
                Ok(false) => Ok(Some(vec![1])),
                Err(_) => Ok(None),
            }
        }
        fn request_keyframe(&self) -> Result<()> {
            self.idrs.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            Ok(())
        }
        fn configure(&mut self, _: LiveVideo) -> Result<()> {
            self.epoch = self.epoch.wrapping_add(1);
            anyhow::bail!("rejected mode restored with new capture resources")
        }
    }
    #[tokio::test]
    async fn recovered_capture_and_rejected_mode_rollback_start_new_reference_generations() {
        let (tx, commands) = std::sync::mpsc::channel();
        let idrs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = Restarting {
            epoch: u32::MAX,
            commands,
            idrs: idrs.clone(),
        };
        let initial = LiveVideo::default();
        let mut worker = Worker::spawn_config(move || Ok(source), Some(initial));
        tx.send(false).unwrap();
        assert_eq!(worker.frames.recv().await.unwrap().unwrap().generation, 0);
        tx.send(true).unwrap();
        tx.send(false).unwrap();
        assert_eq!(worker.frames.recv().await.unwrap().unwrap().generation, 1);
        assert_eq!(idrs.load(Ordering::Relaxed), 1);
        let next = LiveVideo {
            video: crate::config::Video {
                fps: 120,
                ..initial.video
            },
            ..initial
        };
        worker.configuration.request(next).unwrap();
        wait_status(&worker, |s| s.rejected).await;
        tx.send(false).unwrap();
        let frame = worker.frames.recv().await.unwrap().unwrap();
        assert_eq!(frame.generation, 2);
        assert_eq!(frame.configuration, Some(initial));
        assert_eq!(idrs.load(Ordering::Relaxed), 2);
    }
    struct Configurable {
        frames: std::sync::mpsc::Receiver<Vec<u8>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        dropped: Arc<AtomicBool>,
        rows: u32,
    }
    impl Drop for Configurable {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }
    impl Source for Configurable {
        fn poll(&mut self) -> Result<Option<Vec<u8>>> {
            Ok(self
                .frames
                .recv_timeout(std::time::Duration::from_millis(5))
                .ok())
        }
        fn request_keyframe(&self) -> Result<()> {
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            Ok(())
        }
        fn slice_rows(&self) -> u32 {
            self.rows
        }
        fn configure(&mut self, value: LiveVideo) -> Result<()> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if value.video.width == 1280 {
                anyhow::bail!("synthetic rejected mode");
            }
            if value.video.width == 2560 {
                return Err(ReconfigurationLost.into());
            }
            self.rows = value.slice_rows.min(2);
            Ok(())
        }
    }
    async fn wait_status(worker: &Worker, done: impl Fn(VideoStatus) -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !done(worker.configuration.status()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn early_configuration_format_generations_rejection_and_fatal_cleanup() {
        let (ready, begin) = std::sync::mpsc::channel();
        let (tx, frames) = std::sync::mpsc::channel();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let source = Configurable {
            frames,
            calls: calls.clone(),
            dropped: dropped.clone(),
            rows: 0,
        };
        let initial = LiveVideo::default();
        let mut worker = Worker::spawn_config(
            move || {
                begin.recv()?;
                Ok(source)
            },
            Some(initial),
        );
        let next = LiveVideo {
            video: crate::config::Video {
                fps: 30,
                ..initial.video
            },
            slice_rows: 4,
        };
        worker.configuration.request(next).unwrap();
        ready.send(()).unwrap();
        let applied = LiveVideo {
            slice_rows: 2,
            ..next
        };
        wait_status(&worker, |s| s.applied == Some(applied)).await;
        tx.send(vec![1]).unwrap();
        let frame = worker.frames.recv().await.unwrap().unwrap();
        assert_eq!(frame.configuration, Some(applied));
        assert_eq!(frame.generation, 1);
        // Repeated packets are idempotent even when the MFT reports a different
        // accepted slice size. A settings ACK must not trigger encoder loops.
        worker.configuration.request(next).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let rate = LiveVideo {
            video: crate::config::Video {
                bitrate: 10_000_000,
                ..applied.video
            },
            ..applied
        };
        worker.configuration.request(rate).unwrap();
        wait_status(&worker, |s| s.applied == Some(rate)).await;
        tx.send(vec![2]).unwrap();
        let frame = worker.frames.recv().await.unwrap().unwrap();
        assert_eq!(frame.generation, 1);
        assert_eq!(frame.configuration, Some(rate));
        let reject = LiveVideo {
            video: crate::config::Video {
                width: 1280,
                ..rate.video
            },
            ..rate
        };
        worker.configuration.request(reject).unwrap();
        wait_status(&worker, |s| s.rejected).await;
        tx.send(vec![3]).unwrap();
        let frame = worker.frames.recv().await.unwrap().unwrap();
        assert_eq!(frame.configuration, Some(rate));
        assert_eq!(frame.generation, 1);
        let fatal = LiveVideo {
            video: crate::config::Video {
                width: 2560,
                ..rate.video
            },
            ..rate
        };
        worker.configuration.request(fatal).unwrap();
        assert!(worker
            .frames
            .recv()
            .await
            .unwrap()
            .unwrap_err()
            .is::<ReconfigurationLost>());
        drop(worker);
        assert!(dropped.load(Ordering::Relaxed));
    }
    struct Saturating {
        produced: Arc<std::sync::atomic::AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }
    impl Source for Saturating {
        fn poll(&mut self) -> Result<Option<Vec<u8>>> {
            self.produced.fetch_add(1, Ordering::Relaxed);
            Ok(Some(vec![1]))
        }
        fn request_keyframe(&self) -> Result<()> {
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            Ok(())
        }
    }
    impl Drop for Saturating {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }
    #[tokio::test]
    async fn resizing_resets_each_reference_and_preserves_budget() {
        let create = || {
            let mut worker = Worker::spawn(|| {
                Ok(Saturating {
                    produced: Default::default(),
                    dropped: Default::default(),
                })
            });
            // Isolate rate commands from the background consumer.
            worker.bitrate = Default::default();
            worker
        };
        let mut group = create();
        assert_eq!(group.receive().await.unwrap().unwrap().output_index, 0);
        group.resize_group(0, Default::default(), 60_000_000, |_| panic!());
        group.generations[0] = 42;
        group.continuation = Some(0);
        let epoch = group.combined;
        group.resize_group(2, Default::default(), 60_000_000, |_| {
            panic!("single screen")
        });
        assert_eq!(group.combined, epoch.wrapping_add(1));
        assert_eq!(group.generations, [0; 3]);
        assert!(group.continuation.is_none());
        group.resize_group(2, Default::default(), 60_000_000, |_| panic!());
        assert_eq!(group.combined, epoch.wrapping_add(1));
        for (mode, n) in [(4, 2), (5, 3), (4, 2), (2, 1), (5, 3)] {
            let before = group.combined;
            group.generations.fill(7);
            group.meters.av1_full.store(true, Ordering::Relaxed);
            group.resize_group(mode, Default::default(), 60_000_000, |request| {
                assert_eq!(request.display, 2);
                assert!(!request.port_mapping);
                create()
            });
            group.resize_group(mode, Default::default(), 60_000_000, |_| {
                panic!("reopened unchanged display")
            });
            assert_eq!(group.generations, [0; 3]);
            assert_eq!(group.combined, before + 1);
            assert_eq!(group.meters.companions.lock().unwrap().len(), n - 1);
            for w in std::iter::once(&group).chain(&group.extra) {
                assert_eq!(w.bitrate.load(Ordering::Relaxed), 60_000_000 / n as u32);
                assert!(w.meters.av1_full.load(Ordering::Relaxed));
            }
            for index in 0..n {
                group.continuation = Some(index);
                let frame = group.receive().await.unwrap().unwrap();
                assert_eq!(frame.output_index, index);
                assert_eq!(frame.generation, before + 1);
            }
            assert!(group.receive().await.unwrap().unwrap().output_index < n);
        }
    }
    #[test]
    fn dropping_a_backpressured_worker_releases_thread_and_source() {
        let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let source = Saturating {
            produced: produced.clone(),
            dropped: dropped.clone(),
        };
        let worker = Worker::spawn(move || Ok(source));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while produced.load(Ordering::Relaxed) < 2 {
            assert!(std::time::Instant::now() < until);
            std::thread::yield_now();
        }
        drop(worker);
        assert!(dropped.load(Ordering::Relaxed));
        assert_eq!(produced.load(Ordering::Relaxed), 2);
    }
    #[tokio::test]
    async fn repeated_start_after_open_failure_resets_capture_and_frame_state() {
        for _ in 0..4 {
            let mut failed =
                Worker::spawn(|| -> Result<Saturating> { anyhow::bail!("test open failure") });
            assert!(failed.frames.recv().await.unwrap().is_err());
            drop(failed);
            let dropped = Arc::new(AtomicBool::new(false));
            let source = Saturating {
                produced: Default::default(),
                dropped: dropped.clone(),
            };
            let mut worker = Worker::spawn(move || Ok(source));
            assert_eq!(worker.frames.recv().await.unwrap().unwrap().generation, 0);
            assert_eq!(worker.meters.take_spacing(), 0);
            worker.meters.suggest_spacing(500);
            drop(worker);
            assert!(dropped.load(Ordering::Relaxed));
        }
    }
    #[tokio::test]
    async fn initialization_errors_cross_the_same_bounded_handoff() {
        let mut worker = Worker::spawn(|| -> Result<Saturating> {
            anyhow::bail!("synthetic initialization failure")
        });
        let error = worker.frames.recv().await.unwrap().unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::diagnostics::MediaStage>()
                .unwrap()
                .0,
            "capture_open"
        );
    }
}
