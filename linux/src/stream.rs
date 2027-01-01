//! The network worker only transfers compressed access units. Wayland and
//! Vulkan share one owner so swapchain waits cannot block DTLS or input.
use crate::{
    encoded::Video,
    gui::platform::{self, Window},
    network,
    video_stream::PacketInfo,
    video_vulkan::{self, Decoder},
};
use anyhow::{Context, Result, ensure};
use evoparseq_core::{config::Settings, connection_settings::GpuPreference, session};
use std::{
    os::fd::AsFd,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
#[path = "wayland.rs"]
pub(crate) mod wayland;

fn target<'a>(
    primary: &'a Window,
    index: usize,
    child: &'a Option<Arc<Window>>,
) -> Option<&'a Window> {
    if index == 0 {
        Some(primary)
    } else {
        child
            .as_deref()
            .filter(|w| !w.closing.load(Ordering::Acquire))
    }
}
pub(crate) fn sink(
    window: &Window,
    codec: evoparseq_core::config::VideoCodec,
) -> impl session::VideoSink + '_ {
    crate::encoded::Displays {
        outputs: std::array::from_fn(|i| output_sink(window, i, codec)),
        index: 0,
    }
}
fn initial_request(window: &Window, now: Instant) -> bool {
    if !window.initial_key.load(Ordering::Acquire) {
        return false;
    }
    let mut next = window.next_key.lock().unwrap();
    if next.is_some_and(|at| now < at) {
        return false;
    }
    *next = Some(now + Duration::from_secs(1));
    true
}
fn output_sink(
    window: &Window,
    index: usize,
    codec: evoparseq_core::config::VideoCodec,
) -> impl session::VideoSink + '_ {
    Video::new(
        codec,
        window.panel.clone(),
        move |bytes: &[u8], info: PacketInfo, at| {
            let child = window.child(index);
            let Some(window) = target(window, index, &child) else {
                // Retired or not attached. Returning false would force recovery
                // of every live output. The new surface requests its own IDR.
                return true;
            };
            let mut queue = window.frames.lock().unwrap();
            let mut buffer = queue.take_buffer();
            buffer.extend_from_slice(bytes);
            let accepted =
                queue.submit_native_codec(buffer, info.idr, info.parameters, 0, info.codec);
            if accepted {
                if index != 0 && info.idr {
                    window.initial_key.store(false, Ordering::Release);
                }
                queue.set_last_packet(0, info.picture);
                queue.schedule_last(at);
            }
            drop(queue);
            window.wake.notify_one();
            accepted
        },
        move || {
            let child = window.child(index);
            let Some(window) = target(window, index, &child) else {
                return false;
            };
            if index != 0 && initial_request(window, Instant::now()) {
                return true;
            }
            window
                .frames
                .lock()
                .unwrap()
                .take_keyframe_request(Instant::now())
                .is_some()
        },
        move || {
            let child = window.child(index);
            let Some(window) = target(window, index, &child) else {
                return;
            };
            window
                .frames
                .lock()
                .unwrap()
                .encoder_rebuilt(Instant::now());
            window.wake.notify_one();
        },
    )
}

fn dequeue(
    window: &Window,
    now: Instant,
    deadline: &mut Instant,
    acquire: Duration,
) -> Result<(Option<crate::video_output::Frame>, u64)> {
    let mut queue = window.frames.lock().unwrap();
    ensure!(queue.report.failure_stage.is_none(), "Video queue failed");
    let reset = queue.reset_generation;
    let (frame, wait) = queue.pop_scheduled(now, acquire);
    if let Some(wait) = wait {
        *deadline = (*deadline).min(now + wait);
    }
    Ok((frame, reset))
}
// A fence wait or submission can overlap a stream restart. Keep the queue
// unlocked across Vulkan calls and retire output from either kind of race.
fn submit_current(
    window: &Window,
    generation: u64,
    frame: crate::video_output::Frame,
    submit: impl FnOnce(&crate::video_output::Frame) -> Result<bool>,
) -> Result<(u64, bool)> {
    let current = generation == window.frames.lock().unwrap().reset_generation;
    let started = Instant::now();
    let submitted = current.then(|| submit(&frame)).transpose();
    let selected = match submitted {
        Ok(value) => value.unwrap_or(false),
        Err(error) => {
            window.frames.lock().unwrap().recycle(frame.bytes);
            return Err(error);
        }
    };
    let elapsed = started.elapsed();
    let mut queue = window.frames.lock().unwrap();
    // Decide only after the slot wait and decode submission. Packets may
    // arrive during either, and this lock is already held for accounting.
    let skip = selected && frame.picture && queue.should_skip_display();
    if current && generation == queue.reset_generation && frame.picture {
        queue.report.record_decoder_input(frame.bytes.len());
        queue.report.local_timing.decoder_service.record(elapsed);
        if selected && !frame.idr {
            queue.observe_submission(elapsed);
        }
        if skip {
            queue.report.display_updates_skipped += 1;
        }
    }
    queue.recycle(frame.bytes);
    let current = generation == queue.reset_generation;
    if current && frame.idr {
        queue.recovered(Instant::now());
    }
    Ok((
        queue.reset_generation,
        current && selected && frame.picture && !skip,
    ))
}

fn render_error(stage: &'static str, error: &anyhow::Error) {
    if !crate::event_log::enabled() {
        return;
    }
    crate::event_log::record("WARN", "linux_video_error", render_details(stage, error));
}
fn render_details(stage: &'static str, error: &anyhow::Error) -> serde_json::Value {
    let surface = error
        .downcast_ref::<wgpu::SurfaceError>()
        .map(|e| format!("{e:?}"));
    let status = error
        .downcast_ref::<video_vulkan::RejectedPicture>()
        .map(|r| r.0);
    let vk = error.downcast_ref::<ash::vk::Result>().map(|r| r.as_raw());
    let category = if error.is::<crate::video_profile::SurfaceFormat>() {
        "surface_format"
    } else {
        match stage {
            "decoder_preflight" => "decoder_setup",
            "hdr_surface" | "hdr_swapchain" | "hdr_wayland_description" => "hdr_output",
            "wayland_surface" | "wayland_swapchain" | "wayland_window" | "present"
            | "present_retry" => "presentation",
            _ if status.is_some() => "picture_status",
            _ => "video",
        }
    };
    serde_json::json!({"stage":stage,"category":category,"surface":surface,"picture_status":status,"vk_result":vk})
}

#[test]
fn render_diagnostics_keep_codes_without_driver_text() {
    let data = render_details(
        "poll",
        &anyhow::Error::new(video_vulkan::RejectedPicture(-3)).context("private"),
    );
    assert_eq!(data["picture_status"], -3);
    assert_eq!(data["category"], "picture_status");
    for (stage, category) in [
        ("decoder_preflight", "decoder_setup"),
        ("hdr_surface", "hdr_output"),
        ("hdr_swapchain", "hdr_output"),
        ("hdr_wayland_description", "hdr_output"),
        ("present", "presentation"),
    ] {
        let data = render_details(stage, &anyhow::anyhow!("private"));
        assert_eq!(data["category"], category);
        assert_eq!(data["stage"], stage);
    }
    assert_eq!(
        render_details("submit", &crate::video_profile::SurfaceFormat.into())["category"],
        "surface_format"
    );
    assert!(!data.to_string().contains("private"));
    assert_eq!(
        render_details("present", &wgpu::SurfaceError::Lost.into())["surface"],
        "Lost"
    );
    let lost = ash::vk::Result::ERROR_DEVICE_LOST;
    assert_eq!(
        render_details("wait", &lost.into())["vk_result"],
        lost.as_raw()
    );
    assert!(render_details("other", &anyhow::anyhow!("private"))["vk_result"].is_null());
}

