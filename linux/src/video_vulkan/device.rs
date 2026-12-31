//! One Vulkan device for decode and the presentation adapter.
use anyhow::{Context as _, Result, bail, ensure};
use ash::vk;
use evoparseq_core::config::{Video, VideoCodec};

fn require_hevc(video: Video, caps: crate::video_format::Capabilities) -> Result<()> {
    if video.codec != VideoCodec::Hevc {
        return Ok(());
    }
    ensure!(
        caps.hevc8,
        "HEVC Main decoding is unavailable on this Vulkan adapter. Choose H.264 or another GPU."
    );
    ensure!(
        !video.is_10bit() || caps.hevc10,
        "HEVC Main10 decoding is unavailable on this Vulkan adapter. Turn off HDR and 10-bit or select another GPU."
    );
    ensure!(
        !video.full_chroma || caps.full_chroma(video.is_10bit()),
        "HEVC {}-bit 4:4:4 decoding is unavailable. Turn off 4:4:4 or select another GPU.",
        if video.is_10bit() { 10 } else { 8 }
    );
    Ok(())
}

#[test]
fn hevc_is_checked_before_selecting_the_adapter() {
    use crate::video_format::Capabilities;
    let mut caps = Capabilities::default();
    let mut v = Video {
        codec: VideoCodec::Hevc,
        ..Default::default()
    };
    assert!(
        require_hevc(v, caps)
            .unwrap_err()
            .to_string()
            .contains("Main ")
    );
    caps.hevc8 = true;
    require_hevc(v, caps).unwrap();
    v.full_chroma = true;
    assert!(
        require_hevc(v, caps)
            .unwrap_err()
            .to_string()
            .contains("8-bit 4:4:4")
    );
    caps.full8 = true;
    require_hevc(v, caps).unwrap();
    for hdr in [true, false] {
        v.hdr = hdr;
        v.ten_bit = !hdr;
        assert!(
            require_hevc(v, caps)
                .unwrap_err()
                .to_string()
                .contains("Main10")
        );
        let mut deep = Capabilities {
            hevc10: true,
            ..caps
        };
        assert!(
            require_hevc(v, deep)
                .unwrap_err()
                .to_string()
                .contains("10-bit 4:4:4")
        );
        deep.full10 = true;
        require_hevc(v, deep).unwrap();
    }
    for codec in [VideoCodec::H264, VideoCodec::Av1] {
        require_hevc(
            Video {
                codec,
                ..Default::default()
            },
            Capabilities::default(),
        )
        .unwrap();
    }
}
use std::{ffi::CStr, sync::Arc};

pub struct Context {
    pub(crate) export_enabled: bool,
    pub(super) blocked: std::sync::atomic::AtomicBool,
    pub(crate) direct: Option<wayland_client::Connection>,
    pub adapter_name: String,
    pub instance: ash::Instance,
    pub raw: ash::Device,
    pub physical: vk::PhysicalDevice,
    pub decode_family: u32,
    pub av1: bool,
    pub hevc: bool,
    pub hevc10: bool,
    pub formats: crate::video_format::Capabilities,
    pub timestamp_bits: u32,
    pub timestamp_period: f32,
    pub decode_status: bool,
    pub timeline_sync: bool,
    pub(super) sync2: super::sync2::Path,
    pub decode_queue: vk::Queue,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub video: super::commands::Commands,
    pub properties: vk::PhysicalDeviceMemoryProperties,
    // Keep the instance/adapter alive while native session resources exist.
    _instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
}

pub fn adapters(instance: &wgpu::Instance) -> Vec<crate::connection_settings::GpuPreference> {
    let mut result = Vec::new();
    for adapter in instance.enumerate_adapters(wgpu::Backends::VULKAN) {
        let info = adapter.get_info();
        if !matches!(
            info.device_type,
            wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
        ) {
            continue;
        }
        let preference = identity(instance, &adapter);
        if !result.contains(&preference) {
            result.push(preference);
        }
    }
    result
}

