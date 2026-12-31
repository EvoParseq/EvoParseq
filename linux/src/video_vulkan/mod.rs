mod av1;
mod commands;
mod device;
mod direct;
mod hevc_parameters;
mod output;
mod parameters;
mod session;
mod submission;
mod surface_usage;
mod sync;
mod sync2;
mod timings;

use anyhow::{Context as _, Result, ensure};
pub use device::{Context, adapters, create, create_for, create_for_output};
use lowlat_decode::h264::{Read, Stream};
use std::sync::Arc;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Completion {
    Rendered,
    RenderPending,
    DecodePending,
}

#[derive(Clone, Copy)]
pub(crate) struct PresentTrace {
    pub acquire: std::time::Instant,
    pub prepare: std::time::Instant,
    pub hook: std::time::Instant,
    pub present: std::time::Instant,
    pub returned: std::time::Instant,
    pub completion: Option<Completion>,
    pub before_fifo: Option<Completion>,
    pub slow_trigger: bool,
}
impl PresentTrace {
    fn finish(
        [acquire, prepare, hook, present, returned]: [std::time::Instant; 5],
        periodic: bool,
        before_fifo: Option<Completion>,
        read: impl FnOnce() -> Option<Completion>,
    ) -> Self {
        let slow_trigger =
            !periodic && returned.duration_since(present) >= std::time::Duration::from_millis(8);
        let completion = if periodic || slow_trigger {
            read()
        } else {
            None
        };
        Self {
            acquire,
            prepare,
            hook,
            present,
            returned,
            slow_trigger,
            completion,
            before_fifo,
        }
    }
}
#[test]
fn periodic_and_slow_present_measurements_do_not_double_count() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let run = |ms, periodic| {
        PresentTrace::finish(
            [now, now, now, now, now + Duration::from_millis(ms)],
            periodic,
            None,
            || Some(Completion::Rendered),
        )
    };
    let fast = run(7, false);
    assert!(!fast.slow_trigger && fast.completion.is_none());
    let slow = run(8, false);
    assert!(slow.slow_trigger && matches!(slow.completion, Some(Completion::Rendered)));
    let periodic = run(9, true);
    assert!(!periodic.slow_trigger && periodic.completion.is_some());
    let hook = now + Duration::from_millis(12);
    let no_read = PresentTrace::finish([now, now, now, hook, hook], false, None, || panic!());
    assert!(!no_read.slow_trigger);
}
pub struct Decoder {
    pub(crate) trace: Option<PresentTrace>,
    pub(crate) acquire_progress: [u64; 4],
    pub(crate) before_fifo: [u64; 3],
    context: Arc<Context>,
    stream: Option<Stream>,
    av1: Option<Box<av1::Stream>>,
    hdr: bool,
    expected: Option<evoparseq_core::config::Video>,
    requested: (u32, u32),
    hevc: Option<Box<(lowlat_decode::hevc::Stream, hevc_parameters::Headers)>>,
    codec: crate::video_stream::Codec,
    session: Option<session::Session>,
    pipeline: Arc<wgpu::RenderPipeline>,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    selection: output::Selection,
    frame: Option<Arc<Frame>>,
    frames: Vec<Arc<Frame>>,
    presentation: Option<((u32, u32), [u32; 4], bool, u8)>,
    srgb: bool,
    pub decoded: u64,
    completed_in_session: u64,
    presented: u64,
    present_call: crate::video_output::Timing,
    acquire: crate::video_output::Timing,
    pub(crate) acquire_timeouts: u64,
    prepare: crate::video_output::Timing,
    output_depth: Option<u8>,
}

/// Negative Vulkan result status on a completed decode submission.
#[derive(Debug)]
pub(crate) struct RejectedPicture(pub i32);
impl std::fmt::Display for RejectedPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Vulkan rejected picture (status {})", self.0)
    }
}
impl std::error::Error for RejectedPicture {}