// Do not turn timeouts, device loss or malformed input into an IDR loop.
fn decode_step<T>(
    window: &Window,
    generation: u64,
    stage: &'static str,
    result: Result<T>,
) -> Result<Option<T>> {
    let error = match result {
        Ok(value) => return Ok(Some(value)),
        Err(error) => error,
    };
    render_error(stage, &error);
    if error.is::<video_vulkan::RejectedPicture>() {
        let mut queue = window.frames.lock().unwrap();
        if queue.reset_generation != generation || queue.recover(Instant::now()) {
            return Ok(None);
        }
    }
    Err(error)
}

#[test]
fn repeated_rejections_do_not_extend_recovery_forever() {
    let window = Window::new(Default::default());
    for attempt in 0..4 {
        let generation = window.frames.lock().unwrap().reset_generation;
        let result = decode_step::<()>(
            &window,
            generation,
            "completion",
            Err(video_vulkan::RejectedPicture(-1).into()),
        );
        if attempt < 3 {
            assert!(result.unwrap().is_none())
        } else {
            assert!(result.unwrap_err().is::<video_vulkan::RejectedPicture>())
        }
    }
    assert!(
        queue_snapshot(&window, 0, Instant::now())
            .failure_stage
            .is_some()
    );
}
#[test]
fn rejected_picture_requests_one_key_and_ignores_stale_status() {
    let window = Window::new(Default::default());
    let mut queue = window.frames.lock().unwrap();
    assert!(queue.report.adaptive_display_catch_up);
    assert!(queue.submit_native_codec(vec![1], true, true, 0, crate::video_stream::Codec::Hevc));
    let generation = queue.reset_generation;
    drop(queue);
    let reject = || {
        decode_step::<()>(
            &window,
            generation,
            "test",
            Err(video_vulkan::RejectedPicture(-1).into()),
        )
    };
    assert!(reject().unwrap().is_none());
    assert!(reject().unwrap().is_none());
    let mut queue = window.frames.lock().unwrap();
    assert_eq!(queue.reset_generation, generation + 1);
    assert!(queue.report.waiting_for_idr);
    assert!(queue.take_keyframe_request(Instant::now()).is_some());
    assert!(queue.take_keyframe_request(Instant::now()).is_none());
    drop(queue);
    assert!(
        decode_step::<()>(&window, generation, "test", Err(anyhow::anyhow!("timeout"))).is_err()
    );
    assert_eq!(
        decode_step(&window, generation, "test", Ok(2)).unwrap(),
        Some(2)
    );
}

fn receive(
    window: &Window,
    settings: Settings,
    network: network::Settings,
    turn: network::Service,
) -> Result<()> {
    let keys = crate::identity::load_secure(&settings.identity)?;
    let reconnect = network.wifi_guard_enabled() && network.wifi_reconnect;
    let mut provider = turn.provider(network);
    let mut video = sink(window, settings.video.codec);
    let stop = async {
        window.stop.notified().await;
        Ok(())
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let _guard = if reconnect {
                if window.closing.load(Ordering::Acquire) {
                    return Ok(());
                }
                let guard = tokio::select! {
                    _ = window.stop.notified() => return Ok(()),
                    result = crate::bgscan::Guard::prepare() => result.unwrap_or_else(|_| {
                        crate::event_log::record("INFO", "linux_wifi_guard",
                            serde_json::json!({"status":"network_manager_unavailable"}));
                        None
                    })
                };
                window
                    .managed_wifi
                    .store(guard.is_some(), Ordering::Release);
                guard
            } else {
                None
            };
            if window.closing.load(Ordering::Acquire) {
                // A stop can race the preflight store above.
                window.managed_wifi.store(false, Ordering::Release);
                return Ok(());
            }
            session::receive_into_with_turn(keys, &settings, &mut video, stop, &mut provider).await
        })
}

type DisplayFd = tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>;

fn register_display(native: &wayland::Native) -> Result<DisplayFd> {
    let fd = native.connection.as_fd().try_clone_to_owned()?;
    // SAFETY: AsyncFd exclusively owns this duplicate for its entire
    // registration. The descriptor is never replaced or closed externally.
    let socket = unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)?
    };

    Ok(socket)
}

async fn wait_for_event(
    native: &wayland::Native,
    window: &Window,
    socket: &DisplayFd,
    busy: bool,
    deadline: Instant,
) -> Result<()> {
    let Some(guard) = native.connection.prepare_read() else {
        return Ok(());
    };
    tokio::select! {
        biased;
        ready=socket.readable()=>{
            let mut ready=ready?;
            ready.clear_ready();
            if let Err(error)=guard.read(){
                if !matches!(&error,wayland_client::backend::WaylandError::Io(e) if e.kind()==std::io::ErrorKind::WouldBlock){return Err(error.into());}
            }
        },
        _=tokio::task::yield_now(), if busy=>{},
        _=window.wake.notified(), if !busy=>{},
        _=tokio::time::sleep_until(deadline.into()), if !busy=>{},
    }
    Ok(())
}

fn queue_snapshot(window: &Window, decoded: u64, now: Instant) -> crate::video_output::Snapshot {
    let mut queue = window.frames.lock().unwrap();
    queue.report.frames_decoded = decoded;
    queue.check_recovery(now);
    queue.report.clone()
}
impl PlaybackStats {
    fn vulkan_sample(
        &self,
        catch_ups: u64,
        status: bool,
        timeline: bool,
        timeouts: u64,
        zero_copy: (bool, &str),
    ) -> serde_json::Value {
        serde_json::json!({
        "zero_copy_requested":zero_copy.0,"zero_copy_status":zero_copy.1,
        "catch_up_activations":catch_ups,
        "picture_status_supported":status,
        "timeline_sync":timeline,
        "acquire_timeouts":timeouts,
        "surface_recoveries":self.surface_recoveries
        })
    }
}

// Keep slot waits outside the compressed queue lock. Any of the three
// operations can retire an older submission and report its status.
// No second output queue: only remember whether the decoder's existing
// selection should be drawn at the next pump iteration.
#[derive(Default)]
struct Overlap {
    selected: bool,
    submitted: u64,
    busy: u64,
    held: u64,
    rejected: u64,
    submit_ns: u128,
    cooldown: u8,
}