fn identity(
    instance: &wgpu::Instance,
    adapter: &wgpu::Adapter,
) -> crate::connection_settings::GpuPreference {
    let info = adapter.get_info();
    // The persisted schema stays the same as Windows. Its native identity slot
    // contains a stable hash of the complete UUID on Linux, never an index.
    let luid = unsafe {
        instance
            .as_hal::<wgpu::hal::api::Vulkan>()
            .zip(adapter.as_hal::<wgpu::hal::api::Vulkan>())
            .map(|(i, a)| {
                let mut ids = vk::PhysicalDeviceIDProperties::default();
                let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut ids);
                i.shared_instance()
                    .raw_instance()
                    .get_physical_device_properties2(a.raw_physical_device(), &mut props);
                use sha2::Digest;
                u64::from_le_bytes(
                    sha2::Sha256::digest(ids.device_uuid)[..8]
                        .try_into()
                        .unwrap(),
                )
            })
            .unwrap_or(0)
    };
    crate::connection_settings::GpuPreference {
        name: info.name,
        vendor_id: info.vendor,
        device_id: info.device,
        subsystem_id: 0,
        revision: 0,
        luid,
    }
}

pub fn create(
    instance: &wgpu::Instance,
    preference: Option<&crate::connection_settings::GpuPreference>,
) -> Result<Arc<Context>> {
    create_for(instance, preference, false, false)
}

pub fn create_for(
    instance: &wgpu::Instance,
    preference: Option<&crate::connection_settings::GpuPreference>,
    require_av1: bool,
    ten_bit: bool,
) -> Result<Arc<Context>> {
    create_for_output(
        instance,
        preference,
        Video {
            codec: if require_av1 {
                VideoCodec::Av1
            } else {
                VideoCodec::H264
            },
            ten_bit,
            ..Default::default()
        },
        false,
    )
}
pub fn create_for_output(
    instance: &wgpu::Instance,
    preference: Option<&crate::connection_settings::GpuPreference>,
    video: Video,
    direct: bool,
) -> Result<Arc<Context>> {
    let require_av1 = video.codec == VideoCodec::Av1;
    let ten_bit = video.is_10bit();
    crate::event_log::record(
        "INFO",
        "vulkan_adapter_requested",
        serde_json::json!({
            "source": if preference.is_some() { "settings" } else { "automatic" },
            "stored_vendor_id": preference.map(|p| p.vendor_id), "stored_device_id": preference.map(|p| p.device_id),
        }),
    );
    let mut reasons = Vec::new();
    let adapters = instance.enumerate_adapters(wgpu::Backends::VULKAN);
    let identities: Vec<_> = adapters.iter().map(|a| identity(instance, a)).collect();
    let preferred_index = preference
        .map(|p| {
            p.match_index(&identities)
                .context("The selected Vulkan adapter is unavailable or ambiguous")
        })
        .transpose()?;
    for (index, adapter) in adapters.into_iter().enumerate() {
        let info = adapter.get_info();
        if preferred_index.is_some_and(|selected| index != selected) {
            continue;
        }
        match unsafe {
            create_on(instance, &adapter, require_av1, ten_bit, direct).or_else(|e| {
                if direct {
                    create_on(instance, &adapter, require_av1, ten_bit, false)
                } else {
                    Err(e)
                }
            })
        } {
            Ok(context) => {
                let caps = context.formats;
                let check = require_hevc(video, caps);
                crate::event_log::record(
                    "INFO",
                    "linux_video_preflight",
                    serde_json::json!({
                        "codec": video.codec.label(), "ten_bit": ten_bit, "hdr": video.hdr,
                        "full_chroma": video.full_chroma, "direct_requested": direct,
                        "hevc_main": caps.hevc8, "hevc_main10": caps.hevc10,
                        "hevc_444_8": caps.full8, "hevc_444_10": caps.full10,
                        "accepted": check.is_ok(), "vendor_id": info.vendor, "device_id": info.device
                    }),
                );
                if let Err(reason) = check {
                    crate::event_log::record(
                        "WARN",
                        "vulkan_adapter_rejected",
                        serde_json::json!({
                            "vendor_id":info.vendor,"device_id":info.device,"codec":video.codec.label(),
                            "ten_bit":ten_bit,"full_chroma":video.full_chroma,"reason":"hevc_preflight"
                        }),
                    );
                    reasons.push(format!("{}: {reason}", info.name));
                    continue;
                }

                crate::event_log::record(
                    "INFO",
                    "vulkan_adapter_selected",
                    serde_json::json!({
                        "adapter": info.name, "vendor_id": info.vendor, "device_id": info.device,
                    }),
                );
                return Ok(Arc::new(context));
            }
            Err(error) => {
                let info = adapter.get_info();
                crate::event_log::record(
                    "WARN",
                    "vulkan_adapter_rejected",
                    serde_json::json!({
                        "vendor_id":info.vendor,"device_id":info.device,"av1_required":require_av1,"ten_bit":ten_bit,
                        "reason":probe_stage(&error),"vk_result":error.downcast_ref::<vk::Result>().map(|r|r.as_raw())
                    }),
                );
                reasons.push(format!("{}: {error:#}", info.name));
            }
        }
    }
    if reasons.is_empty() && preference.is_some() {
        bail!("The selected Vulkan adapter is unavailable");
    }
    bail!("Could not start Vulkan Video. {}", reasons.join("; "))
}

