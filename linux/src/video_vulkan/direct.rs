//! Import only decoder-owned, two- or three-plane DMA-BUFs. No staging, pixel access or shader.

use anyhow::{Context as _, Result, ensure};
use ash::vk;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_registry},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as dma,
};

#[derive(Default)]
struct State {
    modifiers: Vec<(u32, u64)>,
    buffers: Vec<Option<wl_buffer::WlBuffer>>,
    busy: Vec<bool>,
}
impl Drop for State {
    fn drop(&mut self) {
        for b in self.buffers.iter().flatten() {
            b.destroy();
        }
    }
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<dma::ZwpLinuxDmabufV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &dma::ZwpLinuxDmabufV1,
        e: dma::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let dma::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = e
        {
            s.modifiers
                .push((format, ((modifier_hi as u64) << 32) | modifier_lo as u64));
        }
    }
}
impl Dispatch<params::ZwpLinuxBufferParamsV1, usize> for State {
    fn event(
        s: &mut Self,
        p: &params::ZwpLinuxBufferParamsV1,
        e: params::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let params::Event::Created { buffer } = e {
            s.buffers[*i] = Some(buffer);
        }
        p.destroy();
    }
    wayland_client::event_created_child!(State,params::ZwpLinuxBufferParamsV1,[params::EVT_CREATED_OPCODE=>(wl_buffer::WlBuffer,())]);
}
impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        s: &mut Self,
        b: &wl_buffer::WlBuffer,
        e: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = e
            && let Some(i) = s.buffers.iter().position(|v| v.as_ref() == Some(b))
        {
            s.busy[i] = false;
        }
    }
}
pub(super) struct Pool {
    queue: EventQueue<State>,
    state: State,
    manager: dma::ZwpLinuxDmabufV1,
    format: u32,
    pub modifier: u64,
    pub slot: usize,
    pub initialized: Vec<bool>,
    pub(super) presented: bool,
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.manager.destroy();
    }
}
fn next_slot(busy: &[bool], start: usize) -> Option<usize> {
    (0..busy.len())
        .map(|i| (start + i) % busy.len())
        .find(|&i| !busy[i])
}
const YU24: u32 = u32::from_le_bytes(*b"YU24");
fn fourcc(pixel: vk::Format) -> Result<u32> {
    match pixel {
        vk::Format::G8_B8R8_2PLANE_420_UNORM => Ok(u32::from_le_bytes(*b"NV12")),
        vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16 => Ok(u32::from_le_bytes(*b"P010")),
        vk::Format::G8_B8_R8_3PLANE_444_UNORM => Ok(YU24),
        // Three-plane 10-bit Vulkan samples are MSB aligned. DRM Y410 is packed.
        _ => anyhow::bail!(Stage::Unsupported("pixel_format")),
    }
}
fn plane_count(format: u32) -> u32 {
    if format == YU24 { 3 } else { 2 }
}
pub const HANDLE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

