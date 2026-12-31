//! One decode usage policy for capability queries and all session resources.
use ash::vk;
#[derive(Debug)]
pub struct SurfaceFormat;
impl std::fmt::Display for SurfaceFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The decoder output or reference surface layout is unavailable")
    }
}
impl std::error::Error for SurfaceFormat {}

pub fn usage() -> vk::VideoDecodeUsageInfoKHR<'static> {
    // A use-case hint, not a latency guarantee or an extra decode buffer.
    vk::VideoDecodeUsageInfoKHR::default()
        .video_usage_hints(vk::VideoDecodeUsageFlagsKHR::STREAMING)
}

/// Resource layout selected from the profile capabilities, never the vendor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surfaces {
    pub layered: bool,
    pub distinct: bool,
}
impl Surfaces {
    /// Whole-NV12 video views must not inherit SAMPLED: that would require
    /// a YCbCr sampler conversion. Presentation samples separate R8/RG8 views.
    pub fn view_usage(self, output: bool) -> vk::ImageUsageFlags {
        let usage = if output {
            self.output_usage()
        } else {
            self.reference_usage()
        };
        usage & !vk::ImageUsageFlags::SAMPLED
    }
    pub fn output_usage(self) -> vk::ImageUsageFlags {
        let usage = vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::SAMPLED;
        if self.distinct {
            usage
        } else {
            usage | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
        }
    }
    pub fn reference_usage(self) -> vk::ImageUsageFlags {
        if self.distinct {
            vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
        } else {
            self.output_usage()
        }
    }
}
pub fn original_surfaces(
    flags: vk::VideoCapabilityFlagsKHR,
    dpb: u32,
    references: u32,
    decode: vk::VideoDecodeCapabilityFlagsKHR,
) -> anyhow::Result<Surfaces> {
    anyhow::ensure!(
        decode.intersects(
            vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE
                | vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT
        ),
        "No supported Vulkan decode output layout"
    );
    anyhow::ensure!(
        dpb >= 2 && references >= 1,
        "Insufficient Vulkan DPB capacity"
    );
    Ok(Surfaces {
        layered: !flags.contains(vk::VideoCapabilityFlagsKHR::SEPARATE_REFERENCE_IMAGES),
        distinct: !decode.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE),
    })
}
fn compatible_format(
    format: &vk::VideoFormatPropertiesKHR<'_>,
    pixel: vk::Format,
    sampled: bool,
) -> bool {
    format.format == pixel
        && format.image_type == vk::ImageType::TYPE_2D
        && format.image_tiling == vk::ImageTiling::OPTIMAL
        && (!sampled
            || format
                .image_create_flags
                .contains(vk::ImageCreateFlags::MUTABLE_FORMAT))
}
// Direct output is checked against the compositor modifier list in the
// session. Only internal reference images need optimal tiling in that path.
pub fn select_formats(
    video: &ash::khr::video_queue::Instance,
    gpu: vk::PhysicalDevice,
    profile: &vk::VideoProfileInfoKHR<'_>,
    surfaces: Surfaces,
    flags: vk::VideoDecodeCapabilityFlagsKHR,
    direct: bool,
) -> anyhow::Result<Surfaces> {
    let pixel = crate::video_layout::pixel(crate::video_layout::from_profile(profile));
    choose_layout(surfaces, flags, direct, |usage, sampled| {
        // SAFETY: profile and its chain remain alive for both synchronous queries.
        let result = unsafe { formats(video, gpu, profile, usage) };
        match result {
            Ok(list) => Ok(list.iter().any(|f| compatible_format(f, pixel, sampled))),
            Err(e)
                if e.downcast_ref::<vk::Result>()
                    == Some(&vk::Result::ERROR_FORMAT_NOT_SUPPORTED) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    })
}

fn choose_layout(
    mut layout: Surfaces,
    flags: vk::VideoDecodeCapabilityFlagsKHR,
    direct: bool,
    mut supports: impl FnMut(vk::ImageUsageFlags, bool) -> anyhow::Result<bool>,
) -> anyhow::Result<Surfaces> {
    if !direct && !layout.distinct && supports(layout.output_usage(), true)? {
        return Ok(layout);
    }
    anyhow::ensure!(
        flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT),
        "No compatible independent Vulkan decode output"
    );
    layout.distinct = true;
    anyhow::ensure!(
        direct || supports(layout.output_usage(), true)?,
        "Decode output requires sampleable mutable 2D optimal-tiling surfaces"
    );
    anyhow::ensure!(
        supports(layout.reference_usage(), false)?,
        "Decode reference surfaces are unavailable"
    );
    Ok(layout)
}