#[cfg(test)]
fn matches_preference(
    name: &str,
    vendor: u32,
    device: u32,
    preference: Option<&crate::connection_settings::GpuPreference>,
) -> bool {
    preference.is_none_or(|p| {
        p.match_index(&[crate::connection_settings::GpuPreference {
            name: name.into(),
            vendor_id: vendor,
            device_id: device,
            subsystem_id: 0,
            revision: 0,
            luid: 0,
        }])
        .is_some()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_gpu_identity_tracks_hardware_across_names_order_and_reboot() {
        use crate::connection_settings::GpuPreference as G;
        let gpu = |name: &str, vendor_id, device_id, luid| G {
            name: name.into(),
            vendor_id,
            device_id,
            luid,
            subsystem_id: 0,
            revision: 0,
        };
        let saved = gpu("old NVIDIA name", 0x10de, 0x2504, 8);
        let nvidia = gpu("new NVIDIA name", 0x10de, 0x2504, 8);
        let amd = gpu("AMD Radeon", 0x1002, 0x1900, 3);
        let intel = gpu("Intel", 0x8086, 0x1916, 4);
        for available in [
            vec![amd.clone(), nvidia.clone(), intel.clone()],
            vec![intel, amd, nvidia.clone()],
        ] {
            assert_eq!(
                available[saved.match_index(&available).unwrap()].vendor_id,
                0x10de
            );
        }
        let legacy = G {
            luid: 0,
            ..saved.clone()
        };
        assert_eq!(legacy.match_index(std::slice::from_ref(&nvidia)), Some(0));
        let second = G {
            luid: 9,
            ..nvidia.clone()
        };
        assert_eq!(legacy.match_index(&[nvidia.clone(), second]), None);
        assert_eq!(
            saved.match_index(&[G {
                device_id: 0x1234,
                ..nvidia
            }]),
            None
        );
    }
    #[test]
    fn linux_saved_gpu_selection_survives_enumeration_order_and_rejects_stale_identity() {
        use crate::connection_settings::GpuPreference;
        let saved = GpuPreference {
            name: "NVIDIA GeForce RTX 3060".into(),
            vendor_id: 0x10de,
            device_id: 0x2504,
            subsystem_id: 0,
            revision: 0,
            luid: 0,
        };
        let json = serde_json::to_string(&saved).unwrap();
        let saved = serde_json::from_str::<GpuPreference>(&json).unwrap();
        let devices = [
            ("AMD Radeon 780M", 0x1002, 0x1900),
            (saved.name.as_str(), 0x10de, 0x2504),
        ];
        for device in devices.iter().chain(devices.iter().rev()) {
            assert_eq!(
                matches_preference(device.0, device.1, device.2, Some(&saved)),
                device.1 == 0x10de
            );
        }
        assert!(!matches_preference(
            &saved.name,
            0x10de,
            0x9999,
            Some(&saved)
        ));
        assert!(matches_preference("AMD Radeon 780M", 0x1002, 0x1900, None));
    }
}

fn output_features(
    available: wgpu::Features,
    ten_bit: bool,
    direct: bool,
) -> Result<wgpu::Features> {
    if direct {
        // DMA-BUF output never creates wgpu plane views.
        return Ok(wgpu::Features::empty());
    }
    sampling_features(available, ten_bit)
}

#[test]
fn export_does_not_require_shader_plane_sampling() {
    for ten in [false, true] {
        assert!(
            output_features(wgpu::Features::empty(), ten, true)
                .unwrap()
                .is_empty()
        );
        assert!(output_features(wgpu::Features::empty(), ten, false).is_err());
    }
}

fn sampling_features(available: wgpu::Features, ten_bit: bool) -> Result<wgpu::Features> {
    let features = wgpu::Features::TEXTURE_FORMAT_NV12
        | (available
            & (wgpu::Features::TEXTURE_FORMAT_P010 | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM));
    ensure!(available.contains(features), "NV12 sampling unavailable");
    ensure!(
        !ten_bit
            || features.contains(
                wgpu::Features::TEXTURE_FORMAT_P010 | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
            ),
        "10-bit Vulkan sampling unavailable"
    );
    Ok(features)
}
fn decode_queue(
    families: &[vk::QueueFamilyProperties],
    operations: &[vk::QueueFamilyVideoPropertiesKHR<'_>],
    require_av1: bool,
    hevc_enabled: bool,
    av1_enabled: bool,
) -> Result<(u32, bool)> {
    ensure!(
        families.len() == operations.len(),
        "Incomplete video queue properties"
    );
    ensure!(!require_av1 || av1_enabled, "Missing AV1 decode extension");
    let codec_queue = |index: usize| {
        families[index]
            .queue_flags
            .contains(vk::QueueFlags::VIDEO_DECODE_KHR)
            && operations[index]
                .video_codec_operations
                .contains(if require_av1 {
                    vk::VideoCodecOperationFlagsKHR::DECODE_AV1
                } else {
                    vk::VideoCodecOperationFlagsKHR::DECODE_H264
                })
    };
    let decode_family = (0..families.len())
        .find(|&i| {
            codec_queue(i)
                && hevc_enabled
                && operations[i]
                    .video_codec_operations
                    .contains(vk::VideoCodecOperationFlagsKHR::DECODE_H265)
        })
        .or_else(|| (0..families.len()).find(|&i| codec_queue(i)))
        .context("Requested Vulkan Video decode queue unavailable")? as u32;
    let av1 = av1_enabled
        && operations[decode_family as usize]
            .video_codec_operations
            .contains(vk::VideoCodecOperationFlagsKHR::DECODE_AV1);
    Ok((decode_family, av1))
}

#[test]
fn av1_requires_the_requested_queue_and_usable_pixel_format() {
    use vk::VideoCodecOperationFlagsKHR as Codec;
    use wgpu::Features as F;
    let nv12 = F::TEXTURE_FORMAT_NV12;
    let p010 = F::TEXTURE_FORMAT_P010 | F::TEXTURE_FORMAT_16BIT_NORM;
    assert!(sampling_features(p010, false).is_err());
    assert!(sampling_features(nv12 | F::TEXTURE_FORMAT_P010, true).is_err());
    assert_eq!(sampling_features(nv12, false).unwrap(), nv12);
    assert_eq!(sampling_features(nv12 | p010, true).unwrap(), nv12 | p010);
    let graphics = vk::QueueFamilyProperties::default().queue_flags(vk::QueueFlags::GRAPHICS);
    let video = vk::QueueFamilyProperties::default().queue_flags(vk::QueueFlags::VIDEO_DECODE_KHR);
    let families = [graphics, video, video];
    let ops = |codec| vk::QueueFamilyVideoPropertiesKHR::default().video_codec_operations(codec);
    let operations = [
        ops(Codec::DECODE_AV1),
        ops(Codec::DECODE_H264),
        ops(Codec::DECODE_AV1 | Codec::DECODE_H265 | Codec::DECODE_H264),
    ];
    assert!(decode_queue(&families, &operations, true, true, false).is_err());
    assert!(decode_queue(&families[..2], &operations[..2], true, true, true).is_err());
    assert_eq!(
        decode_queue(&families, &operations, true, false, true).unwrap(),
        (2, true)
    );
    assert_eq!(
        decode_queue(&families, &operations, false, false, true).unwrap(),
        (1, false)
    );
    assert_eq!(
        decode_queue(&families, &operations, false, true, false).unwrap(),
        (2, false)
    );
}

unsafe fn create_on(
    instance: &wgpu::Instance,
    adapter: &wgpu::Adapter,
    require_av1: bool,
    ten_bit: bool,
    direct: bool,
) -> Result<Context> {
    let hal_instance = unsafe { instance.as_hal::<wgpu::hal::api::Vulkan>() }
        .context("Vulkan instance unavailable")?;
    let hal_adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }
        .context("Vulkan adapter unavailable")?;
    let raw_instance = hal_instance.shared_instance().raw_instance();
    let physical = hal_adapter.raw_physical_device();
    let features = output_features(adapter.features(), ten_bit, direct).context(Sampling)?;
    let extensions = unsafe { raw_instance.enumerate_device_extension_properties(physical)? };
    let available = |name: &CStr| {
        extensions
            .iter()
            .any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == name })
    };
    let mut required = hal_adapter.required_device_extensions(features);
    let export_enabled = enable_export(direct, &mut required, available);
    for extension in [
        ash::khr::video_queue::NAME,
        ash::khr::video_decode_queue::NAME,
        if require_av1 {
            ash::khr::video_decode_av1::NAME
        } else {
            ash::khr::video_decode_h264::NAME
        },
    ] {
        ensure!(
            available(extension),
            "Missing {}",
            extension.to_string_lossy()
        );
        if !required.contains(&extension) {
            required.push(extension);
        }
    }
    let count = unsafe { raw_instance.get_physical_device_queue_family_properties2_len(physical) };
    let mut operations = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
    let mut statuses = vec![vk::QueueFamilyQueryResultStatusPropertiesKHR::default(); count];
    let mut queries: Vec<_> = operations
        .iter_mut()
        .zip(&mut statuses)
        .map(|(op, status)| {
            vk::QueueFamilyProperties2::default()
                .push_next(op)
                .push_next(status)
        })
        .collect();
    unsafe { raw_instance.get_physical_device_queue_family_properties2(physical, &mut queries) };
    let families: Vec<_> = queries.iter().map(|q| q.queue_family_properties).collect();
    drop(queries);
    let graphics_family = families
        .iter()
        .position(|q| {
            q.queue_flags
                .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
        })
        .context("Graphics/compute queue unavailable")? as u32;
    let (decode_family, av1) = decode_queue(
        &families,
        &operations,
        require_av1,
        available(ash::khr::video_decode_h265::NAME),
        available(ash::khr::video_decode_av1::NAME),
    )?;
    if av1 && !required.contains(&ash::khr::video_decode_av1::NAME) {
        required.push(ash::khr::video_decode_av1::NAME);
    }
    if require_av1 {
        let entry = unsafe { ash::Entry::load()? };
        let video = ash::khr::video_queue::Instance::new(&entry, raw_instance);
        crate::video_profile::available(
            &video,
            physical,
            crate::video_profile::Codec::Av1,
            crate::video_format::Format {
                ten_bit,
                full_chroma: false,
            },
            direct,
        )
        .context("AV1 Main original-surface path unavailable")?;
    } else {
        codec_available(
            raw_instance,
            physical,
            false,
            crate::video_format::Format::NV12,
            direct,
        )
        .context("H.264 original-surface path unavailable")?;
    }
    let hevc = available(ash::khr::video_decode_h265::NAME)
        && codec_available(
            raw_instance,
            physical,
            true,
            crate::video_format::Format::NV12,
            direct,
        )
        .is_ok()
        && operations[decode_family as usize]
            .video_codec_operations
            .contains(vk::VideoCodecOperationFlagsKHR::DECODE_H265);
    let hevc10 = hevc
        && (direct
            || features.contains(
                wgpu::Features::TEXTURE_FORMAT_P010 | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
            ))
        && codec_available(
            raw_instance,
            physical,
            true,
            crate::video_format::Format {
                full_chroma: false,
                ten_bit: true,
            },
            direct,
        )
        .is_ok();
    let formats = crate::video_format::Capabilities::query(hevc, hevc10, |format| {
        codec_available(raw_instance, physical, true, format, direct).is_ok()
    });
    if hevc && !required.contains(&ash::khr::video_decode_h265::NAME) {
        required.push(ash::khr::video_decode_h265::NAME);
    }
    let priorities = [1.0];
    let mut queues = vec![
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(graphics_family)
            .queue_priorities(&priorities),
    ];
    if decode_family != graphics_family {
        queues.push(
            vk::DeviceQueueCreateInfo::default()
                .queue_family_index(decode_family)
                .queue_priorities(&priorities),
        );
    }
    use super::sync2::Api;
    let properties = unsafe { raw_instance.get_physical_device_properties(physical) };
    let candidate = Api::select(
        hal_instance.shared_instance().instance_api_version(),
        properties.api_version,
        available(ash::khr::synchronization2::NAME),
    );
    let mut sync_features = vk::PhysicalDeviceSynchronization2Features::default();
    // HAL enables this feature when supported (also used for its own fences).
    // Preserve the synchronous path on devices without timeline semaphores.
    let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
    let mut queried = vk::PhysicalDeviceFeatures2::default().push_next(&mut timeline);
    if candidate != Api::Legacy {
        queried = queried.push_next(&mut sync_features);
    }
    unsafe { raw_instance.get_physical_device_features2(physical, &mut queried) };
    let api = candidate.enable(sync_features.synchronization2 != 0, &mut required);
    let names: Vec<_> = required.iter().map(|name| name.as_ptr()).collect();
    let timeline_sync =
        properties.api_version >= vk::API_VERSION_1_2 && timeline.timeline_semaphore != 0;
    let mut physical_features = hal_adapter.physical_device_features(&required, features);
    let mut info = physical_features.add_to_device_create(
        vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&names),
    );
    // The pinned HAL does not chain Vulkan13 or Synchronization2 itself.
    let mut enable = vk::PhysicalDeviceSynchronization2Features::default().synchronization2(true);
    if api != Api::Legacy {
        info = info.push_next(&mut enable);
    }
    let raw = unsafe { raw_instance.create_device(physical, &info, None)? };
    let memory = wgpu::MemoryHints::MemoryUsage;
    let opened = match unsafe {
        hal_adapter.device_from_raw(
            raw.clone(),
            None,
            &required,
            features,
            &memory,
            graphics_family,
            0,
        )
    } {
        Ok(opened) => opened,
        Err(error) => {
            unsafe { raw.destroy_device(None) };
            return Err(error.into());
        }
    };
    let (device, queue) = unsafe {
        adapter.create_device_from_hal(
            opened,
            &wgpu::DeviceDescriptor {
                label: Some("EvoParseq Vulkan video"),
                required_features: features,
                required_limits: adapter.limits(),
                memory_hints: memory,
                ..Default::default()
            },
        )
    }?;
    Ok(Context {
        blocked: Default::default(),
        export_enabled,
        direct: None,
        adapter_name: adapter.get_info().name,
        instance: raw_instance.clone(),
        physical,
        decode_family,
        av1,
        hevc,
        hevc10,
        formats,
        timeline_sync,
        sync2: super::sync2::Path::new(api, raw_instance, &raw),
        timestamp_bits: families[decode_family as usize].timestamp_valid_bits,
        timestamp_period: properties.limits.timestamp_period,
        decode_status: statuses[decode_family as usize].query_result_status_support != 0,
        decode_queue: unsafe { raw.get_device_queue(decode_family, 0) },
        properties: unsafe { raw_instance.get_physical_device_memory_properties(physical) },
        video: super::commands::Commands::new(raw_instance, &raw),
        raw,
        device,
        queue,
        _instance: instance.clone(),
        adapter: adapter.clone(),
    })
}

