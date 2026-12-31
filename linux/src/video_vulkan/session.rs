use super::timings::{Stamp, Timings};
use super::{device::Context, direct::Stage, parameters};
use anyhow::{Context as _, Result, ensure};
use ash::vk::{self, native as n};
use lowlat_decode::h264::{Job, dpb::MAX_FRAMES, pps::Pps, sps::Sps};
use std::sync::{Arc, Mutex, OnceLock};

fn decoded_status(value: i32) -> Result<()> {
    if value < 0 {
        return Err(super::RejectedPicture(value).into());
    }
    ensure!(value > 0, "Vulkan status unavailable after fence");
    Ok(())
}

#[test]
fn only_negative_completed_status_is_a_picture_rejection() {
    assert!(decoded_status(1).is_ok());
    assert!(
        decoded_status(-1)
            .unwrap_err()
            .is::<super::RejectedPicture>()
    );
    assert!(
        !decoded_status(0)
            .unwrap_err()
            .is::<super::RejectedPicture>()
    );
}

// Drain every completed job. A fatal error takes precedence over a
// recoverable picture rejection regardless of slot order.
fn accept_status(status: i32, failure: &mut Option<anyhow::Error>) -> bool {
    let Err(error) = decoded_status(status) else {
        return true;
    };
    if failure.as_ref().is_none_or(|first| {
        first.is::<super::RejectedPicture>() && !error.is::<super::RejectedPicture>()
    }) {
        *failure = Some(error);
    }
    false
}
#[test]
fn mixed_completed_slots_preserve_fatal_status() {
    for sequence in [[-1, 1, 0], [0, -1, 1], [-1, -2, 1]] {
        let mut failure = None;
        for status in sequence {
            assert_eq!(accept_status(status, &mut failure), status == 1)
        }
        let error = failure.unwrap();
        assert_eq!(error.is::<super::RejectedPicture>(), !sequence.contains(&0));
        if !sequence.contains(&0) {
            assert_eq!(error.to_string(), "Vulkan rejected picture (status -1)");
        }
    }
}
const WAIT_NS: u64 = 100_000_000;
pub(super) const MAX_INPUT: u64 = crate::video_output::MAX_BYTES as u64;

pub struct Session {
    resources: Option<Box<Resources>>,
    pub(super) direct: Option<super::direct::Pool>,
    pub textures: Vec<wgpu::Texture>,
    pub planes: Vec<[wgpu::Texture; 3]>,
    pub sync: Option<Arc<super::sync::Sync>>,
    pub size: (u32, u32),
    pub ten_bit: bool,
    pub full_chroma: bool,
    alignment: u64,
    initialized: bool,
    slot_ids: [Option<u32>; MAX_FRAMES],
    slot_count: u32,
    last_sets: Option<(Sps, Pps)>,
    last_hevc: Option<
        Box<(
            lowlat_decode::hevc::sps::Sps,
            lowlat_decode::hevc::pps::Pps,
            u64,
        )>,
    >,
    pub graphics_wait: crate::video_output::Timing,
    pub decode_wait: crate::video_output::Timing,
}

struct Resources {
    context: Arc<Context>,
    sync: Option<Arc<super::sync::Sync>>,
    session: vk::VideoSessionKHR,
    parameters: vk::VideoSessionParametersKHR,
    session_memory: Vec<vk::DeviceMemory>,
    images: Vec<Arc<Image>>,
    outputs: Vec<Arc<Image>>,
    surfaces: crate::video_profile::Surfaces,
    direct_slot: Option<usize>,
    reference_initialized: [bool; MAX_FRAMES],
    jobs: Vec<Submission>,
    active: usize,
    completed: u64,
    timings: Timings,
    residence: crate::video_output::Timing,
    pool: vk::CommandPool,
}

struct Submission {
    stamp: Stamp,
    mapping: Option<super::submission::Mapping>,
    buffer: vk::Buffer,
    buffer_memory: vk::DeviceMemory,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    query: vk::QueryPool,
    pending: bool,
    started: std::time::Instant,
}

struct Image {
    context: Arc<Context>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

impl Drop for Image {
    fn drop(&mut self) {
        // Imported textures retain their allocation until the final plane view
        // and every submitted render command have released it.
        unsafe {
            self.context.raw.destroy_image_view(self.view, None);
            self.context.raw.destroy_image(self.image, None);
            self.context.raw.free_memory(self.memory, None);
        }
    }
}
impl Resources {
    fn new(context: Arc<Context>) -> Result<Self> {
        let sync = if context.timeline_sync {
            Some(super::sync::Sync::new(context.clone())?)
        } else {
            None
        };
        Ok(Self {
            context,
            sync,
            session: vk::VideoSessionKHR::null(),
            parameters: vk::VideoSessionParametersKHR::null(),
            session_memory: Vec::new(),
            images: Vec::new(),
            outputs: Vec::new(),
            surfaces: crate::video_profile::Surfaces {
                layered: false,
                distinct: false,
            },
            direct_slot: None,
            reference_initialized: [false; MAX_FRAMES],
            jobs: Vec::new(),
            active: 0,
            completed: 0,
            timings: Timings::default(),
            residence: Default::default(),
            pool: vk::CommandPool::null(),
        })
    }

    fn reap(&mut self, block: bool) -> Result<()> {
        let mut rejected = None;
        for job in &mut self.jobs {
            if !job.pending {
                continue;
            }
            let done = unsafe {
                if block {
                    self.context
                        .raw
                        .wait_for_fences(&[job.fence], true, WAIT_NS)?;
                    true
                } else {
                    self.context.raw.get_fence_status(job.fence)?
                }
            };
            if !done {
                ensure!(
                    job.started.elapsed() < std::time::Duration::from_nanos(WAIT_NS),
                    "Vulkan decode completion timeout"
                );
                continue;
            }
            if job.query != vk::QueryPool::null() {
                let mut status = vk::QueryResultStatusKHR::NOT_READY;
                unsafe {
                    self.context.raw.get_query_pool_results(
                        job.query,
                        0,
                        std::slice::from_mut(&mut status),
                        vk::QueryResultFlags::WITH_STATUS_KHR,
                    )?;
                }
                // The fence has retired this job even when decoding failed.
                // Drain other completed jobs so Drop never retries this status.
                job.pending = false;
                if !accept_status(status.as_raw(), &mut rejected) {
                    continue;
                }
            }
            unsafe {
                job.stamp.completed(
                    &self.context.raw,
                    self.context.timestamp_bits,
                    self.context.timestamp_period,
                    &mut self.timings,
                );
            }
            // Observed submit-to-fence time includes polling delay; it is not GPU execution time.
            self.residence.record(job.started.elapsed());
            job.pending = false;
            self.completed += 1;
        }
        rejected.map_or(Ok(()), Err)
    }
    fn wait(&mut self) -> Result<()> {
        self.reap(true)
    }
    fn select(&mut self) -> Result<()> {
        self.reap(false)?;
        self.active = self
            .jobs
            .iter()
            .position(|job| !job.pending)
            .context("Vulkan submission ring is busy")?;
        Ok(())
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        // Only destroyed after all decode and graphics submissions completed.
        unsafe {
            let raw = &self.context.raw;
            for job in &mut self.jobs {
                if job.mapping.take().is_some() {
                    raw.unmap_memory(job.buffer_memory);
                }
                raw.destroy_query_pool(job.stamp.pool, None);
                raw.destroy_fence(job.fence, None);
                raw.destroy_query_pool(job.query, None);
                raw.destroy_buffer(job.buffer, None);
                raw.free_memory(job.buffer_memory, None);
            }
            raw.destroy_command_pool(self.pool, None);
            self.context
                .video
                .destroy_video_session_parameters(self.parameters, None);
            self.context.video.destroy_video_session(self.session, None);
            for memory in &self.session_memory {
                raw.free_memory(*memory, None);
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut resources) = self.resources.take() {
            // A rejected picture is already fenced. Only an incomplete
            // drain, device error or graphics wait can leave work in flight.
            let drained = resources.wait().is_ok() || resources.jobs.iter().all(|job| !job.pending);
            if !drained || resources.context.wait_graphics().is_err() {
                // A timed-out driver may still own these objects. Retain their
                // device as well, rather than freeing GPU-visible memory early.
                static RETIRED: OnceLock<Mutex<Vec<Box<Resources>>>> = OnceLock::new();
                RETIRED
                    .get_or_init(Default::default)
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(resources);
                return;
            }
            self.textures.clear();
            self.planes.clear();
        }
    }
}

impl Session {
    pub fn format(&self) -> crate::video_format::Format {
        crate::video_format::Format {
            full_chroma: self.full_chroma,
            ten_bit: self.ten_bit,
        }
    }
    pub fn views(&self, surface: usize) -> [wgpu::TextureView; 3] {
        let textures = if self.full_chroma {
            self.planes[surface].each_ref()
        } else {
            [&self.textures[surface]; 3]
        };
        crate::video_planes::views(textures, self.format(), self.output_layer(surface))
    }
    pub fn output_layer(&self, slot: usize) -> u32 {
        self.resources.as_ref().map_or(0, |resources| {
            if resources.surfaces.layered && !resources.surfaces.distinct {
                slot as u32
            } else {
                0
            }
        })
    }
    pub fn available(&mut self) -> Result<usize> {
        let resources = self.resources.as_mut().context("Video session closed")?;
        resources.reap(false)?;
        Ok(resources.jobs.iter().filter(|job| !job.pending).count())
    }
    pub fn wait_for_slot(&mut self) -> Result<()> {
        let resources = self.resources.as_mut().context("Video session closed")?;
        if let Some(job) = resources
            .jobs
            .iter()
            .filter(|j| j.pending)
            .min_by_key(|j| j.started)
        {
            // SAFETY: this session owns the submitted fence, device and command pool
            // until reap has observed completion. No concurrent reset is possible.
            unsafe {
                resources
                    .context
                    .raw
                    .wait_for_fences(&[job.fence], true, WAIT_NS)?;
            }
            resources.reap(false)?;
        }
        Ok(())
    }
    pub fn finish(&mut self) -> Result<()> {
        self.resources
            .as_mut()
            .context("Video session closed")?
            .wait()
    }
    pub fn timings(&self) -> Option<serde_json::Value> {
        let r = self.resources.as_ref()?;
        Some(
            r.timings
                .report(r.jobs.iter().any(|j| j.stamp.pool != vk::QueryPool::null())),
        )
    }
    pub fn residence(&self) -> Option<&crate::video_output::Timing> {
        self.resources.as_ref().map(|r| &r.residence)
    }
    pub fn completed(&self) -> u64 {
        self.resources.as_ref().map_or(0, |r| r.completed)
    }
    pub fn new(context: Arc<Context>, sps: &Sps) -> Result<Self> {
        parameters::sps(sps, &parameters::scaling(&sps.scaling))?;
        Self::open(
            context,
            Sequence::H264(sps),
            (sps.coded_width(), sps.coded_height()),
            false,
            false,
        )
    }
    pub fn new_hevc(
        context: Arc<Context>,
        sps: &lowlat_decode::hevc::sps::Sps,
        header: &super::hevc_parameters::Header,
    ) -> Result<Self> {
        super::hevc_parameters::validate(sps)?;
        Self::open(
            context,
            Sequence::Hevc(sps, header),
            (sps.width, sps.height),
            sps.bit_depth_luma_minus8 == 2,
            sps.chroma_format_idc == 3,
        )
    }