pub unsafe fn formats(
    video: &ash::khr::video_queue::Instance,
    gpu: vk::PhysicalDevice,
    profile: &vk::VideoProfileInfoKHR<'_>,
    usage: vk::ImageUsageFlags,
) -> anyhow::Result<Vec<vk::VideoFormatPropertiesKHR<'static>>> {
    let profiles = [*profile];
    let mut list = vk::VideoProfileListInfoKHR::default().profiles(&profiles);
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
        .image_usage(usage)
        .push_next(&mut list);
    let mut count = 0;
    unsafe {
        (video.fp().get_physical_device_video_format_properties_khr)(
            gpu,
            &info,
            &mut count,
            std::ptr::null_mut(),
        )
        .result()?;
    }
    let mut formats = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
    if count > 0 {
        unsafe {
            (video.fp().get_physical_device_video_format_properties_khr)(
                gpu,
                &info,
                &mut count,
                formats.as_mut_ptr(),
            )
            .result()?;
        }
        formats.truncate(count as usize);
    }
    Ok(formats)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_policy_keeps_direct_and_sampled_requirements_separate() {
        use vk::VideoDecodeCapabilityFlagsKHR as D;
        let both = D::DPB_AND_OUTPUT_COINCIDE | D::DPB_AND_OUTPUT_DISTINCT;
        let first = Surfaces {
            layered: true,
            distinct: false,
        };
        let split = Surfaces {
            distinct: true,
            ..first
        };
        let dpb = vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
        let mut calls = Vec::new();
        let actual = choose_layout(first, both, false, |usage, sampled| {
            calls.push((usage, sampled));
            Ok(usage != first.output_usage())
        })
        .unwrap();
        assert_eq!(actual, split);
        assert!(
            calls
                == [
                    (first.output_usage(), true),
                    (split.output_usage(), true),
                    (dpb, false)
                ]
        );
        assert_eq!(
            choose_layout(first, both, true, |usage, sampled| {
                assert!(usage == dpb && !sampled);
                Ok(true)
            })
            .unwrap(),
            split
        );
        assert!(choose_layout(first, both, true, |_, _| Ok(false)).is_err());
        assert!(choose_layout(first, D::DPB_AND_OUTPUT_COINCIDE, true, |_, _| panic!()).is_err());
        assert!(choose_layout(first, both, false, |_, _| anyhow::bail!("device lost")).is_err());
        assert!(choose_layout(first, both, false, |_, _| Ok(false)).is_err());
        assert_eq!(
            choose_layout(first, both, false, |_, _| Ok(true)).unwrap(),
            first
        );
    }
    #[test]
    fn linux_surface_layout_handles_intel_nvidia_and_amd_capabilities() {
        for layered in [false, true] {
            for distinct in [false, true] {
                let caps = if layered {
                    vk::VideoCapabilityFlagsKHR::empty()
                } else {
                    vk::VideoCapabilityFlagsKHR::SEPARATE_REFERENCE_IMAGES
                };
                let decode = if distinct {
                    vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT
                } else {
                    vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE
                };
                let surfaces = original_surfaces(caps, 16, 15, decode).unwrap();
                assert_eq!(surfaces, Surfaces { layered, distinct });
                assert!(surfaces.output_usage().contains(
                    vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                ));
                assert_eq!(
                    surfaces
                        .reference_usage()
                        .contains(vk::ImageUsageFlags::SAMPLED),
                    !distinct
                );
                assert!(
                    surfaces
                        .reference_usage()
                        .contains(vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR)
                );
                for output in [false, true] {
                    let view = surfaces.view_usage(output);
                    assert!(!view.contains(vk::ImageUsageFlags::SAMPLED));
                    assert!(view.contains(if output {
                        vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                    } else {
                        vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
                    }));
                }
            }
        }
        let both = vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE
            | vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT;
        assert!(
            !original_surfaces(
                vk::VideoCapabilityFlagsKHR::SEPARATE_REFERENCE_IMAGES,
                16,
                15,
                both
            )
            .unwrap()
            .distinct
        );
        assert!(
            original_surfaces(
                vk::VideoCapabilityFlagsKHR::empty(),
                16,
                15,
                vk::VideoDecodeCapabilityFlagsKHR::empty()
            )
            .is_err()
        );
        assert!(original_surfaces(vk::VideoCapabilityFlagsKHR::empty(), 1, 0, both).is_err());
        for pixel in [
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
            vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
            vk::Format::G8_B8_R8_3PLANE_444_UNORM,
            vk::Format::G10X6_B10X6_R10X6_3PLANE_444_UNORM_3PACK16,
        ] {
            let mut format = vk::VideoFormatPropertiesKHR::default()
                .format(pixel)
                .image_type(vk::ImageType::TYPE_2D)
                .image_tiling(vk::ImageTiling::OPTIMAL)
                .image_create_flags(vk::ImageCreateFlags::MUTABLE_FORMAT);
            assert!(compatible_format(&format, pixel, true));
            format.image_create_flags = vk::ImageCreateFlags::empty();
            assert!(!compatible_format(&format, pixel, true));
            assert!(compatible_format(&format, pixel, false));
            format.format = vk::Format::R8_UNORM;
            assert!(!compatible_format(&format, pixel, false));
            format.format = pixel;
            format.image_tiling = vk::ImageTiling::LINEAR;
            assert!(!compatible_format(&format, pixel, false));
            format.image_tiling = vk::ImageTiling::OPTIMAL;
            format.image_type = vk::ImageType::TYPE_3D;
            assert!(!compatible_format(&format, pixel, false));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

/// Query the exact codec profile and original output/reference image formats.
/// Both the real adapter and isolated driver-response fixtures use this path.
pub fn available(
    video: &ash::khr::video_queue::Instance,
    physical: vk::PhysicalDevice,
    codec: Codec,
    format: crate::video_format::Format,
    direct: bool,
) -> anyhow::Result<()> {
    let hevc = codec == Codec::Hevc;
    let av1 = codec == Codec::Av1;
    anyhow::ensure!(!av1 || !format.full_chroma, "AV1 Main requires 4:2:0");
    let mut main = vk::VideoDecodeAV1ProfileInfoKHR::default().std_profile(0);
    let mut h264 = vk::VideoDecodeH264ProfileInfoKHR::default()
        .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH)
        .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);
    let mut h265 =
        vk::VideoDecodeH265ProfileInfoKHR::default().std_profile_idc(format.hevc_profile());
    let mut usage = crate::video_profile::usage();
    let profile = vk::VideoProfileInfoKHR::default()
        .video_codec_operation(if av1 {
            vk::VideoCodecOperationFlagsKHR::DECODE_AV1
        } else if hevc {
            vk::VideoCodecOperationFlagsKHR::DECODE_H265
        } else {
            vk::VideoCodecOperationFlagsKHR::DECODE_H264
        })
        .chroma_subsampling(crate::video_layout::chroma(format))
        .luma_bit_depth(crate::video_layout::depth(format))
        .chroma_bit_depth(crate::video_layout::depth(format))
        .push_next(&mut usage);
    let profile = if av1 {
        profile.push_next(&mut main)
    } else if hevc {
        profile.push_next(&mut h265)
    } else {
        profile.push_next(&mut h264)
    };
    let mut h264_caps = vk::VideoDecodeH264CapabilitiesKHR::default();
    let mut h265_caps = vk::VideoDecodeH265CapabilitiesKHR::default();
    let mut decode = vk::VideoDecodeCapabilitiesKHR::default();
    let caps = vk::VideoCapabilitiesKHR::default().push_next(&mut decode);
    let mut av1_caps = vk::VideoDecodeAV1CapabilitiesKHR::default();
    let mut caps = if av1 {
        caps.push_next(&mut av1_caps)
    } else if hevc {
        caps.push_next(&mut h265_caps)
    } else {
        caps.push_next(&mut h264_caps)
    };
    unsafe {
        (video.fp().get_physical_device_video_capabilities_khr)(physical, &profile, &mut caps)
            .result()?;
    }
    let (flags, dpb, references) = (
        caps.flags,
        caps.max_dpb_slots,
        caps.max_active_reference_pictures,
    );
    anyhow::ensure!(
        !av1 || (dpb >= 9 && references >= 7),
        "AV1 requires eight retained pictures and a decode target"
    );
    let surfaces = crate::video_profile::original_surfaces(flags, dpb, references, decode.flags)?;
    // The actual sequence, export capabilities and DPB are checked together
    // when opening the direct session, retaining the specific rejection reason.
    if direct {
        return Ok(());
    }
    select_formats(video, physical, &profile, surfaces, decode.flags, false)
        .map_err(|error| error.context(SurfaceFormat))?;
    Ok(())
}