fn lead(acquire: Duration, present: Duration) -> Duration {
    // Spend only existing audio slack; never advance the playout target.
    acquire
        .saturating_add((present / 4).min(Duration::from_micros(1500)))
        .min(Duration::from_millis(4))
}
struct DisplayWork {
    frame: Option<crate::video_output::Frame>,
    prepared: bool,
    generation: u64,
}
impl Overlap {
    fn next_work(
        &mut self,
        window: &Window,
        generation: u64,
        now: Instant,
        deadline: &mut Instant,
        credit: Duration,
    ) -> Result<DisplayWork> {
        if std::mem::take(&mut self.selected) {
            let queue = window.frames.lock().unwrap();
            ensure!(queue.report.failure_stage.is_none(), "Video queue failed");
            return Ok(DisplayWork {
                frame: None,
                prepared: queue.reset_generation == generation && !queue.stopped,
                generation: queue.reset_generation,
            });
        }
        let (frame, generation) = dequeue(window, now, deadline, credit)?;
        Ok(DisplayWork {
            frame,
            prepared: false,
            generation,
        })
    }
    fn record_submission(&mut self, cost: Duration, selected: bool) {
        self.submitted += 1;
        self.submit_ns += cost.as_nanos();
        if cost > Duration::from_millis(2) {
            self.cooldown = 30;
        }
        self.selected = selected;
    }
    fn sample(
        &mut self,
        data: &mut serde_json::Value,
        progress: &mut [u64; 4],
        fifo: &mut [u64; 3],
        times: &mut QueueTimes,
    ) {
        data["decode_overlap"] = self.report();
        self.submitted = 0;
        self.busy = 0;
        self.held = 0;
        self.rejected = 0;
        self.submit_ns = 0;
        let [done, completed, pending, unavailable] = std::mem::take(progress);
        data["acquire_decode"] = serde_json::json!({"already_done":done,"completed_during_acquire":completed,"still_pending":pending,"unavailable":unavailable});
        let [rendered, render_pending, decode_pending] = std::mem::take(fifo);
        data["before_fifo"] = serde_json::json!({"rendered":rendered,"render_pending":render_pending,"decode_pending":decode_pending});
        data["queue_overlap_average"] = times.report_and_reset();
    }
    fn report(&self) -> serde_json::Value {
        serde_json::json!({"submitted":self.submitted,"no_slot":self.busy,"scheduled":self.held,"rejected":self.rejected,
        "mean_submit_ms":(self.submitted>0).then(||self.submit_ns as f64/self.submitted as f64/1e6)})
    }
    fn advance(
        &mut self,
        decoder: &mut impl DecodeSlots,
        window: &Window,
        generation: u64,
        credit: Duration,
        times: &mut QueueTimes,
    ) -> Result<()> {
        if window.closing.load(Ordering::Acquire)
            || !window
                .frames
                .try_lock()
                .is_ok_and(|q| q.overlap_candidate(generation))
        {
            return Ok(());
        }
        // Never block the current present waiting for a decoder slot.
        if decoder.poll_slots()? == 0 {
            self.busy += 1;
            return Ok(());
        }
        let Ok(mut q) = window.frames.try_lock() else {
            return Ok(());
        };
        if !q.overlap_candidate(generation) {
            return Ok(());
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return Ok(());
        }
        let now = Instant::now();
        let (frame, wait) = q.pop_scheduled(now, credit);
        drop(q);
        let Some(frame) = frame else {
            self.held += u64::from(wait.is_some());
            return Ok(());
        };
        if crate::event_log::enabled() {
            times.pop(frame.queued_at, now);
        }
        let (next, selected) = submit_current(window, generation, frame, |frame| {
            decoder.submit_frame(frame)
        })?;
        self.record_submission(now.elapsed(), next == generation && selected);
        Ok(())
    }
}

#[test]
fn pending_display_is_consumed_once_and_invalidated_on_reset() {
    let w = Window::new(Default::default());
    let mut queue = w.frames.lock().unwrap();
    let g = queue.reset_generation;
    assert!(queue.submit_native_codec(vec![7], true, true, 0, crate::video_stream::Codec::Hevc));
    drop(queue);
    let now = Instant::now();
    let mut deadline = now + Duration::from_secs(1);
    let mut next = |state: &mut Overlap| state.next_work(&w, g, now, &mut deadline, Duration::ZERO);
    let mut state = Overlap::default();
    state.record_submission(Duration::from_millis(2), true);
    assert_eq!(state.cooldown, 0);
    let draw = next(&mut state).unwrap();
    assert!(draw.prepared && draw.frame.is_none());
    let work = next(&mut state).unwrap();
    assert!(!work.prepared);
    assert_eq!(work.frame.unwrap().bytes, vec![7]);
    state.record_submission(Duration::ZERO, true);
    w.frames.lock().unwrap().reset_generation += 1;
    let stale = next(&mut state).unwrap();
    assert!(!stale.prepared && stale.frame.is_none());
    assert_eq!(stale.generation, g + 1);
    state.record_submission(Duration::ZERO, true);
    w.frames.lock().unwrap().fail("test", None);
    assert!(next(&mut state).is_err());
    assert!(next(&mut state).is_err());
}
#[test]
fn samples_clear_only_counters_and_keep_slow_submit_backoff() {
    let mut state = Overlap::default();
    state.record_submission(Duration::from_millis(1), false);
    state.record_submission(Duration::from_millis(3), true);
    let mut data = serde_json::json!({});
    let mut progress = [1, 2, 3, 4];
    let mut fifo = [5, 6, 7];
    let mut times = QueueTimes::default();
    state.sample(&mut data, &mut progress, &mut fifo, &mut times);
    assert_eq!(data["decode_overlap"]["mean_submit_ms"], 2.);
    assert_eq!(data["acquire_decode"]["unavailable"], 4);
    assert_eq!(data["before_fifo"]["decode_pending"], 7);
    assert_eq!(progress, [0; 4]);
    assert_eq!(fifo, [0; 3]);
    state.sample(&mut data, &mut progress, &mut fifo, &mut times);
    assert!(data["decode_overlap"]["mean_submit_ms"].is_null());
    assert_eq!(data["decode_overlap"]["submitted"], 0);
    assert!(state.selected);
    assert_eq!(state.cooldown, 30);
}

#[test]
fn overlap_never_waits_or_consumes_setup_and_preserves_generation() {
    use crate::video_stream::Codec;
    struct Slot(usize);
    impl DecodeSlots for Slot {
        fn poll_slots(&mut self) -> Result<usize> {
            Ok(self.0)
        }
        fn wait_slot(&mut self) -> Result<()> {
            panic!("blocking overlap")
        }
        fn submit_frame(&mut self, f: &crate::video_output::Frame) -> Result<bool> {
            assert!(!f.idr && f.picture);
            Ok(true)
        }
    }
    let window = Window::new(Default::default());
    let mut q = window.frames.lock().unwrap();
    let g = q.reset_generation;
    assert!(q.submit_native_codec(vec![1], true, true, 0, Codec::Hevc));
    q.set_last_packet(0, true);
    assert!(!q.overlap_candidate(g));
    let frame = q.pop_scheduled(Instant::now(), Duration::ZERO).0.unwrap();
    q.recycle(frame.bytes);
    q.recovered(Instant::now());
    assert!(q.submit_native_codec(vec![2], false, false, 1, Codec::Hevc));
    q.set_last_packet(0, true);
    assert!(q.overlap_candidate(g));
    assert!(!q.overlap_candidate(g + 1));
    drop(q);
    let mut state = Overlap::default();
    let mut times = QueueTimes::default();
    state
        .advance(&mut Slot(0), &window, g, Duration::ZERO, &mut times)
        .unwrap();
    assert_eq!(state.busy, 1);
    state.cooldown = 1;
    state
        .advance(&mut Slot(1), &window, g + 1, Duration::ZERO, &mut times)
        .unwrap();
    assert_eq!(state.cooldown, 1);
    state
        .advance(&mut Slot(1), &window, g, Duration::ZERO, &mut times)
        .unwrap();
    assert_eq!(state.cooldown, 0);
    assert!(!state.selected);
    state
        .advance(&mut Slot(1), &window, g, Duration::ZERO, &mut times)
        .unwrap();
    assert!(state.selected);
    assert_eq!(state.report()["submitted"], 1);
    let mut queue = window.frames.lock().unwrap();
    assert!(queue.submit_native_codec(vec![1; 256], false, false, 2, Codec::Hevc));
    let frame = queue
        .pop_scheduled(Instant::now(), Duration::ZERO)
        .0
        .unwrap();
    drop(queue);
    assert!(submit_current(&window, g, frame, |_| anyhow::bail!("rejected")).is_err());
    assert!(window.frames.lock().unwrap().take_buffer().capacity() >= 256);
    assert!(!window.frames.lock().unwrap().overlap_candidate(g));
    assert_eq!(
        lead(Duration::ZERO, Duration::from_millis(20)),
        Duration::from_micros(1500)
    );
    assert_eq!(
        lead(Duration::from_millis(9), Duration::ZERO),
        Duration::from_millis(4)
    );
}