fn acquired_texture<T>(
    texture: std::result::Result<T, wgpu::SurfaceError>,
    timeouts: &mut u64,
) -> Result<Option<T>> {
    match texture {
        Ok(target) => Ok(Some(target)),
        Err(wgpu::SurfaceError::Timeout) => {
            *timeouts += 1;
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
#[test]
fn only_surface_timeouts_skip_the_current_update() {
    let mut count = 0;
    assert_eq!(
        acquired_texture::<u8>(Err(wgpu::SurfaceError::Timeout), &mut count).unwrap(),
        None
    );
    assert_eq!(acquired_texture(Ok(7), &mut count).unwrap(), Some(7));
    for err in [
        wgpu::SurfaceError::Lost,
        wgpu::SurfaceError::Outdated,
        wgpu::SurfaceError::OutOfMemory,
    ] {
        assert!(
            acquired_texture::<u8>(Err(err), &mut count)
                .unwrap_err()
                .is::<wgpu::SurfaceError>()
        );
    }
    assert_eq!(count, 1);
}
struct Frame {
    pipeline: Arc<wgpu::RenderPipeline>,
    bindings: wgpu::BindGroup,
    sync: Option<Arc<sync::Sync>>,
    surface: usize,
    size: (u32, u32),
}

fn describe_decoder(
    report: &mut crate::video_output::Snapshot,
    codec: crate::video_stream::Codec,
    format: Option<crate::video_format::Format>,
) {
    use crate::video_stream::Codec;
    report.decoder_initialized = format.is_some();
    report.gpu_surface_output = format.is_some();
    report.hardware_decode = None;
    report.codec = format.map(|_| codec);
    report.decoder = match report.codec {
        Some(Codec::H264) => Some("Vulkan Video H.264"),
        Some(Codec::Av1) => Some("Vulkan Video AV1"),
        Some(Codec::Hevc) => Some("Vulkan Video HEVC"),
        _ => None,
    };
    report.renderer = format.map(|f| f.renderer());
    report.native_decoder_surface = format.map(|f| f.surface());
    report.decoded_bit_depth = format.map(|f| if f.ten_bit { 10 } else { 8 });
    report.decoded_chroma = format.map(|f| f.chroma());
}
fn acquire_bucket(before: Option<bool>, after: impl FnOnce() -> Option<bool>) -> usize {
    match before {
        Some(true) => 0,
        Some(false) => match after() {
            Some(true) => 1,
            Some(false) => 2,
            None => 3,
        },
        None => 3,
    }
}
#[test]
fn acquisition_progress_preserves_unknown_samples() {
    assert_eq!(acquire_bucket(None, || panic!()), 3);
    assert_eq!(acquire_bucket(Some(true), || panic!()), 0);
    for (after, index) in [(Some(true), 1), (Some(false), 2), (None, 3)] {
        assert_eq!(acquire_bucket(Some(false), || after), index);
    }
}
impl Decoder {
    pub fn new(context: Arc<Context>, format: wgpu::TextureFormat) -> Self {
        let device = &context.device;
        let layout = crate::video_planes::layout(device);
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("H.264 presentation"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("NV12 to SDR output"),
            source: wgpu::ShaderSource::Wgsl(include_str!("present.wgsl").into()),
        });
        let pipeline = Arc::new(
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Original decoder surface presentation"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview: None,
                cache: None,
            }),
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Video scaling"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            context,
            stream: None,
            av1: None,
            hdr: false,
            expected: None,
            requested: (0, 0),
            hevc: None,
            codec: crate::video_stream::Codec::H264,
            session: None,
            pipeline,
            layout,
            sampler,
            selection: output::Selection::default(),
            frame: None,
            frames: Vec::new(),
            presentation: None,
            srgb: format.is_srgb(),
            decoded: 0,
            completed_in_session: 0,
            presented: 0,
            trace: None,
            acquire_progress: [0; 4],
            before_fifo: [0; 3],
            present_call: Default::default(),
            acquire: Default::default(),
            acquire_timeouts: 0,
            prepare: Default::default(),
            output_depth: match format {
                wgpu::TextureFormat::Rgba8Unorm
                | wgpu::TextureFormat::Rgba8UnormSrgb
                | wgpu::TextureFormat::Bgra8Unorm
                | wgpu::TextureFormat::Bgra8UnormSrgb => Some(8),
                wgpu::TextureFormat::Rgb10a2Unorm => Some(10),
                _ => None,
            },
        }
    }

    pub fn for_stream(
        context: Arc<Context>,
        format: wgpu::TextureFormat,
        video: evoparseq_core::config::Video,
        requested: (u32, u32),
    ) -> Self {
        let mut decoder = Self::new(context, format);
        decoder.hdr = video.hdr;
        decoder.expected = Some(video);
        decoder.requested = requested;
        decoder
    }
    // Retire references before the session. Retain the device, pipeline
    // and cumulative counters across a recovery or generation boundary.
    pub(crate) fn reset_stream(&mut self) {
        self.frame = None;
        self.frames.clear();
        self.presentation = None;
        self.session = None;
        self.selection = Default::default();
        self.stream = None;
        self.av1 = None;
        self.hevc = None;
        self.completed_in_session = 0;
        self.acquire.latest_ms = 0.;
    }

    pub fn frame_size(&self) -> Option<(u32, u32)> {
        self.frame
            .as_ref()
            .map(|frame| frame.size)
            .or_else(|| self.presentation.map(|key| key.0))
    }
    pub fn wait_for_slot(&mut self) -> Result<()> {
        if let Some(session) = &mut self.session {
            session.wait_for_slot()?;
        }
        Ok(())
    }
    pub fn available(&mut self) -> Result<usize> {
        if let Some(session) = &mut self.session {
            let count = session.available()?;
            let done = session.completed();
            self.decoded += done - self.completed_in_session;
            self.completed_in_session = done;
            Ok(count)
        } else {
            Ok(1)
        }
    }
    pub fn submit_oriented(
        &mut self,
        bytes: &[u8],
        codec: crate::video_stream::Codec,
        rotation: u8,
    ) -> Result<bool> {
        ensure!(rotation <= 3, "Invalid video rotation");
        use crate::video_stream::Codec;
        ensure!(
            self.session.is_none() || self.codec == codec,
            "Unexpected video codec change"
        );
        self.codec = codec;
        let (visible, crop, full_range, output) = match codec {
            Codec::H264 => {
                let stream = self.stream.get_or_insert_with(Stream::new);
                let mut read = stream
                    .read(bytes)
                    .map_err(|e| anyhow::anyhow!("H.264 parsing: {e:?}"))?;
                if read == Read::FormatChanged {
                    if let Some(session) = &mut self.session {
                        session.finish()?;
                    }
                    if let Some(session) = &self.session {
                        self.decoded += session.completed() - self.completed_in_session;
                    }
                    self.completed_in_session = 0;
                    self.selection.clear(&mut stream.dpb);
                    self.frame = None;
                    self.frames.clear();
                    self.presentation = None;
                    self.session = None;
                    read = stream
                        .read(bytes)
                        .map_err(|e| anyhow::anyhow!("H.264 format change: {e:?}"))?;
                }
                if read != Read::Picture {
                    return Ok(false);
                }
                let job = stream.job().context("H.264 picture unavailable")?;
                ensure!(
                    job.sps.vui.max_num_reorder_frames.unwrap_or(0) == 0,
                    "Low-latency H.264 requires no reordered frames"
                );
                if self.session.is_none() {
                    self.session = Some(session::Session::new(self.context.clone(), &job.sps)?);
                }
                self.session.as_mut().unwrap().decode(job, bytes)?;
                let result = (
                    job.sps.visible(),
                    job.sps.crop.unwrap_or_default(),
                    job.sps.vui.video_full_range,
                );
                stream
                    .finish()
                    .map_err(|e| anyhow::anyhow!("H.264 reference state: {e:?}"))?;
                (
                    result.0,
                    result.1,
                    result.2,
                    self.selection.latest(&mut stream.dpb),
                )
            }
            Codec::Av1 => {
                let stream = self.av1.get_or_insert_with(Default::default);
                let Some(p) = stream.read(bytes)? else {
                    return Ok(false);
                };
                ensure!(
                    self.expected
                        .is_none_or(|v| v.matches_samples(if p.ten_bit() { 10 } else { 8 }, 1)),
                    "AV1 stream format differs from request"
                );
                if p.changed
                    && let Some(old) = &mut self.session
                {
                    old.finish()?;
                    self.decoded += old.completed() - self.completed_in_session;
                    self.completed_in_session = 0;
                    self.frame = None;
                    self.frames.clear();
                    self.presentation = None;
                    self.session = None;
                }
                if self.session.is_none() {
                    self.session = Some(session::Session::new_av1(self.context.clone(), &p)?);
                }
                let session = self.session.as_mut().unwrap();
                let mut visible = p.extent();
                ensure!(
                    visible.0 <= session.size.0 && visible.1 <= session.size.1,
                    "AV1 changed extent without a sequence header"
                );
                if self.requested == (1920, 1080) && visible == (1920, 1082) {
                    visible.1 = 1080;
                }
                session.decode_av1(&p, bytes)?;
                stream.finish(&p)?;
                (
                    visible,
                    [0; 4],
                    p.sequence.color_config.color_range,
                    Some(p.target.slot),
                )
            }
            Codec::Hevc => {
                let state = self.hevc.get_or_insert_with(|| {
                    Box::new((
                        lowlat_decode::hevc::Stream::new(),
                        hevc_parameters::Headers::default(),
                    ))
                });
                let (stream, headers) = state.as_mut();
                headers.observe(bytes)?;
                let mut read = stream
                    .read(bytes)
                    .map_err(|e| anyhow::anyhow!("HEVC parsing: {e:?}"))?;
                if read == lowlat_decode::hevc::Read::FormatChanged {
                    if let Some(session) = &mut self.session {
                        session.finish()?;
                    }
                    if let Some(session) = &self.session {
                        self.decoded += session.completed() - self.completed_in_session;
                    }
                    self.completed_in_session = 0;
                    self.selection.clear(&mut stream.dpb);
                    self.frame = None;
                    self.frames.clear();
                    self.presentation = None;
                    self.session = None;
                    read = stream
                        .read(bytes)
                        .map_err(|e| anyhow::anyhow!("HEVC format change: {e:?}"))?;
                }
                if read != lowlat_decode::hevc::Read::Picture {
                    return Ok(false);
                }
                let job = stream.job().context("HEVC picture unavailable")?;
                hevc_parameters::validate(&job.sps)?;
                ensure!(
                    self.expected.is_none_or(|v| v.matches_samples(
                        8 + u32::from(job.sps.bit_depth_luma_minus8),
                        u32::from(job.sps.chroma_format_idc)
                    )),
                    "HEVC stream format differs from request"
                );
                if self.session.is_none() {
                    let (_, header) = headers.active(&job.sps)?;
                    self.session = Some(session::Session::new_hevc(
                        self.context.clone(),
                        &job.sps,
                        header,
                    )?);
                }
                self.session
                    .as_mut()
                    .unwrap()
                    .decode_hevc(job, headers, bytes)?;
                let result = (
                    job.sps.visible(),
                    job.sps.conformance_window.unwrap_or_default(),
                    job.sps.video_full_range,
                );
                stream
                    .finish()
                    .map_err(|e| anyhow::anyhow!("HEVC reference state: {e:?}"))?;
                let output = self.selection.latest(&mut stream.dpb);
                (result.0, result.1, result.2, output)
            }
        };
        let session = self.session.as_ref().unwrap();
        let key = (visible, crop, full_range, rotation);
        if session.direct.is_some() {
            check_direct_layout(rotation, full_range, crop)?;
            self.presentation = Some(key);
            return Ok(output.is_some());
        }
        if self.presentation != Some(key) {
            self.frames.clear();
            let count = if session.full_chroma {
                session.planes.len()
            } else {
                session.textures.len()
            };
            for surface in 0..count {
                let [y, uv, v] = session.views(surface);
                let mut values = crate::video_layout::presentation(
                    session.format(),
                    session.size,
                    visible,
                    crop,
                    full_range,
                    self.srgb,
                    rotation,
                );
                if self.hdr {
                    values[7] += 4.;
                }
                use wgpu::util::DeviceExt;
                let constants: Vec<u8> = values
                    .iter()
                    .flat_map(|value| value.to_ne_bytes())
                    .collect();
                let uniform =
                    self.context
                        .device
                        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("Video range and crop"),
                            contents: &constants,
                            usage: wgpu::BufferUsages::UNIFORM,
                        });
                let bindings = crate::video_planes::bindings(
                    &self.context.device,
                    &self.layout,
                    [&y, &uv, &v],
                    &self.sampler,
                    &uniform,
                );
                self.frames.push(Arc::new(Frame {
                    pipeline: self.pipeline.clone(),
                    bindings,
                    sync: session.sync.clone(),
                    surface,
                    size: if rotation & 1 != 0 {
                        (visible.1, visible.0)
                    } else {
                        visible
                    },
                }));
            }
            self.presentation = Some(key);
        }
        if let Some(slot) = output {
            if let Some(sync) = &session.sync {
                sync.select(slot);
            }
            self.frame = Some(
                self.frames
                    .get(slot)
                    .context("Invalid presentation surface")?
                    .clone(),
            );
        }
        Ok(output.is_some())
    }

    pub(crate) fn last_present_cost(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(self.present_call.latest_ms / 1000.)
    }
    pub(crate) fn last_acquire(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(self.acquire.latest_ms / 1000.)
    }

    pub(crate) fn decode_timings(&self) -> Option<serde_json::Value> {
        self.session.as_ref().and_then(session::Session::timings)
    }
    pub fn snapshot(&self, report: &mut crate::video_output::Snapshot) {
        report.enabled = true;
        report.frames_decoded = self.decoded;
        report.frames_presented = self.presented;
        report.local_timing.present_call = self.present_call.clone();
        report.local_timing.swapchain_acquire = crate::video_output::SampleTime {
            count: self.acquire.count,
            latest_ms: self.acquire.latest_ms,
        };
        report.local_timing.swapchain_acquire_peak_ms = self.acquire.peak_ms;
        report.local_timing.presentation_prepare = self.prepare.clone();
        describe_decoder(
            report,
            self.codec,
            self.session.as_ref().map(|session| session.format()),
        );
        report.display_rgb_bit_depth = self.output_depth;
        report.adapter = Some(self.context.adapter_name.clone());
        report.presentation_mode = Some(if self.context.direct.is_some() {
            if self.hdr {
                "Wayland DMA-BUF / BT.2020 PQ"
            } else {
                "Wayland DMA-BUF"
            }
        } else if self.hdr {
            "Vulkan HDR10 / BT.2020 PQ / FIFO requested, maximum frame latency 1 requested"
        } else {
            "Vulkan / FIFO requested, maximum frame latency 1 requested"
        });
        let pool = self.session.as_ref().and_then(|s| s.direct.as_ref());
        describe_output(
            report,
            self.context.direct.is_some(),
            pool.and_then(|_| self.frame_size()),
            pool.is_some_and(|p| p.presented),
        );
        if let Some(frame) = &self.frame {
            report.width = Some(frame.size.0);
            report.height = Some(frame.size.1);
        }
        if let Some(session) = &self.session {
            if let Some(t) = session.residence() {
                report.local_timing.decoder_residence = t.clone();
            }
            report.native_graphics_wait = Some(session.graphics_wait.clone());
            report.native_decode_wait = Some(session.decode_wait.clone());
        }
    }

    /// Present only a freshly selected decoder output. The draw samples the
    /// original planes directly into the swapchain, including color conversion.
    pub fn present(&mut self, surface: &wgpu::Surface<'_>, size: (u32, u32)) -> Result<bool> {
        self.present_with(surface, size, |_, _| {})
    }
    pub(crate) fn present_direct(
        &mut self,
        attach: impl FnOnce(&wayland_client::protocol::wl_buffer::WlBuffer) -> Result<()>,
    ) -> Result<Option<bool>> {
        let Some(pool) = self.session.as_mut().and_then(|s| s.direct.as_mut()) else {
            return Ok(None);
        };
        let shown = pool.present(&mut self.present_call, attach)?;
        self.presented += u64::from(shown);
        Ok(Some(shown))
    }
    pub(crate) fn present_with(
        &mut self,
        surface: &wgpu::Surface<'_>,
        size: (u32, u32),
        before_present: impl FnOnce(&mut Self, bool),
    ) -> Result<bool> {
        self.trace = None;
        let Some(frame) = &self.frame else {
            return Ok(false);
        };
        let Some([l, t, r, b]) = (crate::viewport::Viewport {
            source: frame.size,
            client: size,
        })
        .rect() else {
            return Ok(false);
        };
        if frame
            .sync
            .as_ref()
            .is_some_and(|sync| !sync.selected(frame.surface))
        {
            return Ok(false);
        }
        // Decode was queued before acquire. Never wait for its fence here.
        let periodic = self.presented.is_multiple_of(32);
        let measured = periodic && crate::event_log::enabled();
        let pending = if measured {
            frame
                .sync
                .as_ref()
                .and_then(|s| s.decode_done(frame.surface))
        } else {
            None
        };
        let acquiring = std::time::Instant::now();
        let texture = surface.get_current_texture();
        self.acquire.record(acquiring.elapsed());
        let Some(target) = acquired_texture(texture, &mut self.acquire_timeouts)? else {
            return Ok(false);
        };
        let preparing = std::time::Instant::now();
        if measured {
            let index = acquire_bucket(pending, || {
                frame
                    .sync
                    .as_ref()
                    .and_then(|s| s.decode_done(frame.surface))
            });
            self.acquire_progress[index] += 1;
        }
        let view = target.texture.create_view(&Default::default());
        let mut commands = self
            .context
            .device
            .create_command_encoder(&Default::default());
        {
            let mut pass = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Vulkan Video presentation"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_viewport(l as f32, t as f32, (r - l) as f32, (b - t) as f32, 0., 1.);
            pass.set_pipeline(&frame.pipeline);
            pass.set_bind_group(0, &frame.bindings, &[]);
            pass.draw(0..3, 0..1);
        }
        let commands = commands.finish();
        let queue = &self.context.queue;
        let dependency = frame.sync.as_ref().and_then(|sync| {
            sync.prepare_submit(frame.surface);
            sync.before_submit(queue)
        });
        queue.submit([commands]);
        if let Some(sync) = &frame.sync {
            sync.after_submit();
        }
        self.prepare.record(preparing.elapsed());
        // The draw has its graphics timeline value now. Keep its sync alive
        // even if the decoder selects another surface before FIFO present.
        let drawn = frame.sync.clone();
        let hook = std::time::Instant::now();
        before_present(self, dependency.is_some());
        let before_fifo = if measured {
            dependency.and_then(|values| drawn.as_ref()?.completed_at_return(values))
        } else {
            None
        };
        if let Some(state) = before_fifo {
            self.before_fifo[state as usize] += 1;
        }
        let start = std::time::Instant::now();
        target.present();
        let returned = std::time::Instant::now();
        let elapsed = returned.duration_since(start);
        self.present_call.record(elapsed);
        if crate::event_log::enabled() {
            self.trace = Some(PresentTrace::finish(
                [acquiring, preparing, hook, start, returned],
                periodic,
                before_fifo,
                || dependency.and_then(|values| drawn.as_ref()?.completed_at_return(values)),
            ));
        }
        self.presented = self.presented.saturating_add(1);
        Ok(true)
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        self.frame = None;
        self.frames.clear();
        self.session = None;
    }
}