    pub fn new_av1(context: Arc<Context>, p: &super::av1::Picture) -> Result<Self> {
        let mut session = Self::open(context, Sequence::Av1(p), p.extent(), p.ten_bit(), false)?;
        let r = session.resources.as_mut().context("Video session closed")?;
        r.parameters = p.with_sequence(|seq| {
            let mut codec = vk::VideoDecodeAV1SessionParametersCreateInfoKHR::default()
                .std_sequence_header(seq);
            // SAFETY: sequence fields and color/timing records live through creation.
            unsafe {
                r.context.video.create_video_session_parameters(
                    &vk::VideoSessionParametersCreateInfoKHR::default()
                        .video_session(r.session)
                        .push_next(&mut codec),
                    None,
                )
            }
        })?;
        Ok(session)
    }

    fn open(
        context: Arc<Context>,
        sequence: Sequence<'_>,
        size: (u32, u32),
        ten_bit: bool,
        full_chroma: bool,
    ) -> Result<Self> {
        open_session(
            context.direct.is_some(),
            &context.blocked,
            full_chroma && ten_bit,
            |direct| {
                Self::allocate(
                    context.clone(),
                    sequence,
                    size,
                    ten_bit,
                    full_chroma,
                    direct,
                )
            },
        )
    }
    fn allocate(
        context: Arc<Context>,
        sequence: Sequence<'_>,
        size: (u32, u32),
        ten_bit: bool,
        full_chroma: bool,
        direct: bool,
    ) -> Result<Self> {
        let resources = Box::new(Resources::new(context)?);
        let mut result = Self {
            direct: None,
            sync: resources.sync.clone(),
            resources: Some(resources),
            textures: Vec::new(),
            planes: Vec::new(),
            size,
            ten_bit,
            full_chroma,
            alignment: 1,
            initialized: false,
            slot_ids: [None; MAX_FRAMES],
            slot_count: 0,
            last_sets: None,
            last_hevc: None,
            graphics_wait: Default::default(),
            decode_wait: Default::default(),
        };

        unsafe { result.initialize(sequence, direct)? };
        Ok(result)
    }
    unsafe fn initialize(&mut self, sequence: Sequence<'_>, direct: bool) -> Result<()> {
        let format = crate::video_format::Format {
            full_chroma: self.full_chroma,
            ten_bit: self.ten_bit,
        };
        let pixel = crate::video_layout::pixel(format);
        let texture_format = if self.ten_bit {
            wgpu::TextureFormat::P010
        } else {
            wgpu::TextureFormat::NV12
        };
        let depth = if self.ten_bit {
            vk::VideoComponentBitDepthFlagsKHR::TYPE_10
        } else {
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8
        };
        let resources = self.resources.as_mut().context("Video session closed")?;
        let context = &resources.context;
        let raw = &context.raw;
        let mut h264 = vk::VideoDecodeH264ProfileInfoKHR::default()
            .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);
        let mut h265 =
            vk::VideoDecodeH265ProfileInfoKHR::default().std_profile_idc(format.hevc_profile());
        let mut usage = crate::video_profile::usage();
        let mut profile = vk::VideoProfileInfoKHR::default()
            .chroma_subsampling(crate::video_layout::chroma(format))
            .luma_bit_depth(depth)
            .chroma_bit_depth(depth)
            .push_next(&mut usage);
        let av1 = matches!(sequence, Sequence::Av1(_));
        let mut av1_profile = vk::VideoDecodeAV1ProfileInfoKHR::default().std_profile(0);
        let (references, level, hevc) = match sequence {
            Sequence::Av1(p) => {
                ensure!(
                    context.av1
                        && (!self.ten_bit
                            || context
                                .device
                                .features()
                                .contains(wgpu::Features::TEXTURE_FORMAT_P010)),
                    "AV1 Vulkan Video profile unavailable"
                );
                profile.video_codec_operation = vk::VideoCodecOperationFlagsKHR::DECODE_AV1;
                profile = profile.push_next(&mut av1_profile);
                (7, p.level(), false)
            }
            Sequence::H264(sps) => {
                h264.std_profile_idc = sps.profile_idc.into();
                profile.video_codec_operation = vk::VideoCodecOperationFlagsKHR::DECODE_H264;
                profile = profile.push_next(&mut h264);
                (
                    u32::from(sps.max_num_ref_frames),
                    parameters::level(sps.level_idc)?,
                    false,
                )
            }
            Sequence::Hevc(sps, header) => {
                ensure!(
                    context.hevc && (!self.ten_bit || context.hevc10),
                    "HEVC Vulkan Video is unavailable on the selected device/queue"
                );
                ensure!(
                    !self.full_chroma || context.formats.full_chroma(self.ten_bit),
                    "HEVC 4:4:4 original-surface Vulkan decoding is unavailable"
                );
                h265.std_profile_idc = sps.profile_idc.into();
                profile.video_codec_operation = vk::VideoCodecOperationFlagsKHR::DECODE_H265;
                profile = profile.push_next(&mut h265);
                (
                    u32::from(sps.max_dec_pic_buffering_minus1),
                    super::hevc_parameters::level_id(header.ptl.level)?,
                    true,
                )
            }
        };
        // Entry is needed only to load instance-level Vulkan Video dispatch.
        let entry = unsafe { ash::Entry::load()? };
        let video = ash::khr::video_queue::Instance::new(&entry, &context.instance);
        let mut codec_caps = vk::VideoDecodeH264CapabilitiesKHR::default();
        let mut hevc_caps = vk::VideoDecodeH265CapabilitiesKHR::default();
        let mut decode_caps = vk::VideoDecodeCapabilitiesKHR::default();
        let mut caps = vk::VideoCapabilitiesKHR::default().push_next(&mut decode_caps);
        let mut av1_caps = vk::VideoDecodeAV1CapabilitiesKHR::default();
        caps = if av1 {
            caps.push_next(&mut av1_caps)
        } else if hevc {
            caps.push_next(&mut hevc_caps)
        } else {
            caps.push_next(&mut codec_caps)
        };
        unsafe {
            (video.fp().get_physical_device_video_capabilities_khr)(
                context.physical,
                &profile,
                &mut caps,
            )
            .result()?
        };
        if hevc || av1 {
            let granularity = caps.picture_access_granularity;
            self.size = (
                self.size.0.div_ceil(granularity.width.max(1)) * granularity.width.max(1),
                self.size.1.div_ceil(granularity.height.max(1)) * granularity.height.max(1),
            );
        }
        let max_coded_extent = caps.max_coded_extent;
        let max_dpb_slots = caps.max_dpb_slots;
        let max_active_reference_pictures = caps.max_active_reference_pictures;
        let min_bitstream_buffer_size_alignment = caps.min_bitstream_buffer_size_alignment;
        let std_header_version = caps.std_header_version;
        let flags = caps.flags;
        if direct && crate::event_log::enabled() {
            let combined = vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
            let info = dpb_report(decode_caps.flags, flags, pixel, || unsafe {
                crate::video_profile::formats(&video, context.physical, &profile, combined)
            });
            crate::event_log::record(
                "INFO",
                "zero_copy_capabilities",
                serde_json::json!({"codec":if av1{"AV1"}else if hevc{"HEVC"}else{"H264"},"ten_bit":self.ten_bit,"max_slots":max_dpb_slots,"max_references":max_active_reference_pictures,"dpb":info}),
            );
        }
        resources.surfaces = crate::video_profile::original_surfaces(
            flags,
            max_dpb_slots,
            max_active_reference_pictures,
            decode_caps.flags,
        )?;
        ensure!(
            max_coded_extent.width >= self.size.0 && max_coded_extent.height >= self.size.1,
            "Stream exceeds Vulkan decoder dimensions"
        );
        ensure!(
            max_dpb_slots >= (if av1 { 9 } else { references + 1 })
                && max_active_reference_pictures >= references,
            "Insufficient Vulkan DPB capacity"
        );
        ensure!(
            (if av1 {
                av1_caps.max_level
            } else if hevc {
                hevc_caps.max_level_idc
            } else {
                codec_caps.max_level_idc
            }) >= level,
            "Stream level exceeds the Vulkan decoder limit"
        );
        self.slot_count = max_dpb_slots.min(MAX_FRAMES as u32);
        ensure!(!av1 || self.slot_count >= 9, "AV1 requires nine DPB slots");
        self.alignment = min_bitstream_buffer_size_alignment.max(1);
        let extent = vk::Extent2D {
            width: self.size.0,
            height: self.size.1,
        };
        let standard = vk::ExtensionProperties {
            extension_name: std_header_version.extension_name,
            spec_version: std_header_version.spec_version,
        };
        resources.session = unsafe {
            context.video.create_video_session(
                &vk::VideoSessionCreateInfoKHR::default()
                    .queue_family_index(context.decode_family)
                    .video_profile(&profile)
                    .picture_format(pixel)
                    .reference_picture_format(pixel)
                    .max_coded_extent(extent)
                    .max_dpb_slots(self.slot_count)
                    .max_active_reference_pictures(references.max(1))
                    .std_header_version(&standard),
                None,
            )?
        };
        let requirements = unsafe {
            context
                .video
                .get_video_session_memory_requirements(resources.session)?
        };
        let mut bindings = Vec::new();
        for requirement in requirements {
            let memory = unsafe {
                raw.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirement.memory_requirements.size)
                        .memory_type_index(context.memory_type(
                            requirement.memory_requirements.memory_type_bits,
                            vk::MemoryPropertyFlags::empty(),
                        )?),
                    None,
                )?
            };
            resources.session_memory.push(memory);
            bindings.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(requirement.memory_bind_index)
                    .memory(memory)
                    .memory_size(requirement.memory_requirements.size),
            );
        }
        unsafe {
            context
                .video
                .bind_video_session_memory(resources.session, &bindings)?
        };
        if direct {
            validate_export(decode_caps.flags, pixel, || unsafe {
                crate::video_profile::formats(
                    &video,
                    context.physical,
                    &profile,
                    vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
                )
            })?;
            let pool = super::direct::Pool::new(
                context.direct.as_ref().context("missing display")?,
                &context.instance,
                context.physical,
                profile,
                pixel,
                vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
            )?;
            // The output layout is selected separately from the reference layout.
            self.direct = Some(pool);
            // Fence completion in the existing single-job path precedes external ownership.
            self.sync = None;
        }
        let profiles = [profile];
        resources.surfaces = crate::video_profile::select_formats(
            &video,
            context.physical,
            &profile,
            resources.surfaces,
            decode_caps.flags,
            direct,
        )?;
        let graphics_family = unsafe { context.device.as_hal::<wgpu::hal::api::Vulkan>() }
            .context("Vulkan device unavailable")?
            .queue_family_index();
        let families = [context.decode_family, graphics_family];
        // Keep the parser's existing fixed slot bound and output lease. Distinct
        // output is written by the decode command itself, never copied by us.
        for output in [false, true] {
            if output && !resources.surfaces.distinct {
                continue;
            }
            let sampled = output || !resources.surfaces.distinct;
            let layers = if !output && resources.surfaces.layered {
                MAX_FRAMES as u32
            } else {
                1
            };
            let count = if layers > 1 { 1 } else { MAX_FRAMES };
            let usage = if output {
                resources.surfaces.output_usage()
            } else {
                resources.surfaces.reference_usage()
            };
            for _ in 0..count {
                let export = output && direct;
                let modifier = if export {
                    Some(
                        self.direct
                            .as_ref()
                            .context("missing display pool")?
                            .modifier,
                    )
                } else {
                    None
                };
                let image = DecoderImage {
                    sampled,
                    pixel,
                    extent,
                    layers,
                    usage,
                    families,
                    modifier,
                }
                .create(&profiles, |descriptor| unsafe {
                    raw.create_image(descriptor, None)
                })
                .context(Stage::Transient("image_create"))?;
                let mut allocation = Image {
                    context: context.clone(),
                    image,
                    memory: vk::DeviceMemory::null(),
                    view: vk::ImageView::null(),
                };
                let requirement = unsafe { raw.get_image_memory_requirements(image) };
                let memory = allocate_image_memory(
                    requirement,
                    export.then_some(image),
                    |bits, flags| context.memory_type(bits, flags),
                    |descriptor| unsafe { raw.allocate_memory(descriptor, None) },
                )
                .context(Stage::Transient("memory_allocate"))?;
                allocation.memory = memory;
                unsafe {
                    raw.bind_image_memory(image, memory, 0)
                        .context(Stage::Transient("image_bind"))?
                };
                let mut view_usage = vk::ImageViewUsageCreateInfo::default()
                    .usage(resources.surfaces.view_usage(output));
                let view = unsafe {
                    raw.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .push_next(&mut view_usage)
                            .image(image)
                            .view_type(if layers > 1 {
                                vk::ImageViewType::TYPE_2D_ARRAY
                            } else {
                                vk::ImageViewType::TYPE_2D
                            })
                            .format(pixel)
                            .subresource_range(
                                vk::ImageSubresourceRange::default()
                                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                                    .level_count(1)
                                    .layer_count(layers),
                            ),
                        None,
                    )
                    .context(Stage::Transient("view_create"))?
                };
                allocation.view = view;
                let allocation = Arc::new(allocation);
                let images = if output {
                    &mut resources.outputs
                } else {
                    &mut resources.images
                };
                images.extend((0..layers).map(|_| allocation.clone()));
                if export {
                    self.direct
                        .as_mut()
                        .unwrap()
                        .register(&context.instance, raw, image, memory, self.size)
                        .context(Stage::Transient("dma_buf_register"))?;
                    continue;
                }
                if !sampled {
                    continue;
                }
                let size = wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: layers,
                };
                if self.full_chroma {
                    let planes = unsafe {
                        crate::video_planes::borrow_444(
                            &context.device,
                            image,
                            size,
                            self.ten_bit,
                            allocation,
                        )?
                    };
                    self.planes.extend((0..layers).map(|_| planes.clone()));
                } else {
                    let texture = unsafe {
                        crate::video_planes::borrow(
                            &context.device,
                            image,
                            size,
                            texture_format,
                            None,
                            Box::new(move || drop(allocation)),
                        )?
                    };
                    self.textures.extend((0..layers).map(|_| texture.clone()));
                }
            }
        }
        if let Some(pool) = &mut self.direct {
            pool.ready()?;
        } else {
            // Establish wgpu's RESOURCE state before the first native decode.
            // Subsequent native operations restore SHADER_READ_ONLY_OPTIMAL.
            let mut encoder = context.device.create_command_encoder(&Default::default());
            encoder.transition_resources(
                std::iter::empty(),
                self.textures
                    .iter()
                    .take(
                        if resources.surfaces.layered && !resources.surfaces.distinct {
                            1
                        } else {
                            MAX_FRAMES
                        },
                    )
                    .map(|texture| wgpu::TextureTransition {
                        texture,
                        selector: None,
                        state: wgpu::TextureUses::RESOURCE,
                    }),
            );
            context.queue.submit([encoder.finish()]);
            context.wait_graphics()?;
        }
        resources.pool = unsafe {
            raw.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(context.decode_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?
        };
        for _ in 0..if self.sync.is_some() { 2 } else { 1 } {
            resources.jobs.push(Submission {
                stamp: Stamp::new(
                    raw,
                    context.timestamp_bits != 0 && crate::event_log::enabled(),
                ),
                mapping: None,
                buffer: vk::Buffer::null(),
                buffer_memory: vk::DeviceMemory::null(),
                command: vk::CommandBuffer::null(),
                fence: vk::Fence::null(),
                query: vk::QueryPool::null(),
                pending: false,
                started: std::time::Instant::now(),
            });
            resources.active = resources.jobs.len() - 1;
            if context.decode_status {
                let mut query_profile = profile;
                resources.jobs[resources.active].query = unsafe {
                    raw.create_query_pool(
                        &vk::QueryPoolCreateInfo::default()
                            .query_type(vk::QueryType::RESULT_STATUS_ONLY_KHR)
                            .query_count(1)
                            .push_next(&mut query_profile),
                        None,
                    )?
                };
            }
            let mut list = vk::VideoProfileListInfoKHR::default().profiles(&profiles);
            resources.jobs[resources.active].buffer = unsafe {
                raw.create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(MAX_INPUT)
                        .usage(vk::BufferUsageFlags::VIDEO_DECODE_SRC_KHR)
                        .push_next(&mut list),
                    None,
                )?
            };
            let requirement = unsafe {
                raw.get_buffer_memory_requirements(resources.jobs[resources.active].buffer)
            };
            resources.jobs[resources.active].buffer_memory = unsafe {
                raw.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirement.size)
                        .memory_type_index(context.memory_type(
                            requirement.memory_type_bits,
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )?),
                    None,
                )?
            };
            unsafe {
                raw.bind_buffer_memory(
                    resources.jobs[resources.active].buffer,
                    resources.jobs[resources.active].buffer_memory,
                    0,
                )?
            };
            let job = &mut resources.jobs[resources.active];
            job.mapping = Some(unsafe { super::submission::Mapping::new(raw, job.buffer_memory)? });
            resources.jobs[resources.active].command = unsafe {
                raw.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(resources.pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )?
            }[0];
            resources.jobs[resources.active].fence =
                unsafe { raw.create_fence(&Default::default(), None)? };
        }
        crate::event_log::record(
            "INFO",
            "vulkan_video_initialized",
            serde_json::json!({
                "codec": if av1 {"AV1"} else if hevc { "HEVC" } else { "H.264" },
                "decoded_bit_depth": format.depth(), "decoded_chroma": format.chroma(),
                "max_encoded_bytes": MAX_INPUT,
                "gpu_timeline_sync": self.sync.is_some(),
                "surface_tracking": self.sync.is_some(),
                "selected_output_lease": true,
                "submission_slots": resources.jobs.len(),
                "layered_dpb": resources.surfaces.layered,
                "distinct_output": resources.surfaces.distinct,
            }),
        );
        Ok(())
    }

    fn update_parameters(&mut self, job: &Job) -> Result<()> {
        if self.last_sets.as_ref() == Some(&(job.sps, job.pps)) {
            return Ok(());
        }
        let resources = self.resources.as_mut().context("Video session closed")?;
        resources.wait()?;
        let sps_lists = parameters::scaling(&job.sps.scaling);
        let pps_lists = parameters::scaling(&job.pps.scaling);
        let sps = [parameters::sps(&job.sps, &sps_lists)?];
        let pps = [parameters::pps(&job.pps, &pps_lists)];
        let mut add = vk::VideoDecodeH264SessionParametersAddInfoKHR::default()
            .std_sp_ss(&sps)
            .std_pp_ss(&pps);
        let mut codec = vk::VideoDecodeH264SessionParametersCreateInfoKHR::default()
            .max_std_sps_count(1)
            .max_std_pps_count(1)
            .parameters_add_info(&add);
        let parameters = unsafe {
            resources.context.video.create_video_session_parameters(
                &vk::VideoSessionParametersCreateInfoKHR::default()
                    .video_session(resources.session)
                    .push_next(&mut codec),
                None,
            )?
        };
        unsafe {
            resources
                .context
                .video
                .destroy_video_session_parameters(resources.parameters, None)
        };
        resources.parameters = parameters;
        self.last_sets = Some((job.sps, job.pps));
        // The structures, arrays and offset tables remain valid through creation.
        let _ = &mut add;
        Ok(())
    }

    pub fn decode(&mut self, job: &Job, bytes: &[u8]) -> Result<()> {
        self.update_parameters(job)?;
        for (slot, id) in self.slot_ids.iter_mut().enumerate() {
            if !job
                .references
                .as_slice()
                .iter()
                .flatten()
                .any(|reference| reference.slot == slot)
            {
                *id = None;
            }
        }
        ensure!(job.current.slot < MAX_FRAMES, "Invalid target surface slot");
        let free = (0..self.slot_count)
            .find(|id| !self.slot_ids.contains(&Some(*id)))
            .context("No free Vulkan DPB slot")?;
        self.slot_ids[job.current.slot] = Some(free);
        let resources = self.resources.as_mut().context("Video session closed")?;
        if let Some(pool) = &mut self.direct {
            pool.select()?;
            resources.direct_slot = Some(pool.slot);
        } else if self.sync.is_none() {
            resources.wait()?;
            let started = std::time::Instant::now();
            let result = resources.context.wait_graphics();
            self.graphics_wait.record(started.elapsed());
            result?;
        }
        resources.select()?;
        let size = (bytes.len() as u64).div_ceil(self.alignment) * self.alignment;
        ensure!(
            size > 0 && size <= MAX_INPUT,
            "H.264 access unit exceeds the bounded input buffer"
        );
        let first = job
            .slices
            .as_slice()
            .first()
            .copied()
            .flatten()
            .context("Missing H.264 slice")?;
        let offsets: Vec<u32> = job
            .slices
            .as_slice()
            .iter()
            .flatten()
            .map(|slice| parameters::slice_offset(bytes, slice.offset))
            .collect::<Result<_>>()?;
        let picture = |slot: usize| -> Result<vk::VideoPictureResourceInfoKHR<'static>> {
            let view = resources
                .images
                .get(slot)
                .context("Invalid H.264 surface slot")?
                .view;
            Ok(vk::VideoPictureResourceInfoKHR::default()
                .image_view_binding(view)
                .base_array_layer(if resources.surfaces.layered {
                    slot as u32
                } else {
                    0
                })
                .coded_extent(vk::Extent2D {
                    width: self.size.0,
                    height: self.size.1,
                }))
        };
        let references: Vec<_> = job.references.as_slice().iter().flatten().collect();
        let mut standard_refs = Vec::new();
        for reference in &references {
            ensure!(
                reference.parity.is_none(),
                "Interlaced references are unavailable"
            );
            let mut info = n::StdVideoDecodeH264ReferenceInfo {
                FrameNum: u16::try_from(reference.frame_idx)?,
                PicOrderCnt: [reference.top_poc, reference.bottom_poc],
                ..unsafe { std::mem::zeroed() }
            };
            info.flags
                .set_used_for_long_term_reference(reference.long_term.into());
            standard_refs.push(info);
        }
        let mut codec_refs: Vec<_> = standard_refs
            .iter()
            .map(|info| vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(info))
            .collect();
        let pictures: Vec<_> = references
            .iter()
            .map(|reference| picture(reference.slot))
            .collect::<Result<_>>()?;
        let slots: Vec<_> = references
            .iter()
            .zip(&pictures)
            .zip(&mut codec_refs)
            .map(|((reference, picture), info)| {
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(self.slot_ids[reference.slot].unwrap() as i32)
                    .picture_resource(picture)
                    .push_next(info)
            })
            .collect();
        let target = picture(job.current.slot)?;
        use lowlat_decode::h264::slice::{Marking, Mmco};
        let long_term = match first.header.marking {
            Marking::Idr {
                long_term: true, ..
            } => Some(0),
            Marking::Adaptive(operations) => {
                operations
                    .as_slice()
                    .iter()
                    .flatten()
                    .find_map(|operation| match operation {
                        Mmco::CurrentLong(index) => Some(*index),
                        _ => None,
                    })
            }
            _ => None,
        };
        let mut target_standard = n::StdVideoDecodeH264ReferenceInfo {
            FrameNum: u16::try_from(long_term.unwrap_or(job.current.frame_num))?,
            PicOrderCnt: [job.current.top_poc, job.current.bottom_poc],
            ..unsafe { std::mem::zeroed() }
        };
        target_standard
            .flags
            .set_used_for_long_term_reference(long_term.is_some().into());
        let mut target_codec =
            vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(&target_standard);
        let target_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(free as i32)
            .picture_resource(&target)
            .push_next(&mut target_codec);
        let mut picture_info = n::StdVideoDecodeH264PictureInfo {
            seq_parameter_set_id: job.sps.id,
            pic_parameter_set_id: job.pps.id,
            frame_num: u16::try_from(job.current.frame_num)?,
            idr_pic_id: u16::try_from(first.header.idr_pic_id)?,
            PicOrderCnt: [job.current.top_poc, job.current.bottom_poc],
            ..unsafe { std::mem::zeroed() }
        };
        picture_info.flags.set_IdrPicFlag(job.current.idr.into());
        picture_info
            .flags
            .set_is_intra(first.header.slice_type.is_intra().into());
        picture_info
            .flags
            .set_is_reference(job.current.reference.into());
        let mut codec_info = vk::VideoDecodeH264PictureInfoKHR::default()
            .std_picture_info(&picture_info)
            .slice_offsets(&offsets);
        let output = if resources.surfaces.distinct {
            vk::VideoPictureResourceInfoKHR::default()
                .image_view_binding(
                    resources.outputs[resources.direct_slot.unwrap_or(job.current.slot)].view,
                )
                .coded_extent(target.coded_extent)
        } else {
            target
        };
        let decode = vk::VideoDecodeInfoKHR::default()
            .src_buffer(resources.jobs[resources.active].buffer)
            .src_buffer_offset(0)
            .src_buffer_range(size)
            .dst_picture_resource(output)
            .setup_reference_slot(&target_slot)
            .reference_slots(&slots)
            .push_next(&mut codec_info);
        let mut ids = [0; MAX_FRAMES + 1];
        let used = super::submission::used_slots(
            &mut ids,
            references.iter().map(|r| r.slot),
            job.current.slot,
        )?;
        self.execute(bytes, size, target, &slots, &decode, used)?;
        let _ = &mut target_standard;
        Ok(())
    }

    fn update_hevc_parameters(
        &mut self,
        job: &lowlat_decode::hevc::Job,
        headers: &super::hevc_parameters::Headers,
    ) -> Result<()> {
        use super::hevc_parameters as h;
        ensure!(
            job.pps.range == Default::default(),
            "HEVC PPS range extensions are unsupported"
        );
        if self.last_hevc.as_deref() == Some(&(job.sps, job.pps, headers.revision)) {
            return Ok(());
        }
        let (vps, header) = headers.active(&job.sps)?;
        let vp = h::profile(&vps.header.ptl)?;
        let sp = h::profile(&header.ptl)?;
        let vb = h::buffers(&vps.header.ordering);
        let sb = h::buffers(&header.ordering);
        let sl = h::scaling(&job.sps.scaling);
        let pl = h::scaling(&job.pps.scaling);
        let sets = job.sps.st_rps[..job.sps.num_short_term_ref_pic_sets as usize]
            .iter()
            .map(h::rps)
            .collect::<Result<Vec<_>>>()?;
        let long = n::StdVideoH265LongTermRefPicsSps {
            lt_ref_pic_poc_lsb_sps: job.sps.lt_ref_pic_poc_lsb_sps,
            used_by_curr_pic_lt_sps_flag: job
                .sps
                .used_by_curr_pic_lt_sps
                .iter()
                .enumerate()
                .fold(0, |a, (i, v)| a | (u32::from(*v) << i)),
        };
        let vps = [h::video(vps, &vp, &vb)];
        let sps = [h::sequence(&job.sps, header, &sp, &sb, &sl, &sets, &long)?];
        let pps = [h::picture(
            &job.pps,
            &job.sps,
            headers.pps[job.pps.id as usize].context("HEVC PPS metadata unavailable")?,
            &pl,
        )];
        let add = vk::VideoDecodeH265SessionParametersAddInfoKHR::default()
            .std_vp_ss(&vps)
            .std_sp_ss(&sps)
            .std_pp_ss(&pps);
        let mut codec = vk::VideoDecodeH265SessionParametersCreateInfoKHR::default()
            .max_std_vps_count(1)
            .max_std_sps_count(1)
            .max_std_pps_count(1)
            .parameters_add_info(&add);
        let resources = self.resources.as_mut().context("Video session closed")?;
        resources.wait()?;
        let parameters = unsafe {
            resources.context.video.create_video_session_parameters(
                &vk::VideoSessionParametersCreateInfoKHR::default()
                    .video_session(resources.session)
                    .push_next(&mut codec),
                None,
            )?
        };
        unsafe {
            resources
                .context
                .video
                .destroy_video_session_parameters(resources.parameters, None);
        }
        resources.parameters = parameters;
        self.last_hevc = Some(Box::new((job.sps, job.pps, headers.revision)));
        Ok(())
    }
    fn prepare_unit(&mut self, len: usize) -> Result<(&Resources, u64)> {
        let resources = self.resources.as_mut().context("Video session closed")?;
        if let Some(pool) = &mut self.direct {
            pool.select()?;
            resources.direct_slot = Some(pool.slot);
        } else if self.sync.is_none() {
            resources.wait()?;
            let started = std::time::Instant::now();
            let result = resources.context.wait_graphics();
            self.graphics_wait.record(started.elapsed());
            result?;
        }
        resources.select()?;
        let size = (len as u64).div_ceil(self.alignment) * self.alignment;
        ensure!(
            size > 0 && size <= MAX_INPUT,
            "Video access unit exceeds the bounded input buffer"
        );

        Ok((resources, size))
    }

    pub fn decode_av1(&mut self, p: &super::av1::Picture, bytes: &[u8]) -> Result<()> {
        let (r, size) = self.prepare_unit(bytes.len())?;
        let bindings = p.bindings(
            r.surfaces.layered,
            |slot| r.images[slot].view,
            r.surfaces
                .distinct
                .then(|| r.outputs[r.direct_slot.unwrap_or(p.target.slot)].view),
            r.jobs[r.active].buffer,
            size,
        );
        p.with_decode(&bindings, |target, slots, decode, used| {
            self.execute(bytes, size, target, slots, decode, used)
        })
    }

    pub fn decode_hevc(
        &mut self,
        job: &lowlat_decode::hevc::Job,
        headers: &super::hevc_parameters::Headers,
        bytes: &[u8],
    ) -> Result<()> {
        self.update_hevc_parameters(job, headers)?;
        for (slot, id) in self.slot_ids.iter_mut().enumerate() {
            if !job
                .references
                .as_slice()
                .iter()
                .flatten()
                .any(|r| r.slot == slot)
            {
                *id = None;
            }
        }
        ensure!(
            job.current.slot < lowlat_decode::hevc::dpb::MAX_PICTURES,
            "Invalid HEVC target slot"
        );
        let free = (0..self.slot_count)
            .find(|id| !self.slot_ids.contains(&Some(*id)))
            .context("No free HEVC DPB slot")?;
        self.slot_ids[job.current.slot] = Some(free);
        let slot_ids = self.slot_ids;
        let (resources, size) = self.prepare_unit(bytes.len())?;
        let offsets: Vec<_> = job
            .slices
            .as_slice()
            .iter()
            .flatten()
            .map(|slice| parameters::slice_offset(bytes, slice.offset))
            .collect::<Result<_>>()?;
        let picture = |slot: usize| -> Result<vk::VideoPictureResourceInfoKHR<'static>> {
            Ok(vk::VideoPictureResourceInfoKHR::default()
                .image_view_binding(
                    resources
                        .images
                        .get(slot)
                        .context("Invalid HEVC surface slot")?
                        .view,
                )
                .base_array_layer(if resources.surfaces.layered {
                    slot as u32
                } else {
                    0
                })
                .coded_extent(vk::Extent2D {
                    // Preserve the SPS picture extent; self.size includes image padding.
                    width: job.sps.width,
                    height: job.sps.height,
                }))
        };
        let references: Vec<_> = job.references.as_slice().iter().flatten().collect();
        let standard: Vec<_> = references
            .iter()
            .map(|r| {
                let mut v = n::StdVideoDecodeH265ReferenceInfo {
                    PicOrderCntVal: r.poc,
                    ..unsafe { std::mem::zeroed() }
                };
                v.flags.set_used_for_long_term_reference(r.long_term.into());
                v
            })
            .collect();
        let mut codecs: Vec<_> = standard
            .iter()
            .map(|v| vk::VideoDecodeH265DpbSlotInfoKHR::default().std_reference_info(v))
            .collect();
        let pictures: Vec<_> = references
            .iter()
            .map(|r| picture(r.slot))
            .collect::<Result<_>>()?;
        let slots: Vec<_> = references
            .iter()
            .zip(&pictures)
            .zip(&mut codecs)
            .map(|((r, p), c)| {
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(slot_ids[r.slot].unwrap() as i32)
                    .picture_resource(p)
                    .push_next(c)
            })
            .collect();
        let target = picture(job.current.slot)?;
        let target_standard = n::StdVideoDecodeH265ReferenceInfo {
            PicOrderCntVal: job.current.poc,
            ..unsafe { std::mem::zeroed() }
        };
        let mut target_codec =
            vk::VideoDecodeH265DpbSlotInfoKHR::default().std_reference_info(&target_standard);
        let target_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(free as i32)
            .picture_resource(&target)
            .push_next(&mut target_codec);
        let picture_info = super::hevc_parameters::decode_picture(job, &slot_ids)?;
        let mut codec = vk::VideoDecodeH265PictureInfoKHR::default()
            .std_picture_info(&picture_info)
            .slice_segment_offsets(&offsets);
        let output = if resources.surfaces.distinct {
            vk::VideoPictureResourceInfoKHR::default()
                .image_view_binding(
                    resources.outputs[resources.direct_slot.unwrap_or(job.current.slot)].view,
                )
                .coded_extent(target.coded_extent)
        } else {
            target
        };
        let decode = vk::VideoDecodeInfoKHR::default()
            .src_buffer(resources.jobs[resources.active].buffer)
            .src_buffer_range(size)
            .dst_picture_resource(output)
            .setup_reference_slot(&target_slot)
            .reference_slots(&slots)
            .push_next(&mut codec);
        let mut ids = [0; MAX_FRAMES + 1];
        let used = super::submission::used_slots(
            &mut ids,
            references.iter().map(|r| r.slot),
            job.current.slot,
        )?;
        self.execute(bytes, size, target, &slots, &decode, used)
    }
    fn execute(
        &mut self,
        bytes: &[u8],
        size: u64,
        target: vk::VideoPictureResourceInfoKHR<'_>,
        slots: &[vk::VideoReferenceSlotInfoKHR<'_>],
        decode: &vk::VideoDecodeInfoKHR<'_>,
        used: &[usize],
    ) -> Result<()> {
        let resources = self.resources.as_mut().context("Video session closed")?;
        let context = resources.context.clone();
        let raw = &context.raw;
        let mut bindings = [vk::VideoReferenceSlotInfoKHR::default(); MAX_FRAMES + 1];
        let begin_slots = super::submission::begin_slots(&mut bindings, slots, &target)?;
        let job = &mut resources.jobs[resources.active];
        let start = Timings::start();
        job.mapping
            .as_mut()
            .context("Missing Vulkan input mapping")?
            .write(job.pending, bytes, size)?;
        if let Some(at) = start {
            resources.timings.upload.record(at.elapsed());
        }
        unsafe {
            raw.reset_command_buffer(
                resources.jobs[resources.active].command,
                vk::CommandBufferResetFlags::empty(),
            )?;
            raw.begin_command_buffer(
                resources.jobs[resources.active].command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let mut storage = [vk::ImageMemoryBarrier::default(); MAX_FRAMES + 2];
            let barriers = prepare_barriers(
                &mut storage,
                resources.surfaces,
                used,
                &resources.reference_initialized,
                self.full_chroma,
                |slot| resources.images[slot].image,
                |target| {
                    let slot = resources.direct_slot.unwrap_or(target);
                    output_acquire(
                        self.direct.as_ref().map(|p| p.initialized[slot]),
                        context.decode_family,
                        self.full_chroma && !resources.reference_initialized[slot],
                    )
                    .image(resources.outputs[slot].image)
                },
            )?;
            raw.cmd_pipeline_barrier(
                resources.jobs[resources.active].command,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                barriers,
            );
            if resources.jobs[resources.active].query != vk::QueryPool::null() {
                raw.cmd_reset_query_pool(
                    resources.jobs[resources.active].command,
                    resources.jobs[resources.active].query,
                    0,
                    1,
                );
            }
            // Timestamp one submission per 32, outside the video coding scope.
            let job = &mut resources.jobs[resources.active];
            job.stamp.begin(
                raw,
                job.command,
                start.is_some() && resources.timings.upload.count % 32 == 1,
            );
            context.video.cmd_begin_video_coding(
                resources.jobs[resources.active].command,
                &vk::VideoBeginCodingInfoKHR::default()
                    .video_session(resources.session)
                    .video_session_parameters(resources.parameters)
                    .reference_slots(begin_slots),
            );
            if !self.initialized {
                context.video.cmd_control_video_coding(
                    resources.jobs[resources.active].command,
                    &vk::VideoCodingControlInfoKHR::default()
                        .flags(vk::VideoCodingControlFlagsKHR::RESET),
                );
            }
            if resources.jobs[resources.active].query != vk::QueryPool::null() {
                raw.cmd_begin_query(
                    resources.jobs[resources.active].command,
                    resources.jobs[resources.active].query,
                    0,
                    vk::QueryControlFlags::empty(),
                );
            }
            context
                .video
                .cmd_decode_video(resources.jobs[resources.active].command, &decode);
            if resources.jobs[resources.active].query != vk::QueryPool::null() {
                raw.cmd_end_query(
                    resources.jobs[resources.active].command,
                    resources.jobs[resources.active].query,
                    0,
                );
            }
            context.video.cmd_end_video_coding(
                resources.jobs[resources.active].command,
                &Default::default(),
            );
            let job = &resources.jobs[resources.active];
            job.stamp.end(raw, job.command);
            let release = release_barriers(
                barriers,
                resources.surfaces.distinct,
                self.direct.as_ref().map(|_| context.decode_family),
            );
            raw.cmd_pipeline_barrier(
                resources.jobs[resources.active].command,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                release,
            );
            raw.end_command_buffer(resources.jobs[resources.active].command)?;
            raw.reset_fences(&[resources.jobs[resources.active].fence])?;
            let commands = [resources.jobs[resources.active].command];
            let waits = self.sync.as_ref().map(|sync| [sync.graphics]);
            let signals = self.sync.as_ref().map(|sync| [sync.decode]);
            let output_used = if resources.surfaces.distinct {
                &used[used.len() - 1..]
            } else {
                used
            };
            let wait_values = self
                .sync
                .as_ref()
                .map(|sync| [sync.graphics_value(output_used)]);
            let signal_values = self.sync.as_ref().map(|sync| [sync.next_decode()]);
            let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default();
            let mut submit = vk::SubmitInfo::default().command_buffers(&commands);
            if let (Some(waits), Some(signals), Some(wv), Some(sv)) =
                (&waits, &signals, &wait_values, &signal_values)
            {
                timeline = timeline
                    .wait_semaphore_values(wv)
                    .signal_semaphore_values(sv);
                submit = submit
                    .wait_semaphores(waits)
                    .wait_dst_stage_mask(&stages)
                    .signal_semaphores(signals)
                    .push_next(&mut timeline);
            }
            let submitted = start.map(|_| std::time::Instant::now());
            raw.queue_submit(
                context.decode_queue,
                &[submit],
                resources.jobs[resources.active].fence,
            )?;
            if let Some(at) = submitted {
                resources.timings.submit.record(at.elapsed());
            }
            for &slot in used {
                resources.reference_initialized[slot] = true;
            }
            if let (Some(sync), Some(values)) = (&self.sync, signal_values) {
                sync.submitted(values[0]);
            }
            resources.jobs[resources.active].started = std::time::Instant::now();
            resources.jobs[resources.active].pending = true;
        }
        if self.sync.is_none() {
            let started = std::time::Instant::now();
            let result = resources.wait();
            self.decode_wait.record(started.elapsed());
            result.context("Vulkan decode completion timeout")?;
        }
        if let Some(pool) = &mut self.direct {
            pool.initialized[pool.slot] = true;
        }
        self.initialized = true;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Sequence<'a> {
    Av1(&'a super::av1::Picture),
    H264(&'a Sps),
    Hevc(
        &'a lowlat_decode::hevc::sps::Sps,
        &'a super::hevc_parameters::Header,
    ),
}

fn prepare_barriers<'a>(
    storage: &'a mut [vk::ImageMemoryBarrier<'static>; MAX_FRAMES + 2],
    layout: crate::video_profile::Surfaces,
    used: &[usize],
    initialized: &[bool; MAX_FRAMES],
    full_chroma: bool,
    image: impl Fn(usize) -> vk::Image,
    output: impl FnOnce(usize) -> vk::ImageMemoryBarrier<'static>,
) -> Result<&'a mut [vk::ImageMemoryBarrier<'static>]> {
    let target = *used.last().context("Missing output slot")?;
    ensure!(used.len() <= MAX_FRAMES + 1, "Invalid Vulkan surface count");
    let range = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1);
    let count = used.len() + usize::from(layout.distinct);
    let barriers = &mut storage[..count];
    for (dst, &slot) in barriers.iter_mut().zip(used) {
        let ready = *initialized
            .get(slot)
            .context("Invalid Vulkan reference slot")?;
        *dst = reference_barrier(layout, slot, ready, full_chroma, range).image(image(slot));
    }
    if layout.distinct {
        barriers[used.len()] = output(target).subresource_range(range);
    }
    Ok(barriers)
}