trait DecodeSlots {
    fn poll_slots(&mut self) -> Result<usize>;
    fn wait_slot(&mut self) -> Result<()>;
    fn submit_frame(&mut self, frame: &crate::video_output::Frame) -> Result<bool>;
}
impl DecodeSlots for Decoder {
    fn poll_slots(&mut self) -> Result<usize> {
        self.available()
    }
    fn wait_slot(&mut self) -> Result<()> {
        self.wait_for_slot()
    }
    fn submit_frame(&mut self, frame: &crate::video_output::Frame) -> Result<bool> {
        self.submit_oriented(&frame.bytes, frame.codec, frame.rotation)
    }
}
fn decode_frame(
    decoder: &mut impl DecodeSlots,
    window: &Window,
    generation: u64,
    frame: crate::video_output::Frame,
    stats: &mut PlaybackStats,
) -> Result<Option<(u64, bool)>> {
    let Some(slots) = decode_step(window, generation, "slot_poll", decoder.poll_slots())? else {
        return Ok(None);
    };
    if slots == 0 {
        let wait = Instant::now();
        if decode_step(window, generation, "slot_wait", decoder.wait_slot())?.is_none() {
            return Ok(None);
        }
        stats
            .display
            .local_timing
            .decoder_slot_wait
            .record(wait.elapsed());
    }
    let submitted = submit_current(window, generation, frame, |frame| {
        decoder.submit_frame(frame)
    });
    decode_step(window, generation, "submit", submitted)
}

#[test]
fn completed_job_failure_at_any_slot_boundary_stops_presentation() {
    struct Slots(u8);
    impl DecodeSlots for Slots {
        fn poll_slots(&mut self) -> Result<usize> {
            if self.0 == 0 {
                return Err(video_vulkan::RejectedPicture(-1).into());
            }
            Ok(usize::from(self.0 == 4))
        }
        fn wait_slot(&mut self) -> Result<()> {
            assert_ne!(self.0, 4);
            if self.0 == 1 {
                return Err(video_vulkan::RejectedPicture(-1).into());
            }
            Ok(())
        }
        fn submit_frame(&mut self, frame: &crate::video_output::Frame) -> Result<bool> {
            assert!(self.0 >= 2 && frame.idr);
            if self.0 == 2 {
                return Err(video_vulkan::RejectedPicture(-1).into());
            }
            Ok(true)
        }
    }
    for step in 0..=4 {
        let window = Window::new(Default::default());
        let mut stats = PlaybackStats::default();
        assert!(window.frames.lock().unwrap().submit_native_codec(
            vec![1],
            true,
            true,
            0,
            crate::video_stream::Codec::Hevc
        ));
        window.frames.lock().unwrap().set_last_packet(0, true);
        let now = Instant::now();
        let (frame, generation) =
            dequeue(&window, now, &mut Instant::now(), Duration::ZERO).unwrap();
        let outcome = decode_frame(
            &mut Slots(step),
            &window,
            generation,
            frame.unwrap(),
            &mut stats,
        )
        .unwrap();
        assert_eq!(outcome, (step >= 3).then_some((generation, true)));
        let report = queue_snapshot(&window, 7, Instant::now());
        assert_eq!(report.frames_decoded, 7);
        assert_eq!(report.waiting_for_idr, step < 3);
        assert_eq!(
            stats.display.local_timing.decoder_slot_wait.count,
            u64::from(step == 2 || step == 3)
        );
        let sample = stats.vulkan_sample(2, true, false, 3, (true, "GPU rendering"));
        assert_eq!(sample["zero_copy_status"], "GPU rendering");
        assert_eq!(sample["zero_copy_requested"], true);
        assert_eq!(sample["acquire_timeouts"], 3);
        assert_eq!(sample["catch_up_activations"], 2);
        assert_eq!(sample["picture_status_supported"], true);
        assert_eq!(sample["timeline_sync"], false);
    }
}

async fn reset_after_rejection(
    decoder: &mut Decoder,
    native: &wayland::Native,
    window: &Window,
    socket: &DisplayFd,
    sample: Instant,
) -> Result<()> {
    decoder.reset_stream();
    // Give compositor events the usual busy turn before rechecking the
    // compressed queue. An IDR may already be there without another wake.
    wait_for_event(native, window, socket, true, sample)
        .await
        .inspect_err(|e| render_error("wayland_recovery", e))
}

fn video_surface(
    instance: &wgpu::Instance,
    native: &wayland::Native,
    hdr: bool,
) -> Result<wgpu::Surface<'static>> {
    let surface = instance.create_surface(native.handles.clone())?;
    if hdr {
        // SAFETY: the guard only sets this unconfigured surface's color policy.
        unsafe { surface.as_hal::<wgpu::hal::api::Vulkan>() }
            .context("HDR requires Vulkan")?
            .request_hdr10();
    }
    Ok(surface)
}

fn configure_surface(
    surface: &wgpu::Surface<'_>,
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    size: (u32, u32),
    hdr: bool,
    direct: bool,
) -> Result<wgpu::SurfaceConfiguration> {
    let mut config = surface
        .get_default_config(adapter, size.0, size.1)
        .context(if hdr {"HDR10 output unavailable. Enable HDR on your display and compositor or turn off HDR in Settings."}else{"No compatible Wayland swapchain on this GPU"})?;
    // Keep one frame of requested latency. FIFO avoids replacing a
    // pending present when two network arrivals straddle a refresh.
    config.present_mode = wgpu::PresentMode::Fifo;
    config.desired_maximum_frame_latency = 1;
    if !direct {
        surface.configure(device, &config);
    }
    Ok(config)
}

// Consume the failed surface so a lost swapchain is dropped before recreating
// it for this window. The caller retries presentation only once.
fn recover_surface(
    error: anyhow::Error,
    mut surface: wgpu::Surface<'static>,
    instance: &wgpu::Instance,
    native: &wayland::Native,
    gpu: (&wgpu::Adapter, &wgpu::Device),
    hdr: bool,
    config: &wgpu::SurfaceConfiguration,
) -> Result<wgpu::Surface<'static>> {
    let (adapter, device) = gpu;
    match error.downcast_ref::<wgpu::SurfaceError>() {
        Some(wgpu::SurfaceError::Lost) => {
            drop(surface);
            surface = video_surface(instance, native, hdr)?;
            ensure!(
                surface
                    .get_capabilities(adapter)
                    .formats
                    .contains(&config.format),
                "Wayland surface format changed"
            );
        }
        Some(wgpu::SurfaceError::Outdated) => {}
        _ => return Err(error),
    }
    surface.configure(device, config);
    Ok(surface)
}

