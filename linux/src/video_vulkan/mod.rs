mod commands;
mod device;
mod hevc_parameters;
mod output;
mod parameters;
mod session;
mod surface_usage;
mod sync;

use anyhow::{Context as _, Result, ensure};
pub use device::{Context, adapters, create};
#[cfg(feature = "desktop-telemetry")]
#[path = "../legacy_present.rs"]
mod legacy_present;
use lowlat_decode::h264::{Read, Stream};
use std::sync::Arc;

/// Existing frontend wakeup registration; implementations retain their bounded queue.
pub trait Backlog {
    fn has_queued_video(&self) -> bool;
    fn defer_gpu(&self, ready: impl Fn() -> bool + Send + Sync + 'static);
}

pub struct Decoder {
    context: Arc<Context>,
    stream: Option<Stream>,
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
    presented: std::cell::Cell<u64>,
    profile: Option<u8>,
    output_depth: Option<u8>,
}

struct Frame {
    pipeline: Arc<wgpu::RenderPipeline>,
    bindings: wgpu::BindGroup,
    sync: Option<Arc<sync::Sync>>,
    surface: usize,
    size: (u32, u32),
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
            presented: std::cell::Cell::new(0),
            profile: None,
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

    /// Nonblocking retirement. The two native submission slots bound CPU/GPU
    /// lead without dropping compressed references or blocking the UI thread.
    pub fn defer_backlog(&self, playback: &impl Backlog) {
        if let Some(sync) = self
            .session
            .as_ref()
            .and_then(|session| session.sync.as_ref())
        {
            sync.defer_backlog(playback);
        }
    }
    pub fn frame_size(&self) -> Option<(u32, u32)> {
        self.frame.as_ref().map(|frame| frame.size)
    }
    pub fn finish_pending(&mut self) -> Result<()> {
        if let Some(session) = &mut self.session {
            session.finish()?;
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
    ) -> Result<usize> {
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
                    return self.available();
                }
                let job = stream.job().context("H.264 picture unavailable")?;
                ensure!(
                    job.sps.vui.max_num_reorder_frames.unwrap_or(0) == 0,
                    "Low-latency H.264 requires no reordered frames"
                );
                if self.session.is_none() {
                    self.session = Some(session::Session::new(self.context.clone(), &job.sps)?);
                }
                self.profile = Some(job.sps.profile_idc);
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
            Codec::Av1 => anyhow::bail!("AV1 is not negotiated on Linux"),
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
                    return self.available();
                }
                let job = stream.job().context("HEVC picture unavailable")?;
                hevc_parameters::validate(&job.sps)?;
                if self.session.is_none() {
                    let (_, header) = headers.active(&job.sps)?;
                    self.session = Some(session::Session::new_hevc(
                        self.context.clone(),
                        &job.sps,
                        header,
                    )?);
                }
                self.profile = Some(job.sps.profile_idc);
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
        if self.presentation != Some(key) {
            self.frames.clear();
            let count = if session.full_chroma {
                session.planes.len()
            } else {
                session.textures.len()
            };
            for surface in 0..count {
                let [y, uv, v] = session.views(surface);
                let values = crate::video_layout::presentation(
                    session.format(),
                    session.size,
                    visible,
                    crop,
                    full_range,
                    self.srgb,
                    rotation,
                );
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
        self.available()
    }

    /// CPU wall-clock waits, not GPU execution or scanout measurements.
    pub fn timing_summary(&self) -> String {
        self.session.as_ref().map_or_else(
            || format!("{} decoded pictures; decoder not initialized", self.decoded),
            |session| format!("{} decoded pictures; graphics wait last/avg/peak {:.1}/{:.1}/{:.1} ms; decode completion wait {:.1}/{:.1}/{:.1} ms",
                self.decoded, session.graphics_wait.latest_ms, session.graphics_wait.average_ms,
                session.graphics_wait.peak_ms, session.decode_wait.latest_ms,
                session.decode_wait.average_ms, session.decode_wait.peak_ms),
        )
    }

    pub fn snapshot(&self, report: &mut crate::video_output::Snapshot) -> Option<u8> {
        report.enabled = true;
        report.decoder_initialized = self.session.is_some();
        report.frames_decoded = self.decoded;
        report.frames_presented = self.presented.get();
        report.decoder = Some(match self.codec {
            crate::video_stream::Codec::H264 => "Vulkan Video H.264",
            crate::video_stream::Codec::Av1 => return None,
            crate::video_stream::Codec::Hevc => "Vulkan Video HEVC",
        });
        let format = self
            .session
            .as_ref()
            .map_or(crate::video_format::Format::NV12, |s| s.format());
        report.renderer = Some(format.renderer());
        report.native_decoder_surface = Some(format.surface());
        report.hardware_decode = None;
        report.gpu_surface_output = self.session.is_some();
        report.decoded_bit_depth = self
            .session
            .as_ref()
            .map(|s| if s.ten_bit { 10 } else { 8 });
        report.decoded_chroma = self.session.as_ref().map(|s| s.format().chroma());
        report.display_rgb_bit_depth = self.output_depth;
        report.codec = Some(self.codec);
        report.adapter = Some(self.context.adapter_name.clone());
        report.presentation_mode = Some(
            match self
                .context
                .frame_latency
                .load(std::sync::atomic::Ordering::Acquire)
            {
                1 => {
                    "Vulkan / vsync; requested maximum frame latency 1 (driver/compositor controlled)"
                }
                3 => {
                    "Vulkan / adaptive presentation requested (AutoNoVsync); monitor VRR/scanout unverified"
                }
                2 => {
                    "Vulkan / vsync; requested maximum frame latency 2 (driver/compositor controlled)"
                }
                _ => "Vulkan / compositor-managed (vsync requested)",
            },
        );
        report.vsr_status = Some("Not enabled on Linux");
        if let Some(frame) = &self.frame {
            report.width = Some(frame.size.0);
            report.height = Some(frame.size.1);
        }
        if let Some(session) = &self.session {
            report.native_graphics_wait = Some(session.graphics_wait.clone());
            report.native_decode_wait = Some(session.decode_wait.clone());
        }
        self.profile
    }

    /// Present only a freshly selected decoder output. The draw samples the
    /// original planes directly into the swapchain, including color conversion.
    pub fn present(&self, surface: &wgpu::Surface<'_>, size: (u32, u32)) -> Result<bool> {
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
        let target = match surface.get_current_texture() {
            Ok(target) => target,
            Err(wgpu::SurfaceError::Timeout) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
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
        if let Some(sync) = &frame.sync {
            sync.prepare_submit(frame.surface);
            sync.before_submit(queue);
        }
        queue.submit([commands]);
        if let Some(sync) = &frame.sync {
            sync.after_submit();
        }
        target.present();
        self.presented.set(self.presented.get().saturating_add(1));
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