#[cfg(test)]
mod driver_tests {
    use super::*;
    use ash::vk::Handle;

    struct Driver {
        format: crate::video_format::Format,
        failure: u8,
        distinct: bool,
        profiles: Vec<(
            vk::VideoCodecOperationFlagsKHR,
            vk::VideoChromaSubsamplingFlagsKHR,
            vk::VideoComponentBitDepthFlagsKHR,
            vk::VideoComponentBitDepthFlagsKHR,
            u32,
            bool,
        )>,
        usages: Vec<vk::ImageUsageFlags>,
        format_profiles: Vec<Option<(u32, crate::video_format::Format)>>,
    }
    impl Default for Driver {
        fn default() -> Self {
            Self {
                format: crate::video_format::Format::NV12,
                failure: 0,
                distinct: false,
                profiles: Vec::new(),
                usages: Vec::new(),
                format_profiles: Vec::new(),
            }
        }
    }

    // Isolated Vulkan dispatch fixture. The fake physical handle points to the
    // caller-owned Driver for the synchronous query; no real GPU API is called.
    unsafe extern "system" fn capabilities(
        physical: vk::PhysicalDevice,
        profile: *const vk::VideoProfileInfoKHR<'_>,
        caps: *mut vk::VideoCapabilitiesKHR<'_>,
    ) -> vk::Result {
        let driver = unsafe { &mut *(physical.as_raw() as *mut Driver) };
        let profile = unsafe { &*profile };
        let mut header = profile.p_next.cast::<vk::BaseInStructure<'_>>();
        let mut id = 0;
        let mut streaming = false;
        while !header.is_null() {
            let item = unsafe { &*header };
            match item.s_type {
                vk::StructureType::VIDEO_DECODE_H265_PROFILE_INFO_KHR => {
                    id = unsafe { &*header.cast::<vk::VideoDecodeH265ProfileInfoKHR<'_>>() }
                        .std_profile_idc;
                }
                vk::StructureType::VIDEO_DECODE_USAGE_INFO_KHR => {
                    streaming = unsafe { &*header.cast::<vk::VideoDecodeUsageInfoKHR<'_>>() }
                        .video_usage_hints
                        == vk::VideoDecodeUsageFlagsKHR::STREAMING;
                }
                _ => {}
            }
            header = item.p_next;
        }
        driver.profiles.push((
            profile.video_codec_operation,
            profile.chroma_subsampling,
            profile.luma_bit_depth,
            profile.chroma_bit_depth,
            id,
            streaming,
        ));
        if driver.failure == 1 {
            return vk::Result::ERROR_FORMAT_NOT_SUPPORTED;
        }
        let caps = unsafe { &mut *caps };
        caps.max_dpb_slots = if driver.failure == 2 { 1 } else { 16 };
        caps.max_active_reference_pictures = 15;
        let mut header = caps.p_next.cast::<vk::BaseOutStructure<'_>>();
        while !header.is_null() {
            let item = unsafe { &mut *header };
            if item.s_type == vk::StructureType::VIDEO_DECODE_CAPABILITIES_KHR {
                unsafe { &mut *header.cast::<vk::VideoDecodeCapabilitiesKHR<'_>>() }.flags =
                    if driver.failure == 3 {
                        vk::VideoDecodeCapabilityFlagsKHR::empty()
                    } else if matches!(driver.failure, 11..=13) {
                        vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE
                            | vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT
                    } else if driver.distinct {
                        vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT
                    } else {
                        vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE
                    };
            }
            header = item.p_next;
        }
        vk::Result::SUCCESS
    }

    unsafe extern "system" fn formats(
        physical: vk::PhysicalDevice,
        info: *const vk::PhysicalDeviceVideoFormatInfoKHR<'_>,
        count: *mut u32,
        output: *mut vk::VideoFormatPropertiesKHR<'_>,
    ) -> vk::Result {
        let driver = unsafe { &mut *(physical.as_raw() as *mut Driver) };
        let info = unsafe { &*info };
        let usage = info.image_usage;
        driver.usages.push(usage);
        if info.p_next.is_null()
            || unsafe { &*info.p_next.cast::<vk::BaseInStructure<'_>>() }.s_type
                != vk::StructureType::VIDEO_PROFILE_LIST_INFO_KHR
        {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let list = unsafe { &*info.p_next.cast::<vk::VideoProfileListInfoKHR<'_>>() };
        driver.format_profiles.push(
            if list.s_type == vk::StructureType::VIDEO_PROFILE_LIST_INFO_KHR
                && list.profile_count == 1
                && !list.p_profiles.is_null()
            {
                Some((
                    list.profile_count,
                    crate::video_layout::from_profile(unsafe { &*list.p_profiles }),
                ))
            } else {
                None
            },
        );
        let combined = usage.contains(
            vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR | vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
        );
        if driver.failure == 13 && combined {
            return vk::Result::ERROR_DEVICE_LOST;
        }
        if driver.failure == 4 || (driver.failure == 11 && combined) {
            return vk::Result::ERROR_FORMAT_NOT_SUPPORTED;
        }
        // A successful count query is not proof that enumeration will succeed.
        if driver.failure == 9 && !output.is_null() {
            return vk::Result::ERROR_DEVICE_LOST;
        }
        // The driver may return fewer formats on the second enumeration call.
        if driver.failure == 10 && !output.is_null() {
            unsafe { *count = 0 };
            return vk::Result::SUCCESS;
        }
        if driver.failure == 5 {
            unsafe { *count = 0 };
            return vk::Result::SUCCESS;
        }
        unsafe { *count = 1 };
        if !output.is_null() {
            let bad_reference =
                driver.failure == 8 && usage == vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
            unsafe {
                *output = vk::VideoFormatPropertiesKHR::default()
                    .format(if driver.failure == 6 || bad_reference {
                        vk::Format::R8_UNORM
                    } else {
                        crate::video_layout::pixel(driver.format)
                    })
                    .image_type(vk::ImageType::TYPE_2D)
                    .image_tiling(vk::ImageTiling::OPTIMAL)
                    .image_create_flags(
                        if driver.failure == 7 || (driver.failure == 12 && combined) {
                            vk::ImageCreateFlags::empty()
                        } else {
                            vk::ImageCreateFlags::MUTABLE_FORMAT
                        },
                    );
            }
        }
        vk::Result::SUCCESS
    }

    unsafe extern "system" fn load(
        _: vk::Instance,
        name: *const std::ffi::c_char,
    ) -> vk::PFN_vkVoidFunction {
        let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_bytes();
        // Vulkan's public loader returns erased function pointers. The matching
        // typed signatures above are restored by ash's generated dispatch table.
        match name {
            b"vkGetPhysicalDeviceVideoCapabilitiesKHR" => Some(unsafe {
                std::mem::transmute::<
                    vk::PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR,
                    unsafe extern "system" fn(),
                >(capabilities)
            }),
            b"vkGetPhysicalDeviceVideoFormatPropertiesKHR" => Some(unsafe {
                std::mem::transmute::<
                    vk::PFN_vkGetPhysicalDeviceVideoFormatPropertiesKHR,
                    unsafe extern "system" fn(),
                >(formats)
            }),
            _ => None,
        }
    }

    fn query(driver: &mut Driver, codec: Codec) -> anyhow::Result<()> {
        query_output(driver, codec, false)
    }
    fn query_output(driver: &mut Driver, codec: Codec, direct: bool) -> anyhow::Result<()> {
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: load,
            })
        };
        let instance = unsafe { ash::Instance::load(entry.static_fn(), vk::Instance::null()) };
        let video = ash::khr::video_queue::Instance::new(&entry, &instance);
        let format = driver.format;
        available(
            &video,
            vk::PhysicalDevice::from_raw(driver as *mut Driver as u64),
            codec,
            format,
            direct,
        )
    }

    #[test]
    fn exact_profiles_retry_only_incompatible_combined_outputs() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            for failure in [11, 12] {
                let mut driver = Driver {
                    failure,
                    ..Default::default()
                };
                query(&mut driver, codec).unwrap();
                assert!(driver.usages.contains(
                    &(vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::SAMPLED)
                ));
                assert!(
                    driver
                        .usages
                        .contains(&vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR)
                );
            }
            let mut lost = Driver {
                failure: 13,
                ..Default::default()
            };
            assert!(query(&mut lost, codec).is_err());
            assert_eq!(lost.usages.len(), 1);
            let mut export = Driver {
                failure: 7,
                distinct: true,
                ..Default::default()
            };
            query_output(&mut export, codec, true).unwrap();
            assert!(export.usages.is_empty());
        }
    }

    #[test]
    fn av1_main_requires_sampleable_video_output_and_complete_reference_capacity() {
        for ten_bit in [false, true] {
            for distinct in [false, true] {
                let mut d = Driver {
                    format: crate::video_format::Format {
                        ten_bit,
                        full_chroma: false,
                    },
                    distinct,
                    ..Default::default()
                };
                query(&mut d, Codec::Av1).unwrap();
                let (op, chroma, luma, depth, _, streaming) = d.profiles[0];
                assert_eq!(op, vk::VideoCodecOperationFlagsKHR::DECODE_AV1);
                assert_eq!(chroma, vk::VideoChromaSubsamplingFlagsKHR::TYPE_420);
                assert!(streaming);
                assert_eq!(
                    (luma, depth),
                    (
                        crate::video_layout::depth(d.format),
                        crate::video_layout::depth(d.format)
                    )
                );
                assert!(
                    d.usages
                        .iter()
                        .any(|u| u.contains(vk::ImageUsageFlags::SAMPLED))
                );
                for error in [1, 2, 3, 4, 5, 9, 10] {
                    d.failure = error;
                    assert!(query(&mut d, Codec::Av1).is_err());
                }
                d.failure = 0;
                d.format.full_chroma = true;
                assert!(query(&mut d, Codec::Av1).is_err());
            }
        }
    }

    #[test]
    fn linux_exact_profile_queries_require_original_sampleable_output_and_reference_images() {
        for full_chroma in [false, true] {
            for ten_bit in [false, true] {
                let format = crate::video_format::Format {
                    full_chroma,
                    ten_bit,
                };
                for distinct in [false, true] {
                    let mut driver = Driver {
                        format,
                        distinct,
                        ..Default::default()
                    };
                    query(&mut driver, Codec::Hevc).unwrap();
                    assert_eq!(
                        driver.profiles,
                        [(
                            vk::VideoCodecOperationFlagsKHR::DECODE_H265,
                            crate::video_layout::chroma(format),
                            crate::video_layout::depth(format),
                            crate::video_layout::depth(format),
                            format.hevc_profile(),
                            true
                        )]
                    );
                    let surfaces = Surfaces {
                        layered: true,
                        distinct,
                    };
                    let mut expected = vec![surfaces.output_usage(); 2];
                    if distinct {
                        expected.extend([surfaces.reference_usage(); 2]);
                    }
                    assert_eq!(driver.usages, expected);
                    assert_eq!(
                        driver.format_profiles,
                        vec![Some((1, format)); driver.usages.len()]
                    );
                }
            }
        }
        let mut baseline = Driver::default();
        query(&mut baseline, Codec::H264).unwrap();
        assert_eq!(
            baseline.profiles[0].0,
            vk::VideoCodecOperationFlagsKHR::DECODE_H264
        );
        assert!(baseline.profiles[0].5);
    }

    #[test]
    fn linux_unusable_driver_responses_never_advertise_full_chroma() {
        for failure in 1..=10 {
            let mut driver = Driver {
                format: crate::video_format::Format {
                    full_chroma: true,
                    ten_bit: true,
                },
                distinct: true,
                failure,
                ..Default::default()
            };
            assert!(
                query(&mut driver, Codec::Hevc).is_err(),
                "response {failure}"
            );
            if failure <= 3 {
                assert!(driver.usages.is_empty());
            } else {
                assert!(!driver.usages.is_empty());
            }
            if failure == 9 || failure == 10 {
                assert_eq!(driver.usages.len(), 2);
            }
        }
    }

    #[test]
    fn linux_negotiation_uses_each_exact_native_depth_result_independently() {
        for broken_depth in [false, true] {
            for failure in 1..=10 {
                let mut queried = Vec::new();
                let caps = crate::video_format::Capabilities::query(true, true, |format| {
                    let mut driver = Driver {
                        format,
                        distinct: true,
                        failure: if format.ten_bit == broken_depth {
                            failure
                        } else {
                            0
                        },
                        ..Default::default()
                    };
                    queried.push(format);
                    query(&mut driver, Codec::Hevc).is_ok()
                });
                assert_eq!(queried.len(), 2);
                assert_ne!(queried[0].ten_bit, queried[1].ten_bit);
                for requested_depth in [false, true] {
                    let selected = caps.select(true, requested_depth, true);
                    assert!(selected.hevc);
                    assert_eq!(selected.format.ten_bit, requested_depth);
                    assert_eq!(
                        selected.format.full_chroma,
                        requested_depth != broken_depth,
                        "failed depth={broken_depth}, requested={requested_depth}, response={failure}"
                    );
                }
            }
        }
    }
}