impl Context {
    pub fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32> {
        self.properties
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .find(|(i, memory)| bits & (1 << i) != 0 && memory.property_flags.contains(flags))
            .map(|(i, _)| i as u32)
            .context("No compatible Vulkan memory type")
    }

    pub fn wait_graphics(&self) -> Result<()> {
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_millis(100)),
            })
            .context("Graphics completion timeout")?;
        Ok(())
    }
}

fn probe_stage(error: &anyhow::Error) -> &'static str {
    if error.is::<crate::video_profile::SurfaceFormat>() {
        "surface_format"
    } else if error.is::<Sampling>() {
        "sampling_format"
    } else {
        match error.downcast_ref::<vk::Result>().copied() {
            Some(
                vk::Result::ERROR_VIDEO_PROFILE_CODEC_NOT_SUPPORTED_KHR
                | vk::Result::ERROR_VIDEO_PROFILE_OPERATION_NOT_SUPPORTED_KHR,
            ) => "decode_profile",
            Some(
                vk::Result::ERROR_VIDEO_PROFILE_FORMAT_NOT_SUPPORTED_KHR
                | vk::Result::ERROR_VIDEO_PICTURE_LAYOUT_NOT_SUPPORTED_KHR,
            ) => "surface_format",
            Some(_) => "vulkan_api",
            None => "adapter_setup",
        }
    }
}
#[derive(Debug)]
struct Sampling;
impl std::fmt::Display for Sampling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The selected GPU cannot sample this video format. Try 8-bit SDR or a different GPU.",
        )
    }
}
#[test]
fn stages_use_structured_causes() {
    let err = anyhow::anyhow!("sensitive");
    assert_eq!(probe_stage(&err), "adapter_setup");
    for (code, stage) in [
        (
            vk::Result::ERROR_VIDEO_PROFILE_CODEC_NOT_SUPPORTED_KHR,
            "decode_profile",
        ),
        (
            vk::Result::ERROR_VIDEO_PROFILE_OPERATION_NOT_SUPPORTED_KHR,
            "decode_profile",
        ),
        (
            vk::Result::ERROR_VIDEO_PROFILE_FORMAT_NOT_SUPPORTED_KHR,
            "surface_format",
        ),
        (
            vk::Result::ERROR_VIDEO_PICTURE_LAYOUT_NOT_SUPPORTED_KHR,
            "surface_format",
        ),
        (vk::Result::ERROR_DEVICE_LOST, "vulkan_api"),
    ] {
        assert_eq!(
            probe_stage(&anyhow::Error::new(code).context("driver")),
            stage
        );
    }
    assert_eq!(
        probe_stage(&anyhow::anyhow!("private").context(Sampling)),
        "sampling_format"
    );
    assert_eq!(
        probe_stage(&anyhow::anyhow!("private").context(crate::video_profile::SurfaceFormat)),
        "surface_format"
    );
    assert!(Sampling.to_string().contains("8-bit"));
}
fn codec_available(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    hevc: bool,
    format: crate::video_format::Format,
    direct: bool,
) -> Result<()> {
    let entry = unsafe { ash::Entry::load()? };
    let video = ash::khr::video_queue::Instance::new(&entry, instance);
    crate::video_profile::available(
        &video,
        physical,
        if hevc {
            crate::video_profile::Codec::Hevc
        } else {
            crate::video_profile::Codec::H264
        },
        format,
        direct,
    )
    .inspect_err(|error| {
        if hevc {
            crate::event_log::record("INFO", "linux_hevc_probe_failed", serde_json::json!({
                "stage": probe_stage(error), "ten_bit": format.ten_bit, "full_chroma": format.full_chroma,
                "vk_result": error.downcast_ref::<vk::Result>().map(|r|r.as_raw())
            }));
        }
    })
}

fn enable_export(
    direct: bool,
    required: &mut Vec<&'static CStr>,
    available: impl Fn(&CStr) -> bool,
) -> bool {
    let export = [
        ash::khr::external_memory_fd::NAME,
        ash::ext::external_memory_dma_buf::NAME,
        ash::ext::image_drm_format_modifier::NAME,
        ash::ext::queue_family_foreign::NAME,
    ];
    let export_enabled = direct && export.into_iter().all(available);
    if export_enabled {
        for ext in export {
            if !required.contains(&ext) {
                required.push(ext);
            }
        }
    }
    export_enabled
}
#[test]
fn export_extensions_are_optional_atomic_and_idempotent() {
    let mut required = vec![ash::khr::external_memory_fd::NAME];
    assert!(!enable_export(false, &mut required, |_| panic!()));
    assert_eq!(required.len(), 1);
    let mut all = Vec::new();
    assert!(enable_export(true, &mut all, |_| true));
    assert_eq!(all.len(), 4);
    for missing in &all {
        assert!(!enable_export(true, &mut required, |name| name != *missing));
        assert_eq!(required.len(), 1);
    }
    for _ in 0..2 {
        assert!(enable_export(true, &mut required, |_| true));
        assert_eq!(required, all);
    }
}
