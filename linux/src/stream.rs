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
mod wayland;

fn receive(
    window: &Window,
    settings: Settings,
    network: network::Settings,
    turn: network::Service,
) -> Result<()> {
    let keys = crate::identity::load_secure(&settings.identity)?;
    let mut provider = turn.provider(network);
    let mut video = Video::new(
        settings.video.codec,
        window.panel.clone(),
        |bytes: &[u8], info: PacketInfo, at| {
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
        || {
            window
                .frames
                .lock()
                .unwrap()
                .take_keyframe_request(Instant::now())
                .is_some()
        },
        || {
            window
                .frames
                .lock()
                .unwrap()
                .encoder_rebuilt(Instant::now());
            window.wake.notify_one();
        },
    );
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
    let instance = platform::instance();
    let (render, context) = video_vulkan::create(&instance, gpu.as_ref())?;
    let mut native = wayland::Native::new(
        window.clone(),
        (settings.video.width, settings.video.height),
    )?;
    let mut surface = instance.create_surface(native.handles.clone())?;
    let mut config = surface
        .get_default_config(&render.adapter, native.size.0, native.size.1)
        .context("No compatible Wayland swapchain on this GPU")?;
    config.present_mode = wgpu::PresentMode::AutoNoVsync;
    config.desired_maximum_frame_latency = 1;
    context.frame_latency.store(3, Ordering::Relaxed);
    surface.configure(&render.device, &config);
    let mut decoder = Decoder::new(context.clone(), config.format);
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
        let fd = native.connection.as_fd().try_clone_to_owned()?;
        // SAFETY: AsyncFd exclusively owns this duplicate for its entire
        // registration. The descriptor is never replaced or closed externally.
        let socket = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)?
        };
        let mut generation = 0;
        let mut sample = Instant::now();
        while !window.closing.load(Ordering::Acquire) {
            native.dispatch()?;
            if (config.width, config.height) != native.size {
                (config.width, config.height) = native.size;
                surface.configure(&render.device, &config);
            }
            let now = Instant::now();
            if now >= sample {
                let mut snapshot = window.frames.lock().unwrap().report.clone();
                decoder.snapshot(&mut snapshot);
                *window.video_report.lock().unwrap() = Some(snapshot);
                sample = now + Duration::from_secs(1);
            }
            let mut deadline = sample;
            let (frame, reset, skip) = {
                let mut queue = window.frames.lock().unwrap();
                ensure!(queue.report.failure_stage.is_none(), "Video queue failed");
                let reset = queue.reset_generation;
                let frame = match queue.decode_wait(now) {
                    Some(wait) if !wait.is_zero() => {
                        deadline = deadline.min(now + wait);
                        None
                    }
                    _ => queue.pop(),
                };
                (frame, reset, queue.should_skip_display())
            };
            if reset != generation {
                decoder = Decoder::new(context.clone(), config.format);
                generation = reset;
            }
            let busy = frame.is_some();
            if let Some(frame) = frame {
                if decoder.available()? == 0 {
                    decoder.wait_for_slot()?;
                }
                // A fence wait can overlap a stream restart. Never hold the
                // receiver's queue mutex across Vulkan submission.
                let selected = generation == window.frames.lock().unwrap().reset_generation;
                let selected = selected
                    && decoder.submit_oriented(&frame.bytes, frame.codec, frame.rotation)?;
                let next_generation = {
                    let mut queue = window.frames.lock().unwrap();
                    queue.recycle(frame.bytes);
                    let current = generation == queue.reset_generation;
                    if current && frame.idr {
                        queue.recovered(Instant::now());
                    }
                    queue.reset_generation
                };
                if generation != next_generation {
                    decoder = Decoder::new(context.clone(), config.format);
                    generation = next_generation;
                } else if selected && frame.picture && !skip {
                    if let Some(size) = decoder.frame_size() {
                        native.source = size;
                    }
                    let shown = match decoder.present(&surface, native.size) {
                        Ok(shown) => shown,
                        Err(err) => {
                            match err.downcast_ref::<wgpu::SurfaceError>() {
                                Some(wgpu::SurfaceError::Lost) => {
                                    drop(surface);
                                    surface = instance.create_surface(native.handles.clone())?;
                                    ensure!(
                                        surface
                                            .get_capabilities(&render.adapter)
                                            .formats
                                            .contains(&config.format),
                                        "Wayland surface format changed"
                                    );
                                }
                                Some(wgpu::SurfaceError::Outdated) => {}
                                _ => return Err(err),
                            }
                            surface.configure(&render.device, &config);
                            decoder.present(&surface, native.size)?
                        }
                    };
                    if shown {
                        window.shown.store(true, Ordering::Release);
                    }
                }
            }
            let Some(guard) = native.connection.prepare_read() else {
                continue;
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