// A distinct output is always last. Internal reference images stay in DPB layout.
fn release_barriers<'a>(
    barriers: &'a mut [vk::ImageMemoryBarrier<'static>],
    distinct: bool,
    family: Option<u32>,
) -> &'a mut [vk::ImageMemoryBarrier<'static>] {
    let start = if distinct {
        barriers.len().saturating_sub(1)
    } else {
        0
    };
    let release = &mut barriers[start..];
    for barrier in release.iter_mut() {
        *barrier = output_release(*barrier, family);
    }
    release
}

#[test]
fn submission_releases_only_display_images_and_rejects_bad_slots() {
    use crate::video_profile::Surfaces;
    use ash::vk::Handle;
    let mut storage = [vk::ImageMemoryBarrier::default(); MAX_FRAMES + 2];
    let initialized = [true; MAX_FRAMES];
    let image = |slot: usize| vk::Image::from_raw(slot as u64 + 1);
    for distinct in [true, false] {
        let layout = Surfaces {
            distinct,
            layered: true,
        };
        for bad in [&[][..], &[MAX_FRAMES][..], &[0; MAX_FRAMES + 2][..]] {
            assert!(
                prepare_barriers(
                    &mut storage,
                    layout,
                    bad,
                    &initialized,
                    false,
                    image,
                    |_| panic!()
                )
                .is_err()
            );
        }
        for family in [None, Some(3)] {
            if family.is_some() && !distinct {
                continue;
            }
            let used = [2, 0, 1];
            let b = prepare_barriers(
                &mut storage,
                layout,
                &used,
                &initialized,
                false,
                image,
                |target| {
                    assert!(distinct);
                    assert_eq!(target, 1);
                    output_acquire(family.map(|_| true), 3, false).image(image(9))
                },
            )
            .unwrap();
            assert_eq!(b.len(), 3 + usize::from(distinct));
            for (barrier, &slot) in b.iter().zip(&used) {
                assert!(barrier.image == image(slot));
                assert_eq!(barrier.subresource_range.base_array_layer, slot as u32);
            }
            let released = release_barriers(b, distinct, family);
            assert_eq!(released.len(), if distinct { 1 } else { 3 });
            assert!(released[0].image == image(if distinct { 9 } else { 2 }));
            for item in released {
                assert_eq!(item.subresource_range.layer_count, 1);
                if family.is_some() {
                    assert!(item.new_layout == vk::ImageLayout::GENERAL);
                    assert_eq!(item.dst_queue_family_index, vk::QUEUE_FAMILY_FOREIGN_EXT);
                } else {
                    assert!(item.new_layout == vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                }
            }
            if distinct {
                assert!(
                    storage[..used.len()]
                        .iter()
                        .all(|v| v.new_layout == vk::ImageLayout::VIDEO_DECODE_DPB_KHR)
                );
            }
        }
    }
}

fn reference_barrier(
    layout: crate::video_profile::Surfaces,
    slot: usize,
    initialized: bool,
    full_chroma: bool,
    range: vk::ImageSubresourceRange,
) -> vk::ImageMemoryBarrier<'static> {
    let access = vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE;
    let old = if layout.distinct && initialized {
        vk::ImageLayout::VIDEO_DECODE_DPB_KHR
    } else if (layout.distinct || full_chroma) && !initialized {
        vk::ImageLayout::UNDEFINED
    } else {
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
    };
    vk::ImageMemoryBarrier::default()
        .subresource_range(range.base_array_layer(if layout.layered { slot as u32 } else { 0 }))
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .old_layout(old)
        .new_layout(vk::ImageLayout::VIDEO_DECODE_DPB_KHR)
        .src_access_mask(if layout.distinct && !initialized {
            vk::AccessFlags::empty()
        } else {
            access
        })
        .dst_access_mask(access)
}