#[derive(Debug)]
pub(super) enum Stage {
    Unsupported(&'static str),
    Transient(&'static str),
}
impl Stage {
    fn name(&self) -> &'static str {
        match self {
            Self::Unsupported(name) | Self::Transient(name) => name,
        }
    }
}
impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}
pub(super) fn failure(error: &anyhow::Error) -> serde_json::Value {
    // Never log arbitrary error strings, compositor messages or file descriptors.
    let stage = error
        .downcast_ref::<Stage>()
        .map_or("decoder_setup", Stage::name);
    let vk_result = error.downcast_ref::<vk::Result>().map(|e| e.as_raw());
    let os_code = error
        .downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error());
    serde_json::json!({"stage":stage,"vk_result":vk_result,"os_code":os_code})
}
impl Pool {
    pub fn new(
        connection: &Connection,
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
        pixel: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Result<Self> {
        Self::negotiate(
            connection,
            pixel,
            profile,
            usage,
            |values| {
                let mut mods = vk::DrmFormatModifierPropertiesListEXT::default();
                if !values.is_empty() {
                    mods = mods.drm_format_modifier_properties(values);
                }
                unsafe {
                    instance.get_physical_device_format_properties2(
                        physical,
                        pixel,
                        &mut vk::FormatProperties2::default().push_next(&mut mods),
                    )
                };
                mods.drm_format_modifier_count as usize
            },
            |info, props| unsafe {
                instance
                    .get_physical_device_image_format_properties2(
                        physical,
                        info,
                        &mut vk::ImageFormatProperties2::default().push_next(props),
                    )
                    .is_ok()
            },
        )
    }
    fn negotiate(
        connection: &Connection,
        pixel: vk::Format,
        profile: vk::VideoProfileInfoKHR<'_>,
        usage: vk::ImageUsageFlags,
        mut query: impl FnMut(&mut [vk::DrmFormatModifierPropertiesEXT]) -> usize,
        mut check: impl FnMut(
            &vk::PhysicalDeviceImageFormatInfo2<'_>,
            &mut vk::ExternalImageFormatProperties<'_>,
        ) -> bool,
    ) -> Result<Self> {
        let mut result = Self::connect(connection, fourcc(pixel)?)?;

        let count = query(&mut []);
        if count == 0 {
            result.report_modifiers(&[], usage, None);
            anyhow::bail!(Stage::Unsupported("no_gpu_modifiers"));
        }
        let mut values = vec![Default::default(); count];
        let written = query(&mut values);
        ensure!(written <= count, Stage::Transient("modifier_count_changed"));
        values.truncate(written);
        let selected = result.choose(&values, |modifier| {
            let profiles = [profile];
            let mut list = vk::VideoProfileListInfoKHR::default().profiles(&profiles);
            let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier);
            let mut external =
                vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(HANDLE);
            let info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(pixel)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(usage)
                .push_next(&mut modifier_info)
                .push_next(&mut external)
                .push_next(&mut list);
            let mut props = vk::ExternalImageFormatProperties::default();
            check(&info, &mut props)
                && props
                    .external_memory_properties
                    .external_memory_features
                    .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        });
        result.report_modifiers(
            &values,
            usage,
            selected.as_ref().ok().map(|_| result.modifier),
        );
        selected?;
        Ok(result)
    }
    fn connect(connection: &Connection, format: u32) -> Result<Self> {
        let (globals, mut queue) = registry_queue_init::<State>(connection)
            .context(Stage::Transient("wayland_registry"))?;
        let manager: dma::ZwpLinuxDmabufV1 = globals
            .bind(&queue.handle(), 3..=3, ())
            .context(Stage::Transient("wayland_dmabuf_bind"))?;
        let mut state = State::default();
        queue
            .roundtrip(&mut state)
            .context(Stage::Transient("wayland_modifiers"))?;

        Ok(Self {
            queue,
            state,
            manager,
            format,
            modifier: 0,
            slot: 0,
            initialized: vec![],
            presented: false,
        })
    }
    fn report_modifiers(
        &self,
        values: &[vk::DrmFormatModifierPropertiesEXT],
        usage: vk::ImageUsageFlags,
        selected: Option<u64>,
    ) {
        if crate::event_log::enabled() {
            crate::event_log::record(
                "INFO",
                "zero_copy_modifiers",
                self.modifiers(values, usage, selected),
            );
        }
    }
    fn modifiers(
        &self,
        values: &[vk::DrmFormatModifierPropertiesEXT],
        usage: vk::ImageUsageFlags,
        selected: Option<u64>,
    ) -> serde_json::Value {
        let hex = |m: u64| format!("{m:016x}");
        let wayland = self
            .state
            .modifiers
            .iter()
            .filter(|(f, _)| *f == self.format)
            .map(|(_, m)| hex(*m))
            .take(64)
            .collect::<Vec<_>>();
        let gpu=values.iter().take(64).map(|m|serde_json::json!({
            "modifier":hex(m.drm_format_modifier),"planes":m.drm_format_modifier_plane_count,
            "wayland_match":self.state.modifiers.contains(&(self.format,m.drm_format_modifier))
        })).collect::<Vec<_>>();
        serde_json::json!({"fourcc":self.format,"usage":usage.as_raw(),"gpu":gpu,"gpu_count":values.len(),"wayland":wayland,"wayland_count":self.state.modifiers.iter().filter(|(f,_)|*f==self.format).count(),"selected":selected.map(hex)})
    }
    fn choose(
        &mut self,
        values: &[vk::DrmFormatModifierPropertiesEXT],
        mut exportable: impl FnMut(u64) -> bool,
    ) -> Result<()> {
        let mut common = false;
        let mut compatible = false;
        for m in values {
            let modifier = m.drm_format_modifier;
            if !self.state.modifiers.contains(&(self.format, modifier)) {
                continue;
            }
            common = true;
            if m.drm_format_modifier_plane_count != plane_count(self.format) {
                continue;
            }
            compatible = true;
            if exportable(modifier) {
                self.modifier = modifier;
                return Ok(());
            }
        }
        anyhow::bail!(if !common {
            Stage::Unsupported("no_common_modifier")
        } else if !compatible {
            Stage::Unsupported("modifier_plane_count")
        } else {
            Stage::Transient("modifier_not_exportable")
        })
    }
    pub fn register(
        &mut self,
        instance: &ash::Instance,
        device: &ash::Device,
        image: vk::Image,
        memory: vk::DeviceMemory,
        size: (u32, u32),
    ) -> Result<()> {
        let api = ash::khr::external_memory_fd::Device::new(instance, device);
        // SAFETY: Vulkan transfers a fresh descriptor to the caller on success.
        let fd = unsafe {
            OwnedFd::from_raw_fd(
                api.get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(memory)
                        .handle_type(HANDLE),
                )?,
            )
        };
        let layout = |aspect| unsafe {
            device.get_image_subresource_layout(
                image,
                vk::ImageSubresource::default().aspect_mask(aspect),
            )
        };
        let layouts = [
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
        ]
        .map(layout);
        if self.format == YU24 {
            self.import(
                &fd,
                [
                    layouts[0],
                    layouts[1],
                    layout(vk::ImageAspectFlags::MEMORY_PLANE_2_EXT),
                ],
                size,
            )
        } else {
            self.import(&fd, layouts, size)
        }
    }
    fn import<const N: usize>(
        &mut self,
        fd: &OwnedFd,
        layouts: [vk::SubresourceLayout; N],
        size: (u32, u32),
    ) -> Result<()> {
        // Validate before allocating a transient params object. No partially
        // described buffer may survive an overflow or an invalid extent.
        let (width, height) = (i32::try_from(size.0)?, i32::try_from(size.1)?);
        ensure!(width > 0 && height > 0, "empty decoder surface");
        ensure!(N == plane_count(self.format) as usize, "wrong plane count");
        let mut planes = [(0u32, 0u32); N];
        for (i, layout) in layouts.iter().enumerate() {
            planes[i] = (layout.offset.try_into()?, layout.row_pitch.try_into()?);
            ensure!(planes[i].1 > 0, "empty plane stride");
        }
        let p = self
            .manager
            .create_params(&self.queue.handle(), self.state.buffers.len());
        for (i, (offset, stride)) in planes.into_iter().enumerate() {
            p.add(
                fd.as_fd(),
                i as u32,
                offset,
                stride,
                (self.modifier >> 32) as u32,
                self.modifier as u32,
            );
        }
        self.state.buffers.push(None);
        self.state.busy.push(false);
        self.initialized.push(false);
        p.create(width, height, self.format, params::Flags::empty());
        Ok(())
    }
    pub fn ready(&mut self) -> Result<()> {
        self.queue
            .roundtrip(&mut self.state)
            .context(Stage::Transient("wayland_import_roundtrip"))?;
        ensure!(
            !self.state.buffers.is_empty() && self.state.buffers.iter().all(Option::is_some),
            Stage::Transient("wayland_import_declined")
        );
        Ok(())
    }
    pub fn select(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        let Some(slot) = next_slot(&self.state.busy, self.slot + 1) else {
            // Never wait for wl_buffer.release or switch silently to conversion.
            crate::event_log::record(
                "INFO",
                "zero_copy_busy",
                serde_json::json!({"stage":"display_busy"}),
            );
            return Err(super::RejectedPicture(-1).into());
        };
        self.slot = slot;
        Ok(())
    }
    pub(super) fn present(
        &mut self,
        timing: &mut crate::video_output::Timing,
        attach: impl FnOnce(&wl_buffer::WlBuffer) -> Result<()>,
    ) -> Result<bool> {
        if self.state.busy[self.slot] {
            return Ok(false);
        }
        let Some(buffer) = self.state.buffers[self.slot].as_ref() else {
            anyhow::bail!("missing imported buffer")
        };
        let start = std::time::Instant::now();
        // Once the callback starts, a failed commit may already have handed
        // ownership to the compositor. Only wl_buffer.release permits reuse.
        self.state.busy[self.slot] = true;
        attach(buffer)?;
        self.presented = true;
        timing.record(start.elapsed());
        Ok(true)
    }
}
#[test]
fn leased_surfaces_are_not_overwritten() {
    assert!(fourcc(vk::Format::G10X6_B10X6_R10X6_3PLANE_444_UNORM_3PACK16).is_err());
    assert_eq!(next_slot(&[], 0), None);
    assert_eq!(next_slot(&[true, true], 1), None);
    assert_eq!(next_slot(&[false, true, true], 1), Some(0));
    assert_eq!(next_slot(&[true, false, false], 2), Some(2));
    assert_eq!(
        fourcc(vk::Format::G8_B8R8_2PLANE_420_UNORM).unwrap(),
        0x3231564e
    );
    assert_eq!(
        fourcc(vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16).unwrap(),
        0x30313050
    );
}

#[cfg(test)]
mod tests;