// Split observed compressed-queue residence by overlap with the last
// presentation and scheduled sleep. Remaining time is unattributed, not
// assumed to be CPU work. No images, per-picture history or extra wakeups.
#[derive(Default)]
struct QueueTimes {
    last: Option<video_vulkan::PresentTrace>,
    sleep: Option<(Instant, Instant)>,
    pump: Option<(Instant, Instant)>,
    dispatch: Option<(Instant, Instant)>,
    traced: u64,
    totals: [u128; 9],
    count: u64,
}
impl QueueTimes {
    fn pop(&mut self, queued: Instant, now: Instant) {
        let overlap = |start: Instant, end: Instant| {
            end.min(now)
                .saturating_duration_since(start.max(queued))
                .as_nanos()
        };
        let total = now.saturating_duration_since(queued).as_nanos();
        let [acquire, prepare, present, hook] =
            self.last
                .filter(|t| t.returned > queued)
                .map_or([0; 4], |t| {
                    self.traced += 1;
                    [
                        overlap(t.acquire, t.prepare),
                        overlap(t.prepare, t.hook),
                        overlap(t.present, t.returned),
                        overlap(t.hook, t.present),
                    ]
                });
        let scheduled = self.sleep.take().map_or(0, |(s, e)| overlap(s, e));
        let pump = self.pump.take().map_or(0, |(s, e)| overlap(s, e));
        let dispatch = self.dispatch.take().map_or(0, |(s, e)| overlap(s, e));
        let other =
            total.saturating_sub(acquire + prepare + present + scheduled + hook + pump + dispatch);
        self.count += 1;
        for (sum, value) in self.totals.iter_mut().zip([
            total, acquire, prepare, present, scheduled, other, hook, pump, dispatch,
        ]) {
            *sum += value;
        }
    }
    fn report_and_reset(&mut self) -> serde_json::Value {
        if self.count == 0 {
            return serde_json::Value::Null;
        }
        let [
            total,
            acquire,
            prepare,
            present,
            sleep,
            other,
            hook,
            pump,
            dispatch,
        ] = std::mem::take(&mut self.totals).map(|v| v as f64 / self.count as f64 / 1e6);
        let count = std::mem::take(&mut self.count);
        let traced = std::mem::take(&mut self.traced);
        serde_json::json!({"count":count,"overlapping_frames":traced,"mean_present_when_overlapping_ms":(traced>0).then(||present*count as f64/traced as f64),"total_ms":total,"previous_acquire_ms":acquire,"previous_prepare_ms":prepare,"previous_present_ms":present,"last_scheduled_sleep_ms":sleep,"unattributed_ms":other,"submission_hook_ms":hook,"event_wait_ms":pump,"dispatch_and_stats_ms":dispatch})
    }
}
#[test]
fn queue_attribution_clips_to_frame_lifetime_and_consumes_sleep_once() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    let mut q = QueueTimes::default();
    assert!(q.report_and_reset().is_null());
    q.last = Some(video_vulkan::PresentTrace {
        acquire: t,
        prepare: at(5),
        hook: at(6),
        before_fifo: None,
        present: at(6),
        returned: at(10),
        completion: None,
        slow_trigger: false,
    });
    q.sleep = Some((at(11), at(14)));
    q.pop(at(3), at(15));
    assert_eq!(
        q.totals,
        [12, 2, 1, 4, 3, 2, 0, 0, 0].map(|n: u128| n * 1_000_000)
    );
    q.pop(at(8), at(16));
    let report = q.report_and_reset();
    assert_eq!(report["total_ms"], 10.);
    assert_eq!(report["previous_present_ms"], 3.);
    assert_eq!(report["last_scheduled_sleep_ms"], 1.5);
    assert_eq!(report["unattributed_ms"], 4.);
    assert_eq!(report["overlapping_frames"], 2);
    q.pump = Some((at(16), at(19)));
    q.dispatch = Some((at(19), at(20)));
    q.pop(at(17), at(21));
    let report = q.report_and_reset();
    assert_eq!(report["event_wait_ms"], 2.);
    assert_eq!(report["dispatch_and_stats_ms"], 1.);
    assert_eq!(report["unattributed_ms"], 1.);
    q.pop(at(20), at(22));
    assert_eq!(q.report_and_reset()["overlapping_frames"], 0);
    assert!(q.report_and_reset().is_null());
    assert_eq!(q.totals, [0; 9]);
}
#[derive(Default)]
struct PlaybackStats {
    rates: crate::video_rates::RateSampler,
    last_present: Option<Instant>,
    surface_recoveries: u64,
    display: crate::video_output::Snapshot,
}
impl PlaybackStats {
    // A timeout skips this update. Retry only after successful surface
    // repair, without decoding again or retaining an extra picture.
    fn present_once<S, N>(
        &mut self,
        window: &Window,
        mut surface: S,
        native: &mut N,
        mut present: impl FnMut(&S, &mut N) -> Result<bool>,
        repair: impl FnOnce(anyhow::Error, S, &N) -> Result<S>,
    ) -> Result<S> {
        let shown = match present(&surface, native) {
            Ok(shown) => shown,
            Err(error) => {
                render_error("present", &error);
                surface = repair(error, surface, native)?;
                self.surface_recoveries += 1;
                present(&surface, native).inspect_err(|e| render_error("present_retry", e))?
            }
        };
        if shown {
            self.presented(Instant::now());
            window.shown.store(true, Ordering::Release);
        }
        Ok(surface)
    }
    fn presented(&mut self, at: Instant) {
        if let Some(last) = self.last_present.replace(at) {
            let interval = at.duration_since(last);
            self.display.record_present_gap(
                interval,
                interval >= Duration::from_millis(25)
                    && evoparseq_core::diagnostics::active_relay_refreshes() > 0,
            );
        }
    }
    fn publish(
        &mut self,
        window: &Window,
        now: Instant,
        mut snapshot: crate::video_output::Snapshot,
    ) {
        snapshot.local_timing.present_interval = self.display.local_timing.present_interval.clone();
        snapshot.vrr = self.display.vrr;
        snapshot.submission_tail = self.display.submission_tail.clone();
        snapshot.local_timing.audio_wait = self.display.local_timing.audio_wait.clone();
        snapshot.local_timing.decoder_slot_wait =
            self.display.local_timing.decoder_slot_wait.clone();
        snapshot.present_gaps_25ms = self.display.present_gaps_25ms;
        snapshot.gaps_during_refresh = self.display.gaps_during_refresh;
        snapshot.throughput = self.rates.sample(now, &snapshot);
        crate::decoder_diagnostics::record(&snapshot, &window.panel.client_load);
        *window.video_report.lock().unwrap() = Some(snapshot);
    }
}
#[test]
fn presentation_retries_exactly_once_and_counts_only_shown_frames() {
    for retry in [Some(true), Some(false), None] {
        let window = Window::new(Default::default());
        let mut stats = PlaybackStats::default();
        let mut attempts = 0;
        let result = stats.present_once(
            &window,
            0,
            &mut attempts,
            |surface, count| {
                assert_eq!(*surface, *count);
                *count += 1;
                if *surface == 0 {
                    return Err(wgpu::SurfaceError::Lost.into());
                }
                retry.ok_or_else(|| wgpu::SurfaceError::Outdated.into())
            },
            |error, surface, _| {
                assert!(error.is::<wgpu::SurfaceError>());
                Ok(surface + 1)
            },
        );
        assert_eq!(attempts, 2);
        assert_eq!(stats.surface_recoveries, 1);
        assert_eq!(result.is_ok(), retry.is_some());
        assert_eq!(window.shown.load(Ordering::Acquire), retry == Some(true));
        assert_eq!(stats.last_present.is_some(), retry == Some(true));
    }
}
#[test]
fn fatal_surface_error_and_timeout_cannot_trigger_retry() {
    let window = Window::new(Default::default());
    let mut stats = PlaybackStats::default();
    let result = stats.present_once(
        &window,
        (),
        &mut (),
        |_, _| Err(wgpu::SurfaceError::OutOfMemory.into()),
        |err, _, _| Err(err),
    );
    assert!(result.unwrap_err().is::<wgpu::SurfaceError>());
    let mut attempts = 0;
    let failure = stats.present_once(
        &window,
        (),
        &mut (),
        |_, _| {
            attempts += 1;
            anyhow::bail!(crate::presentation::ZERO_COPY_UNAVAILABLE)
        },
        |err, _, _| Err(err),
    );
    assert_eq!(
        failure.unwrap_err().to_string(),
        crate::presentation::ZERO_COPY_UNAVAILABLE
    );
    assert_eq!(attempts, 1);
    for shown in [false, true] {
        stats
            .present_once(
                &window,
                (),
                &mut (),
                |_, _| Ok(shown),
                |_, _, _| unreachable!(),
            )
            .unwrap();
        assert_eq!(stats.last_present.is_some(), shown);
    }
    assert_eq!(stats.surface_recoveries, 0);
}