#[test]
fn reference_layout_tracks_first_use_and_retained_layers() {
    for distinct in [false, true] {
        for layered in [false, true] {
            for full in [false, true] {
                for initialized in [false, true] {
                    let b = reference_barrier(
                        crate::video_profile::Surfaces { distinct, layered },
                        3,
                        initialized,
                        full,
                        Default::default(),
                    );
                    assert_eq!(
                        b.subresource_range.base_array_layer,
                        if layered { 3 } else { 0 }
                    );
                    assert_eq!(b.src_access_mask.is_empty(), distinct && !initialized);
                    assert!(b.new_layout == vk::ImageLayout::VIDEO_DECODE_DPB_KHR);
                    let expected = match (distinct, initialized, full) {
                        (true, true, _) => vk::ImageLayout::VIDEO_DECODE_DPB_KHR,
                        (true, false, _) | (false, false, true) => vk::ImageLayout::UNDEFINED,
                        _ => vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    };
                    assert!(b.old_layout == expected);
                }
            }
        }
    }
}

fn output_acquire(
    reused: Option<bool>,
    family: u32,
    first_chroma: bool,
) -> vk::ImageMemoryBarrier<'static> {
    let (src, dst, layout) = match reused {
        Some(true) => (
            vk::QUEUE_FAMILY_FOREIGN_EXT,
            family,
            vk::ImageLayout::GENERAL,
        ),
        _ => (
            vk::QUEUE_FAMILY_IGNORED,
            vk::QUEUE_FAMILY_IGNORED,
            if reused.is_some() || first_chroma {
                vk::ImageLayout::UNDEFINED
            } else {
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            },
        ),
    };
    vk::ImageMemoryBarrier::default()
        .src_queue_family_index(src)
        .dst_queue_family_index(dst)
        .old_layout(layout)
        .new_layout(vk::ImageLayout::VIDEO_DECODE_DST_KHR)
        .src_access_mask(vk::AccessFlags::MEMORY_READ)
        .dst_access_mask(vk::AccessFlags::MEMORY_WRITE)
}
fn output_release(
    barrier: vk::ImageMemoryBarrier<'_>,
    family: Option<u32>,
) -> vk::ImageMemoryBarrier<'_> {
    let mut result = vk::ImageMemoryBarrier {
        old_layout: barrier.new_layout,
        new_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        src_access_mask: vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
        dst_access_mask: vk::AccessFlags::MEMORY_READ,
        ..barrier
    };
    if let Some(decode) = family {
        result.new_layout = vk::ImageLayout::GENERAL;
        result.src_queue_family_index = decode;
        result.dst_queue_family_index = vk::QUEUE_FAMILY_FOREIGN_EXT;
    }
    result
}
#[test]
fn exported_outputs_return_from_the_compositor_in_the_released_layout() {
    for family in [0, 5] {
        let first = output_acquire(Some(false), family, false);
        assert!(first.old_layout == vk::ImageLayout::UNDEFINED);
        assert_eq!(first.src_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
        let release = output_release(first, Some(family));
        assert!(release.old_layout == vk::ImageLayout::VIDEO_DECODE_DST_KHR);
        assert!(release.new_layout == vk::ImageLayout::GENERAL);
        assert_eq!(release.dst_queue_family_index, vk::QUEUE_FAMILY_FOREIGN_EXT);
        let next = output_acquire(Some(true), family, false);
        assert_eq!(next.src_queue_family_index, release.dst_queue_family_index);
        assert_eq!(next.dst_queue_family_index, family);
        assert_eq!(release.src_queue_family_index, family);
        assert!(next.old_layout == release.new_layout);
        for fresh in [true, false] {
            let normal = output_acquire(None, family, fresh);
            assert_eq!(normal.old_layout == vk::ImageLayout::UNDEFINED, fresh);
            let back = output_release(normal, None);
            assert!(back.new_layout == vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            assert_eq!(back.dst_queue_family_index, vk::QUEUE_FAMILY_IGNORED);
        }
    }
}

fn open_session<T>(
    requested: bool,
    blocked: &std::sync::atomic::AtomicBool,
    unsupported: bool,
    allocate: impl FnOnce(bool) -> Result<T>,
) -> Result<T> {
    use std::sync::atomic::Ordering;
    if !requested {
        return allocate(false);
    }
    ensure!(
        !unsupported && !blocked.load(Ordering::Relaxed),
        crate::presentation::ZERO_COPY_UNAVAILABLE
    );
    allocate(true).map_err(|error| {
        if matches!(error.downcast_ref::<Stage>(), Some(Stage::Unsupported(_))) {
            blocked.store(true, Ordering::Relaxed);
        }
        crate::event_log::record(
            "INFO",
            "zero_copy_unavailable",
            super::direct::failure(&error),
        );
        anyhow::anyhow!(crate::presentation::ZERO_COPY_UNAVAILABLE)
    })
}
#[test]
fn required_direct_never_opens_the_conversion_path() {
    let blocked = std::sync::atomic::AtomicBool::new(false);
    assert!(!open_session(false, &blocked, false, Ok).unwrap());
    assert!(open_session(true, &blocked, false, Ok).unwrap());
    assert!(open_session::<()>(true, &blocked, true, |_| panic!()).is_err());
    for stage in [
        Stage::Transient("wayland_registry"),
        Stage::Unsupported("no_common_modifier"),
    ] {
        let mut calls = Vec::new();
        let result = open_session::<()>(true, &blocked, false, |d| {
            calls.push(d);
            anyhow::bail!(stage)
        });
        assert_eq!(calls, [true]);
        assert_eq!(
            result.unwrap_err().to_string(),
            crate::presentation::ZERO_COPY_UNAVAILABLE
        );
    }
    assert!(open_session::<()>(true, &blocked, false, |_| panic!()).is_err());
    assert!(!open_session(false, &blocked, true, Ok).unwrap());
    assert!(
        open_session::<()>(false, &blocked, false, |_| anyhow::bail!("renderer error")).is_err()
    );
}
fn validate_export(
    flags: vk::VideoDecodeCapabilityFlagsKHR,
    pixel: vk::Format,
    formats: impl FnOnce() -> Result<Vec<vk::VideoFormatPropertiesKHR<'static>>>,
) -> Result<()> {
    ensure!(
        flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT),
        Stage::Unsupported("distinct_unavailable")
    );
    ensure!(
        formats()
            .context(Stage::Transient("video_format_query"))?
            .iter()
            .any(|f| f.format == pixel
                && f.image_type == vk::ImageType::TYPE_2D
                && f.image_tiling == vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
                && f.image_usage_flags
                    .contains(vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR)),
        Stage::Unsupported("video_layout_unavailable")
    );
    Ok(())
}
// Keep the pNext data alive until the synchronous Vulkan call returns.
fn with_export_image<T>(
    info: vk::ImageCreateInfo<'_>,
    modifier: u64,
    create: impl FnOnce(&vk::ImageCreateInfo<'_>) -> T,
) -> T {
    let modifiers = [modifier];
    let mut tiling =
        vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
    let mut external =
        vk::ExternalMemoryImageCreateInfo::default().handle_types(super::direct::HANDLE);
    create(
        &info
            .usage(vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR)
            .flags(vk::ImageCreateFlags::empty())
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .push_next(&mut tiling)
            .push_next(&mut external),
    )
}
fn with_export_memory<T>(
    alloc: vk::MemoryAllocateInfo<'_>,
    image: vk::Image,
    allocate: impl FnOnce(&vk::MemoryAllocateInfo<'_>) -> T,
) -> T {
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut handle = vk::ExportMemoryAllocateInfo::default().handle_types(super::direct::HANDLE);
    allocate(&alloc.push_next(&mut dedicated).push_next(&mut handle))
}
#[test]
fn export_requires_independent_matching_video_surfaces() {
    let distinct = vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT;
    let format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
    let supported = vk::VideoFormatPropertiesKHR::default()
        .format(format)
        .image_type(vk::ImageType::TYPE_2D)
        .image_tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .image_usage_flags(vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR);
    assert!(validate_export(Default::default(), format, || panic!()).is_err());
    assert!(validate_export(distinct, format, || anyhow::bail!("driver error")).is_err());
    for bad in [
        supported.format(vk::Format::UNDEFINED),
        supported.image_type(vk::ImageType::TYPE_3D),
        supported.image_tiling(vk::ImageTiling::OPTIMAL),
        supported.image_usage_flags(vk::ImageUsageFlags::SAMPLED),
    ] {
        assert!(validate_export(distinct, format, || Ok(vec![bad])).is_err());
        validate_export(distinct, format, || Ok(vec![bad, supported])).unwrap();
    }
}
#[test]
fn dma_buf_allocation_preserves_image_parameters_and_memory_requirements() {
    let base = vk::ImageCreateInfo::default()
        .flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
        .usage(vk::ImageUsageFlags::SAMPLED)
        .array_layers(1)
        .mip_levels(1);
    let result = with_export_image(base, 42, |d| {
        assert_eq!(d.array_layers, 1);
        assert!(d.usage == vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR);
        assert!(d.flags.is_empty());
        assert!(d.tiling == vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT);
        assert!(!d.p_next.is_null());
        vk::Result::ERROR_FORMAT_NOT_SUPPORTED
    });
    assert!(result == vk::Result::ERROR_FORMAT_NOT_SUPPORTED);
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(4096)
        .memory_type_index(3);
    with_export_memory(alloc, vk::Image::null(), |d| {
        assert!(!d.p_next.is_null());
        assert_eq!(d.allocation_size, 4096);
        assert_eq!(d.memory_type_index, 3);
    });
}

struct DecoderImage {
    sampled: bool,
    pixel: vk::Format,
    extent: vk::Extent2D,
    layers: u32,
    usage: vk::ImageUsageFlags,
    families: [u32; 2],
    modifier: Option<u64>,
}

impl DecoderImage {
    fn create<T>(
        self,
        profiles: &[vk::VideoProfileInfoKHR<'_>],
        create: impl FnOnce(&vk::ImageCreateInfo<'_>) -> T,
    ) -> T {
        let Self {
            sampled,
            pixel,
            extent,
            layers,
            usage,
            families,
            modifier,
        } = self;
        let mut list = vk::VideoProfileListInfoKHR::default().profiles(profiles);
        let mut info = vk::ImageCreateInfo::default()
            .push_next(&mut list)
            .flags(if sampled {
                vk::ImageCreateFlags::MUTABLE_FORMAT
            } else {
                vk::ImageCreateFlags::empty()
            })
            .image_type(vk::ImageType::TYPE_2D)
            .format(pixel)
            .extent(vk::Extent3D {
                width: extent.width,
                height: extent.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage);

        if let Some(modifier) = modifier {
            return with_export_image(info, modifier, create);
        }
        if families[0] != families[1] {
            info = info
                .sharing_mode(vk::SharingMode::CONCURRENT)
                .queue_family_indices(&families);
        }
        create(&info)
    }
}

#[test]
fn separate_graphics_queues_share_only_internal_images() {
    let profiles = [vk::VideoProfileInfoKHR::default()];
    for pixel in [
        vk::Format::G8_B8R8_2PLANE_420_UNORM,
        vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
    ] {
        for families in [[3, 3], [3, 7]] {
            for (sampled, layers, modifier) in [
                (false, 4, None),
                (true, 1, None),
                (true, 1, Some(0)),
                (true, 1, Some(42)),
            ] {
                let usage = if sampled {
                    vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::SAMPLED
                } else {
                    vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
                };
                let extent = vk::Extent2D {
                    width: 1920,
                    height: 1088,
                };
                let spec = DecoderImage {
                    sampled,
                    pixel,
                    extent,
                    layers,
                    usage,
                    families,
                    modifier,
                };
                let status = spec.create(&profiles, |desc| {
                    assert!(desc.format == pixel);
                    assert!(desc.image_type == vk::ImageType::TYPE_2D);
                    assert_eq!(
                        (desc.extent.width, desc.extent.height, desc.extent.depth),
                        (1920, 1088, 1)
                    );
                    assert_eq!(desc.array_layers, layers);
                    assert_eq!(desc.mip_levels, 1);
                    assert!(desc.samples == vk::SampleCountFlags::TYPE_1);
                    assert!(!desc.p_next.is_null());
                    if modifier.is_some() {
                        assert!(desc.usage == vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR);
                        assert!(desc.flags.is_empty());
                        assert!(desc.tiling == vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT);
                        assert!(desc.sharing_mode == vk::SharingMode::EXCLUSIVE);
                        assert_eq!(desc.queue_family_index_count, 0);
                    } else {
                        assert!(desc.usage == usage);
                        assert_eq!(
                            desc.flags.contains(vk::ImageCreateFlags::MUTABLE_FORMAT),
                            sampled
                        );
                        assert!(desc.tiling == vk::ImageTiling::OPTIMAL);
                        if families[0] != families[1] {
                            assert!(desc.sharing_mode == vk::SharingMode::CONCURRENT);
                            assert_eq!(desc.queue_family_index_count, 2);
                            // SAFETY: the family indices remain borrowed during create.
                            assert_eq!(
                                unsafe {
                                    std::slice::from_raw_parts(desc.p_queue_family_indices, 2)
                                },
                                families
                            );
                        } else {
                            assert!(desc.sharing_mode == vk::SharingMode::EXCLUSIVE);
                            assert_eq!(desc.queue_family_index_count, 0);
                        }
                    }
                    vk::Result::ERROR_FORMAT_NOT_SUPPORTED
                });
                assert!(status == vk::Result::ERROR_FORMAT_NOT_SUPPORTED);
            }
        }
    }
}

fn allocate_image_memory<T>(
    requirement: vk::MemoryRequirements,
    export: Option<vk::Image>,
    memory_type: impl FnOnce(u32, vk::MemoryPropertyFlags) -> Result<u32>,
    allocate: impl FnOnce(&vk::MemoryAllocateInfo<'_>) -> std::result::Result<T, vk::Result>,
) -> Result<T> {
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(requirement.size)
        .memory_type_index(memory_type(
            requirement.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?);
    Ok(match export {
        Some(image) => with_export_memory(alloc, image, allocate),
        None => allocate(&alloc),
    }?)
}

#[test]
fn decoder_memory_requires_local_storage_and_propagates_allocation_failure() {
    let requirement = vk::MemoryRequirements {
        size: 8192,
        alignment: 256,
        memory_type_bits: 0b1010,
    };
    for export in [None, Some(vk::Image::null())] {
        let selected = allocate_image_memory(
            requirement,
            export,
            |bits, flags| {
                assert_eq!(bits, 0b1010);
                assert!(flags == vk::MemoryPropertyFlags::DEVICE_LOCAL);
                Ok(3)
            },
            |descriptor| {
                assert_eq!(descriptor.memory_type_index, 3);
                assert_eq!(descriptor.allocation_size, 8192);
                assert_eq!(descriptor.p_next.is_null(), export.is_none());
                Ok(7)
            },
        )
        .unwrap();
        assert_eq!(selected, 7);
        let missing = allocate_image_memory::<()>(
            requirement,
            export,
            |_, _| anyhow::bail!("no local memory"),
            |_| panic!("allocation without memory type"),
        );
        assert_eq!(missing.unwrap_err().to_string(), "no local memory");
        let rejected = allocate_image_memory::<()>(
            requirement,
            export,
            |_, _| Ok(1),
            |_| Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
        );
        assert!(
            rejected.unwrap_err().downcast_ref::<vk::Result>()
                == Some(&vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
        );
    }
}

// A coincident image remains decoder-owned while it can be referenced.
// A successful format query alone cannot release that ownership.
fn dpb_report(
    flags: vk::VideoDecodeCapabilityFlagsKHR,
    caps: vk::VideoCapabilityFlagsKHR,
    pixel: vk::Format,
    query: impl FnOnce() -> Result<Vec<vk::VideoFormatPropertiesKHR<'static>>>,
) -> serde_json::Value {
    let coincide = flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE);
    let distinct = flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT);
    let result = coincide.then(query);
    let formats = result.as_ref().and_then(|r| r.as_ref().ok());
    let usage =
        vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
    let supports = |tiling| {
        formats.map(|items| {
            items.iter().any(|f| {
                f.format == pixel
                    && f.image_type == vk::ImageType::TYPE_2D
                    && f.image_usage_flags.contains(usage)
                    && f.image_tiling == tiling
            })
        })
    };
    serde_json::json!({"distinct":distinct,"coincide":coincide,
        "separate_reference_images":caps.contains(vk::VideoCapabilityFlagsKHR::SEPARATE_REFERENCE_IMAGES),
        "combined_optimal":supports(vk::ImageTiling::OPTIMAL),
        "combined_drm":supports(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT),
        "combined_query_failed":result.as_ref().is_some_and(|r|r.is_err()),
        "combined_vk_result":result.and_then(|r|r.err()).and_then(|e|e.downcast_ref::<vk::Result>().map(|r|r.as_raw())),
        "coincide_direct":false,"coincide_constraint":"reference_ownership"})
}
#[test]
fn shared_reference_support_is_not_direct_presentation() {
    let pixel = vk::Format::G8_B8R8_2PLANE_420_UNORM;
    let same = vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE;
    let distinct = vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT;
    let usage =
        vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
    let image = vk::VideoFormatPropertiesKHR::default()
        .format(pixel)
        .image_type(vk::ImageType::TYPE_2D)
        .image_usage_flags(usage);
    let info = dpb_report(same, Default::default(), pixel, || {
        Ok(vec![image.image_tiling(vk::ImageTiling::OPTIMAL)])
    });
    assert_eq!(info["coincide"], true);
    assert_eq!(info["distinct"], false);
    assert_eq!(info["combined_optimal"], true);
    assert_eq!(info["combined_drm"], false);
    let both = dpb_report(
        same | distinct,
        vk::VideoCapabilityFlagsKHR::SEPARATE_REFERENCE_IMAGES,
        pixel,
        || {
            Ok(vec![
                image.image_tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT),
            ])
        },
    );
    assert_eq!(both["combined_drm"], true);
    assert_eq!(both["separate_reference_images"], true);
    assert_eq!(both["coincide_direct"], false);
    let missing = dpb_report(distinct, Default::default(), pixel, || panic!());
    assert!(missing["combined_drm"].is_null());
    let error = dpb_report(same, Default::default(), pixel, || {
        Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED.into())
    });
    assert_eq!(error["combined_query_failed"], true);
    assert!(error["combined_optimal"].is_null());
    assert_eq!(
        error["combined_vk_result"],
        vk::Result::ERROR_FORMAT_NOT_SUPPORTED.as_raw()
    );
    for (flags, stage) in [
        (same, "distinct_unavailable"),
        (distinct, "video_layout_unavailable"),
    ] {
        let error = validate_export(flags, pixel, || Ok(vec![])).unwrap_err();
        assert_eq!(super::direct::failure(&error)["stage"], stage);
    }
    let error = validate_export(distinct, pixel, || anyhow::bail!("private details")).unwrap_err();
    let data = super::direct::failure(&error);
    assert_eq!(data["stage"], "video_format_query");
    assert!(!data.to_string().contains("private"));
}