#[test]
fn startup_and_rebuild_do_not_report_an_assumed_decoder_format() {
    use crate::{video_format::Format, video_stream::Codec};
    let mut report = crate::video_output::Snapshot::default();
    for (codec, format, depth) in [
        (Codec::H264, Format::NV12, 8),
        (Codec::Av1, Format::NV12, 8),
        (
            Codec::Hevc,
            Format {
                full_chroma: true,
                ten_bit: true,
            },
            10,
        ),
    ] {
        describe_decoder(&mut report, codec, Some(format));
        assert_eq!(report.codec, Some(codec));
        assert_eq!(report.decoded_bit_depth, Some(depth));
        assert_eq!(report.native_decoder_surface, Some(format.surface()));
        assert_eq!(report.decoded_chroma, Some(format.chroma()));
        assert!(report.decoder_initialized && report.gpu_surface_output);
        assert!(report.hardware_decode.is_none());
        describe_decoder(&mut report, codec, None);
        assert!(report.decoder.is_none() && report.codec.is_none());
        assert!(report.native_decoder_surface.is_none() && report.renderer.is_none());
        assert!(report.decoded_bit_depth.is_none() && report.decoded_chroma.is_none());
        assert!(!report.decoder_initialized && !report.gpu_surface_output);
    }
}