fn session_sample(
    window: &Window,
    extent: (u32, u32),
    size: (u32, u32),
    source: (u32, u32),
) -> serde_json::Value {
    let state = window.panel.state();
    let negotiated = window
        .panel
        .stats
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|s| s.pad_protocol.map(|enabled| enabled && s.permissions[0]));
    let connected = window.panel.pads.lock().unwrap().iter().flatten().count();
    serde_json::json!({
        "buffer_extent":extent,"video_extent":size,"source":source,
        "split_transport":window.panel.split_picture.load(Ordering::Relaxed),
        "split_after_encode":window.panel.split_after_encode.load(Ordering::Relaxed),
        "input":state.input,"focus":window.focused.load(Ordering::Acquire),
        "pad_negotiated":negotiated,"pad_active":negotiated.map(|ok|ok&&window.controller_active()),"connected_pads":connected,
    })
}
#[test]
fn measured_session_reports_keep_input_permission_and_local_video_timing_separate() {
    let window = Window::new(Default::default());
    let mut stats = PlaybackStats::default();
    let t = Instant::now();
    let sample = || session_sample(&window, (1600, 900), (1280, 720), (1920, 1080));
    assert!(sample()["pad_negotiated"].is_null());
    window.focused.store(true, Ordering::Release);
    window
        .panel
        .change(|s| s.input = evoparseq_core::control::ABSOLUTE);
    *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
        pad_protocol: Some(true),
        permissions: [true, false, false],
        ..Default::default()
    });
    window.panel.split_picture.store(true, Ordering::Relaxed);
    assert_eq!(sample()["pad_active"], true);
    assert_eq!(sample()["split_transport"], true);
    assert_eq!(sample()["connected_pads"], 0);
    window.focused.store(false, Ordering::Release);
    assert_eq!(sample()["pad_active"], false);
    assert_eq!(sample()["pad_negotiated"], true);
    let mut report = crate::video_output::Snapshot::default();
    report.record_decoder_input(30);
    stats.publish(&window, t, report.clone());
    assert!(
        window
            .video_report
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .throughput
            .is_none()
    );
    stats.display.vrr = crate::video_output::Vrr::CompositorManaged;
    stats.presented(t);
    stats.presented(t + Duration::from_millis(30));
    report.record_decoder_input(125_000);
    report.frames_decoded = 60;
    report.frames_presented = 59;
    stats.publish(&window, t + Duration::from_secs(1), report);
    let report = window.video_report.lock().unwrap().take().unwrap();
    let rates = report.throughput.unwrap();
    assert_eq!(rates.decoded_fps, 60.);
    assert_eq!(rates.presentation_fps, 59.);
    assert_eq!(rates.decoder_input_mbps, Some(1.));
    assert_eq!(report.present_gaps_25ms, 1);
    assert_eq!(report.vrr.label(), "Compositor managed");
    assert_eq!(report.local_timing.present_interval.count, 1);
}
pub fn run(
    window: Arc<Window>,
    settings: Settings,
    network: network::Settings,
    turn: network::Service,
    gpu: Option<GpuPreference>,
) -> Result<()> {
    crate::decoder_diagnostics::request(&settings, &network);
    let mut receiver = None;
    let result = render(window.clone(), settings.video, gpu, || {
        let audio = crate::sound::start(&window.panel)?;
        let controllers = crate::controller::start(window.clone());
        receiver = Some(
            std::thread::Builder::new()
                .name("evoparseq-session".into())
                .spawn({
                    let window = window.clone();
                    move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            receive(&window, settings, network, turn)
                        }));
                        window.request_stop();
                        result.map_err(|_| anyhow::anyhow!("Session worker failed"))?
                    }
                })?,
        );
        Ok((audio, controllers))
    });
    window.request_stop();
    if let Some(worker) = receiver {
        let outcome = worker
            .join()
            .map_err(|_| anyhow::anyhow!("Session worker failed"))?;
        outcome.and(result)
    } else {
        result
    }
}

