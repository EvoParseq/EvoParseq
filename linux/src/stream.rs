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

fn sink(
    window: &Window,
    codec: evoparseq_core::config::VideoCodec,
) -> impl session::VideoSink + '_ {
    Video::new(
        codec,
        window.panel.clone(),
        move |bytes: &[u8], info: PacketInfo, at| {
            let mut queue = window.frames.lock().unwrap();
            let mut buffer = queue.take_buffer();
            buffer.extend_from_slice(bytes);
            let accepted =
                queue.submit_native_codec(buffer, info.idr, info.parameters, 0, info.codec);
            if accepted {
                queue.set_last_packet(0, info.picture);
                queue.schedule_last(at);
            }
            drop(queue);
            window.wake.notify_one();
            accepted
        },
        move || {
            window
                .frames
                .lock()
                .unwrap()
                .take_keyframe_request(Instant::now())
                .is_some()
        },
        move || {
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
) -> Result<(Option<crate::video_output::Frame>, u64, bool)> {
    let mut queue = window.frames.lock().unwrap();
    ensure!(queue.report.failure_stage.is_none(), "Video queue failed");
    let reset = queue.reset_generation;
    let (frame, wait) = queue.pop_scheduled(now);
    if let Some(wait) = wait {
        *deadline = (*deadline).min(now + wait);
    }
    Ok((frame, reset, queue.should_skip_display()))
}
// A fence wait or submission can overlap a stream restart. Keep the queue
// unlocked across Vulkan calls and retire output from either kind of race.
fn submit_current(
    window: &Window,
    generation: u64,
    frame: crate::video_output::Frame,
    skip: bool,
    submit: impl FnOnce(&crate::video_output::Frame) -> Result<bool>,
) -> Result<(u64, bool)> {
    let current = generation == window.frames.lock().unwrap().reset_generation;
    let started = Instant::now();
    let selected = current && submit(&frame)?;
    let elapsed = started.elapsed();
    let mut queue = window.frames.lock().unwrap();
    if current && generation == queue.reset_generation && frame.picture {
        queue.report.record_decoder_input(frame.bytes.len());
        queue.report.local_timing.decoder_service.record(elapsed);
        if skip && selected {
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

fn receive(
    window: &Window,
    settings: Settings,
    network: network::Settings,
    turn: network::Service,
) -> Result<()> {
    let keys = crate::identity::load_secure(&settings.identity)?;
    let mut provider = turn.provider(network);
    let mut video = sink(window, settings.video.codec);
    let stop = async {
        window.stop.notified().await;
        Ok(())
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(session::receive_into_with_turn(
            keys,
            &settings,
            &mut video,
            stop,
            &mut provider,
        ))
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
) -> Result<wgpu::SurfaceConfiguration> {
    let mut config = surface
        .get_default_config(adapter, size.0, size.1)
        .context(if hdr {"HDR10 output unavailable. Enable HDR on your display and compositor or turn off HDR in Settings."}else{"No compatible Wayland swapchain on this GPU"})?;
    config.present_mode = wgpu::PresentMode::AutoNoVsync;
    config.desired_maximum_frame_latency = 1;
    surface.configure(device, &config);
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

pub fn run(
    window: Arc<Window>,
    settings: Settings,
    network: network::Settings,
    turn: network::Service,
    gpu: Option<GpuPreference>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    crate::decoder_diagnostics::request(&settings, &network);
    let instance = platform::instance();
    let video = settings.video;
    let requested = (video.width, video.height);
    let context = video_vulkan::create_for(
        &instance,
        gpu.as_ref(),
        video.codec == evoparseq_core::config::VideoCodec::Av1,
        video.is_10bit(),
    )?;
    let parent = match window.take_parent() {
        Ok(p) => p,
        Err(_) if window.closing.load(Ordering::Acquire) => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut native = wayland::Native::new(window.clone(), requested, Some(parent))?;
    let mut surface = video_surface(&instance, &native, video.hdr)?;
    let mut config = configure_surface(
        &surface,
        &context.adapter,
        &context.device,
        native.buffer_size(),
        video.hdr,
    )?;
    let mut decoder = Decoder::for_stream(context.clone(), config.format, video.hdr, requested);
    let _audio = crate::sound::start(&window.panel)?;
    let _controllers = crate::controller::start(window.clone());
    let receiver = std::thread::Builder::new()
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
        })?;
    let pump = async {
        let socket = register_display(&native)?;
        let mut generation = 0;
        let mut sample = Instant::now();
        let mut rates = crate::video_rates::RateSampler::default();
        let mut last_present = None;
        let mut display = crate::video_output::Snapshot::default();
        while !window.closing.load(Ordering::Acquire) {
            native.dispatch()?;
            let extent = native.buffer_size();
            if (config.width, config.height) != extent {
                (config.width, config.height) = extent;
                surface.configure(&context.device, &config);
            }
            let now = Instant::now();
            if now >= sample {
                let mut snapshot = window.frames.lock().unwrap().report.clone();
                decoder.available()?;
                decoder.snapshot(&mut snapshot);
                snapshot.local_timing.present_interval =
                    display.local_timing.present_interval.clone();
                snapshot.present_gaps_25ms = display.present_gaps_25ms;
                snapshot.gaps_during_refresh = display.gaps_during_refresh;
                snapshot.throughput = rates.sample(now, &snapshot);

                crate::decoder_diagnostics::record(&snapshot, &window.panel.client_load);
                if crate::event_log::enabled() {
                    let state = window.panel.state();
                    let pad_allowed = window.panel.pad_status.lock().unwrap().is_some();
                    let connected = window.panel.pads.lock().unwrap().iter().flatten().count();
                    crate::event_log::record(
                        "INFO",
                        "linux_session_sample",
                        serde_json::json!({
                            "buffer_extent":extent,"video_extent":native.size,"source":native.source,
                            "split_transport":window.panel.split_picture.load(Ordering::Relaxed),
                            "split_after_encode":window.panel.split_after_encode.load(Ordering::Relaxed),
                            "input":state.input,"focus":window.focused.load(Ordering::Acquire),
                            "pad_negotiated":pad_allowed,"pad_active":window.controller_active(),"connected_pads":connected,
                        }),
                    );
                }
                *window.video_report.lock().unwrap() = Some(snapshot);
                sample = now + Duration::from_secs(1);
            }
            let mut deadline = sample;
            let (frame, reset, skip) = dequeue(&window, now, &mut deadline)?;
            if reset != generation {
                decoder = Decoder::for_stream(context.clone(), config.format, video.hdr, requested);
                generation = reset;
            }
            let busy = frame.is_some();
            if let Some(frame) = frame {
                if decoder.available()? == 0 {
                    decoder.wait_for_slot()?;
                }
                let (next_generation, present) =
                    submit_current(&window, generation, frame, skip, |frame| {
                        decoder.submit_oriented(&frame.bytes, frame.codec, frame.rotation)
                    })?;
                if generation != next_generation {
                    decoder =
                        Decoder::for_stream(context.clone(), config.format, video.hdr, requested);
                    generation = next_generation;
                } else if present {
                    if let Some(size) = decoder.frame_size() {
                        native.source = size;
                    }
                    let shown = match decoder.present(&surface, extent) {
                        Ok(shown) => shown,
                        Err(err) => {
                            surface = recover_surface(
                                err,
                                surface,
                                &instance,
                                &native,
                                (&context.adapter, &context.device),
                                video.hdr,
                                &config,
                            )?;
                            decoder.present(&surface, extent)?
                        }
                    };
                    if shown {
                        let at = Instant::now();
                        if let Some(last) = last_present.replace(at) {
                            display.record_present_gap(
                                at.duration_since(last),
                                evoparseq_core::diagnostics::active_relay_refreshes() > 0,
                            );
                        }
                        window.shown.store(true, Ordering::Release);
                    }
                }
            }
            wait_for_event(&native, &window, &socket, busy, deadline).await?;
        }
        Ok(())
    };
    let result: Result<()> = runtime.block_on(pump);
    window.request_stop();
    let outcome = receiver
        .join()
        .map_err(|_| anyhow::anyhow!("Session worker failed"))?;
    result.and(outcome)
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
    assert!(dequeue(&window, now, &mut deadline).unwrap().0.is_none());
    assert!(runtime.block_on(video.frame(picture)).unwrap());
    let (frame, generation, _) = dequeue(&window, now, &mut deadline).unwrap();
    let frame = frame.unwrap();
    assert_eq!(frame.bytes, picture);
    assert!(frame.idr && frame.picture);
    assert_eq!(frame.present_at, None);
    window.frames.lock().unwrap().recycle(frame.bytes);
    assert!(!video.request_idr());
    assert!(runtime.block_on(video.frame(picture)).unwrap());
    video.configuration_changed();
    let (old, reset, _) = dequeue(&window, now, &mut deadline).unwrap();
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
    assert!(dequeue(&window, now, &mut deadline).unwrap().0.is_none());
    assert!(deadline > now && deadline <= now + Duration::from_millis(28));
    let frame = dequeue(&window, now + Duration::from_millis(50), &mut deadline)
        .unwrap()
        .0
        .unwrap();
    assert!(frame.present_at.is_some());
    window.frames.lock().unwrap().fail("synthetic-close", None);
    assert!(dequeue(&window, now, &mut deadline).is_err());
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
        window.request_stop();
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
            platform::Session::start(settings, Default::default(), Default::default(), None)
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
    let result = submit_current(&window, stale, frame(true), false, |_| {
        panic!("submitted a frame retired during the fence wait")
    })
    .unwrap();
    assert_eq!(result, (generation(), false));
    assert!(window.frames.lock().unwrap().report.waiting_for_idr);

    let result = submit_current(&window, generation(), frame(true), false, |packet| {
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
        let result = submit_current(&window, generation(), frame(picture), skip, |_| {
            Ok(selected)
        })
        .unwrap();
        assert_eq!(result, (generation(), visible));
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
    let error = submit_current(&window, generation(), frame(true), false, |_| {
        anyhow::bail!("decoder failure")
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "decoder failure");
    assert!(window.frames.lock().unwrap().report.waiting_for_idr);
}