fn describe_output(
    report: &mut crate::video_output::Snapshot,
    requested: bool,
    active_size: Option<(u32, u32)>,
    presented: bool,
) {
    if let Some(size) = active_size {
        report.width = Some(size.0);
        report.height = Some(size.1);
        report.renderer = Some("Vulkan Video / Wayland DMA-BUF");
        report.presentation_mode = Some("Original decoder surface");
        report.zero_copy_status = Some(if presented { "Active" } else { "Starting" }.into());
    } else if requested {
        report.zero_copy_status = Some("Starting".into());
    }
}
#[test]
fn direct_diagnostics_follow_the_selected_output() {
    let mut report = crate::video_output::Snapshot::default();
    describe_output(&mut report, false, None, false);
    assert!(report.zero_copy_status.is_none());
    describe_output(&mut report, true, None, true);
    assert_eq!(report.zero_copy_status.as_deref(), Some("Starting"));
    for (presented, label) in [(false, "Starting"), (true, "Active")] {
        describe_output(&mut report, true, Some((1920, 1080)), presented);
        assert_eq!(report.zero_copy_status.as_deref(), Some(label));
        assert_eq!((report.width, report.height), (Some(1920), Some(1080)));
        assert_eq!(report.presentation_mode, Some("Original decoder surface"));
    }
}