pub(crate) fn render<T>(
    window: Arc<Window>,
    video: evoparseq_core::config::Video,
    gpu: Option<GpuPreference>,
    start: impl FnOnce() -> Result<T>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The primary must reject a missing adapter before waiting on UI attachment.
    // Secondary windows may be cancelled before opening, without starting Vulkan.
    let attached = (window.index != 0).then(|| window.take_parent());
    if window.closing.load(Ordering::Acquire) {
        return Ok(());
    }
    let instance = platform::instance();
    let requested = (video.width, video.height);
    let zero_copy = window.zero_copy;
    let unsupported = video.full_chroma && video.is_10bit();
    let mut context =
        video_vulkan::create_for_output(&instance, gpu.as_ref(), video, zero_copy && !unsupported)
            .inspect_err(|e| render_error("decoder_preflight", e))?;
    let parent = match attached.unwrap_or_else(|| window.take_parent()) {
        Ok(parent) => parent,
        Err(_) if window.closing.load(Ordering::Acquire) => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut native = wayland::Native::new(window.clone(), requested, Some(parent))
        .inspect_err(|e| render_error("wayland_window", e))?;
    if zero_copy {
        let export = context.export_enabled;
        let unique = Arc::get_mut(&mut context);
        let stages = direct_blockers(unsupported, export, native.can_attach(), unique.is_some());
        if let Some(stage) = stages.first() {
            crate::event_log::record(
                "INFO",
                "zero_copy_unavailable",
                serde_json::json!({"stage":stage,"blockers":stages}),
            );
            anyhow::bail!(crate::presentation::ZERO_COPY_UNAVAILABLE);
        } else if let Some(ctx) = unique {
            ctx.direct = Some(native.connection.clone());
        }
    }
    let _direct_hdr = if zero_copy && video.hdr {
        Some(wayland::hdr::configure(&native).inspect_err(|e|render_error("hdr_wayland_description",e)).context("HDR Zero copy requires Wayland PQ, BT.2020 and limited-range YUV support. Disable Zero copy or HDR in Settings.")?)
    } else {
        None
    };
    let mut surface =
        video_surface(&instance, &native, video.hdr && !zero_copy).inspect_err(|e| {
            render_error(
                if video.hdr && !zero_copy {
                    "hdr_surface"
                } else {
                    "wayland_surface"
                },
                e,
            )
        })?;
    let mut config = configure_surface(
        &surface,
        &context.adapter,
        &context.device,
        native.buffer_size(),
        video.hdr,
        zero_copy,
    )
    .inspect_err(|e| {
        render_error(
            if video.hdr && !zero_copy {
                "hdr_swapchain"
            } else {
                "wayland_swapchain"
            },
            e,
        )
    })?;
    let mut decoder = Decoder::for_stream(context.clone(), config.format, video, requested);
    if window.index != 0 {
        window.initial_key.store(true, Ordering::Release);
    }
    let _services = start()?;
    let pump = async {
        let socket = register_display(&native)?;
        let mut generation = 0;
        let mut sample = Instant::now();
        let mut stats = PlaybackStats::default();
        stats.display.vrr = crate::video_output::Vrr::wayland(window.vrr);
        let mut queue_times = QueueTimes::default();
        let mut overlap = Overlap::default();
        let mut credit = Duration::ZERO;
        while !window.closing.load(Ordering::Acquire) {
            let dispatch_at = crate::event_log::enabled().then(Instant::now);
            native
                .dispatch()
                .inspect_err(|e| render_error("wayland_dispatch", e))?;
            let extent = native.buffer_size();
            if (config.width, config.height) != extent {
                (config.width, config.height) = extent;
                if !zero_copy {
                    surface.configure(&context.device, &config);
                }
            }
            let now = Instant::now();
            if now >= sample {
                sample = now + Duration::from_secs(1);
                if decode_step(&window, generation, "completion", decoder.available())?.is_none() {
                    overlap.selected = false;
                    reset_after_rejection(&mut decoder, &native, &window, &socket, sample).await?;
                    continue;
                }
                let mut snapshot = queue_snapshot(&window, decoder.decoded, now);
                decoder.snapshot(&mut snapshot);
                let catch_ups = snapshot.adaptive_display_catch_up_activations;
                if zero_copy && snapshot.zero_copy_status.is_none() {
                    snapshot.zero_copy_status = Some("Starting".into());
                }
                let presentation = crate::event_log::enabled()
                    .then(|| snapshot.zero_copy_label().unwrap_or("Off"));
                stats.publish(&window, now, snapshot);
                if let Some(presentation) = presentation {
                    let mut data = session_sample(&window, extent, native.size, native.source);
                    data["display_index"] = serde_json::json!(window.index);
                    data["wayland"] = native.sample();
                    overlap.sample(
                        &mut data,
                        &mut decoder.acquire_progress,
                        &mut decoder.before_fifo,
                        &mut queue_times,
                    );
                    data["vulkan"] = stats.vulkan_sample(
                        catch_ups,
                        context.decode_status,
                        context.timeline_sync,
                        decoder.acquire_timeouts,
                        (zero_copy, presentation),
                    );
                    if let Some(timings) = decoder.decode_timings() {
                        data["vulkan"]["decode_timings"] = timings;
                    }
                    crate::event_log::record("INFO", "linux_session_sample", data);
                }
            }
            let mut deadline = sample;
            let dequeue_at = Instant::now();
            queue_times.dispatch = dispatch_at.map(|at| (at, dequeue_at));
            let DisplayWork {
                frame,
                prepared,
                generation: reset,
            } = overlap.next_work(
                &window,
                generation,
                dequeue_at,
                &mut deadline,
                if zero_copy {
                    decoder.last_acquire()
                } else {
                    credit
                },
            )?;
            if reset != generation {
                queue_times.last = None;
                queue_times.sleep = None;
                credit = Duration::ZERO;
                decoder.reset_stream();
                generation = reset;
            }
            let busy = prepared || frame.is_some();
            let draw = if let Some(frame) = frame {
                if crate::event_log::enabled() {
                    queue_times.pop(frame.queued_at, dequeue_at);
                }
                let Some((next_generation, present)) =
                    decode_frame(&mut decoder, &window, generation, frame, &mut stats)?
                else {
                    reset_after_rejection(&mut decoder, &native, &window, &socket, sample).await?;
                    continue;
                };
                if generation != next_generation {
                    decoder.reset_stream();
                    generation = next_generation;
                    false
                } else {
                    present
                }
            } else {
                prepared && decoder.frame_size().is_some()
            };
            if draw {
                let mut advance = Ok(());
                if let Some(size) = decoder.frame_size() {
                    native.source = size;
                }
                // All queued frames can overlap a single presentation. Retire
                // it on the next attempt, including direct or skipped output.
                queue_times.last = None;
                let presentation_result = stats.present_once(
                    &window,
                    surface,
                    &mut native,
                    |surface, native| {
                        if let Some(shown) =
                            decoder.present_direct(|b| native.attach_original(b))?
                        {
                            return Ok(shown);
                        }
                        ensure!(!zero_copy, crate::presentation::ZERO_COPY_UNAVAILABLE);
                        native.restore_rendering();
                        let mut serial = None;
                        let shown =
                            decoder.present_with(surface, extent, |decoder, can_overlap| {
                                if can_overlap {
                                    advance = overlap.advance(
                                        decoder,
                                        &window,
                                        generation,
                                        credit,
                                        &mut queue_times,
                                    );
                                }
                                serial = native.before_present(crate::event_log::enabled());
                            })?;
                        if shown {
                            credit = lead(decoder.last_acquire(), decoder.last_present_cost());
                        }
                        if shown && let Some(trace) = decoder.trace.take() {
                            queue_times.last = Some(trace);
                            if let Some(serial) = serial {
                                native.annotate_present(serial, trace);
                            }
                        }
                        Ok(shown)
                    },
                    |err, surface, native| {
                        recover_surface(
                            err,
                            surface,
                            &instance,
                            native,
                            (&context.adapter, &context.device),
                            video.hdr,
                            &config,
                        )
                    },
                );
                let advanced = decode_step(&window, generation, "submit", advance)?;
                surface = presentation_result?;
                if advanced.is_none() {
                    overlap.rejected += 1;
                    overlap.selected = false;
                    reset_after_rejection(&mut decoder, &native, &window, &socket, sample).await?;
                    continue;
                }
            }
            let scheduled = (!busy && deadline < sample).then(Instant::now);
            let pump_at = (scheduled.is_none() && crate::event_log::enabled()).then(Instant::now);
            wait_for_event(&native, &window, &socket, busy, deadline)
                .await
                .inspect_err(|e| render_error("wayland_read", e))?;
            queue_times.pump = pump_at.map(|at| (at, Instant::now()));
            if let Some(wait) = scheduled {
                let woke = Instant::now();
                queue_times.sleep = Some((wait, woke));
                stats
                    .display
                    .local_timing
                    .audio_wait
                    .record(woke.duration_since(wait));
            }
        }
        Ok(())
    };
    runtime.block_on(pump)
}

#[test]
fn paired_sink_keeps_decoder_deadlines_and_retires_old_generations() {
    use evoparseq_core::config::VideoCodec;
    use session::VideoSink;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let data = include_bytes!("../tests/data/h264-40-frames.bin");
    let len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
    let picture = &data[4..4 + len];
    let window = Window::new(Default::default());
    let mut video = sink(&window, VideoCodec::H264);
    assert!(runtime.block_on(video.frame(&[])).is_err());
    let now = Instant::now();
    let mut deadline = now + Duration::from_secs(1);
    assert!(
        dequeue(&window, now, &mut deadline, Duration::ZERO)
            .unwrap()
            .0
            .is_none()
    );
    assert!(runtime.block_on(video.frame(picture)).unwrap());
    let (frame, generation) = dequeue(&window, now, &mut deadline, Duration::ZERO).unwrap();
    let frame = frame.unwrap();
    assert_eq!(frame.bytes, picture);
    assert!(frame.idr && frame.picture);
    assert_eq!(frame.present_at, None);
    window.frames.lock().unwrap().recycle(frame.bytes);
    assert!(!video.request_idr());
    assert!(runtime.block_on(video.frame(picture)).unwrap());
    video.configuration_changed();
    let (old, reset) = dequeue(&window, now, &mut deadline, Duration::ZERO).unwrap();
    assert_ne!(generation, reset);
    assert!(old.is_none());
    window.panel.change(|s| s.audio = true);
    window
        .panel
        .playout
        .lock()
        .unwrap()
        .observe(1000, now + Duration::from_millis(28), now);
    assert!(runtime.block_on(video.frame_timed(picture, 1000)).unwrap());
    assert!(
        dequeue(&window, now, &mut deadline, Duration::ZERO)
            .unwrap()
            .0
            .is_none()
    );
    assert!(deadline > now && deadline <= now + Duration::from_millis(28));
    let frame = dequeue(
        &window,
        now + Duration::from_millis(50),
        &mut deadline,
        Duration::ZERO,
    )
    .unwrap()
    .0
    .unwrap();
    assert!(frame.present_at.is_some());
    window.frames.lock().unwrap().fail("synthetic-close", None);
    assert!(dequeue(&window, now, &mut deadline, Duration::ZERO).is_err());
}

#[cfg(test)]
fn isolated_settings() -> Settings {
    serde_json::from_value(serde_json::json!({
        "identity":std::env::temp_dir().join(format!("evoparseq-cancel-{}",std::process::id())),
        "peer":"00".repeat(32),
        "relays":["wss://one.invalid","wss://two.invalid"]
    }))
    .unwrap()
}

#[test]
fn cancelled_session_stops_before_signaling_and_clears_input() {
    crate::secure_storage::fixture(|| {
        let settings = isolated_settings();
        let path = settings.identity.clone();
        crate::identity::create(&path).unwrap();
        let window = Window::new(Default::default());
        window.panel.change(|s| s.key(30, true));
        window.managed_wifi.store(true, Ordering::Release);
        window.request_stop();
        assert!(!window.managed_wifi.load(Ordering::Acquire));
        let result = receive(&window, settings, Default::default(), Default::default());
        std::fs::remove_file(path).unwrap();
        result.unwrap();
        assert!(!window.panel.state().pressed(30));
        assert!(window.frames.lock().unwrap().pop().is_none());
    });
}

#[test]
fn incompatible_video_settings_are_refused_before_starting_a_worker() {
    use evoparseq_core::config::VideoCodec;
    for (codec, hdr, evohevc) in [
        (VideoCodec::H264, true, false),
        (VideoCodec::Av1, true, true),
        (VideoCodec::Hevc, false, true),
    ] {
        let mut settings = isolated_settings();
        settings.video.codec = codec;
        settings.video.hdr = hdr;
        settings.video.evohevc = evohevc;
        assert!(
            platform::Session::start(
                settings,
                Default::default(),
                Default::default(),
                None,
                false,
                false
            )
            .is_err()
        );
    }
    assert!(platform::open_release_url("https://example.invalid/fixture").is_err());
}

#[test]
#[ignore = "CI uses an isolated Wayland desktop with a software Vulkan implementation"]
fn isolated_linux_missing_adapter_fails_before_network() {
    use std::time::{Duration, Instant};
    let missing = GpuPreference {
        name: "Missing CI GPU".into(),
        vendor_id: 0xffff,
        device_id: 0xffff,
        subsystem_id: 0,
        revision: 0,
        luid: 0,
    };
    assert!(!platform::gpus().contains(&missing));
    let mut session = platform::Session::start(
        isolated_settings(),
        Default::default(),
        Default::default(),
        Some(missing),
        false,
        true,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let error = loop {
        if let Some(result) = session.finished() {
            break result.unwrap_err();
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(error.contains("selected Vulkan adapter"), "{error}");
    assert!(session.finished().is_none());
    assert!(!session.window.ready());
}

#[test]
fn restart_before_or_during_submission_never_presents_or_acknowledges_the_old_idr() {
    use crate::video_output::Frame;
    use crate::video_stream::Codec;
    let window = Window::new(Default::default());
    let generation = || window.frames.lock().unwrap().reset_generation;
    let restart = || {
        assert!(
            window
                .frames
                .lock()
                .unwrap()
                .encoder_rebuilt(Instant::now())
        )
    };
    let frame = |picture| Frame {
        present_at: None,
        picture,
        rotation: 0,
        queued_at: Instant::now(),
        codec: Codec::H264,
        bytes: vec![1, 2, 3],
        idr: true,
        parameters: true,
        timestamp_100ns: 0,
    };
    let stale = generation();
    restart();
    let result = submit_current(&window, stale, frame(true), |_| {
        panic!("submitted a frame retired during the fence wait")
    })
    .unwrap();
    assert_eq!(result, (generation(), false));
    assert!(window.frames.lock().unwrap().report.waiting_for_idr);

    let result = submit_current(&window, generation(), frame(true), |packet| {
        assert_eq!(packet.bytes, [1, 2, 3]);
        restart();
        Ok(true)
    })
    .unwrap();
    assert_eq!(result, (generation(), false));
    assert!(window.frames.lock().unwrap().report.waiting_for_idr);

    for (picture, selected, skip, visible) in [
        (true, true, false, true),
        (true, false, false, false),
        (true, true, true, false),
        (false, true, false, false),
    ] {
        let result = submit_current(&window, generation(), frame(picture), |_| {
            if skip {
                let mut queue = window.frames.lock().unwrap();
                for stamp in [1, 2] {
                    assert!(queue.submit_native_codec(
                        vec![1, 2, 3],
                        false,
                        false,
                        stamp,
                        Codec::H264
                    ));
                    queue.set_last_packet(0, true);
                }
            }
            Ok(selected)
        })
        .unwrap();
        assert_eq!(result, (generation(), visible));
        if skip {
            let mut queue = window.frames.lock().unwrap();
            assert_eq!(queue.report.display_updates_skipped, 1);
            assert!(queue.pop().is_some() && queue.pop().is_some());
        }
        assert!(!window.frames.lock().unwrap().report.waiting_for_idr);
    }
    restart();
    {
        let q = window.frames.lock().unwrap();
        assert!(q.report.frames_submitted > 0);
        assert_eq!(
            q.report.decoder_input_bytes,
            Some(q.report.frames_submitted * 3)
        );
        assert_eq!(
            q.report.local_timing.decoder_service.count,
            q.report.frames_submitted
        );
    }
    let error = submit_current(&window, generation(), frame(true), |_| {
        anyhow::bail!("decoder failure")
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "decoder failure");
    assert!(window.frames.lock().unwrap().report.waiting_for_idr);
}

fn direct_blockers(
    unsupported: bool,
    export: bool,
    attach: bool,
    unique: bool,
) -> Vec<&'static str> {
    [
        (unsupported, "unsupported_stream_format"),
        // Export is deliberately not requested on unsupported formats. Disabled does not imply driver support is missing.
        (!export, "external_memory_export_disabled"),
        (!attach, "wayland_surface"),
        (!unique, "shared_context"),
    ]
    .into_iter()
    .filter_map(|(blocked, stage)| blocked.then_some(stage))
    .collect()
}
#[test]
fn report_all_direct_output_blockers() {
    assert!(direct_blockers(false, true, true, true).is_empty());
    assert_eq!(
        direct_blockers(false, false, false, false),
        [
            "external_memory_export_disabled",
            "wayland_surface",
            "shared_context"
        ]
    );
    assert_eq!(
        direct_blockers(true, false, true, true),
        [
            "unsupported_stream_format",
            "external_memory_export_disabled"
        ]
    );
}