fn check_direct_layout(rotation: u8, full_range: bool, crop: [u32; 4]) -> Result<()> {
    if rotation != 0 || full_range || crop[0] != 0 || crop[2] != 0 {
        crate::event_log::record(
            "INFO",
            "zero_copy_unavailable",
            serde_json::json!({"stage":"unsupported_layout","rotation":rotation,"full_range":full_range,"crop":crop}),
        );
        anyhow::bail!(crate::presentation::ZERO_COPY_UNAVAILABLE);
    }
    Ok(())
}
#[test]
fn direct_layout_accepts_trailing_padding_but_requires_conversion_for_offsets() {
    for (rotation, range, crop, ok) in [
        (0, false, [0, 0, 0, 0], true),
        (0, false, [0, 0, 0, 8], true),
        (0, false, [0, 4, 0, 8], true),
        (1, false, [0; 4], false),
        (0, true, [0; 4], false),
        (0, false, [1, 0, 0, 0], false),
        (0, false, [0, 0, 1, 0], false),
    ] {
        let result = check_direct_layout(rotation, range, crop);
        assert_eq!(result.is_ok(), ok);
        if !ok {
            assert_eq!(
                result.unwrap_err().to_string(),
                crate::presentation::ZERO_COPY_UNAVAILABLE
            );
        }
    }
}
