//! Decode-queue synchronization. No additional submissions or image storage.
use ash::vk::{self, AccessFlags2 as Access, PipelineStageFlags2 as Stage};
use lowlat_decode::h264::dpb::MAX_FRAMES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Api {
    Legacy,
    Core,
    Khr,
}

impl Api {
    pub fn select(instance: u32, physical: u32, extension: bool) -> Self {
        if instance.min(physical) >= vk::API_VERSION_1_3 {
            Self::Core
        } else if extension {
            Self::Khr
        } else {
            Self::Legacy
        }
    }
    pub fn enable(self, supported: bool, names: &mut Vec<&'static std::ffi::CStr>) -> Self {
        if !supported {
            return Self::Legacy;
        }
        let name = ash::khr::synchronization2::NAME;
        if self == Self::Khr && !names.contains(&name) {
            names.push(name);
        }
        self
    }
}

pub(super) enum Path {
    Legacy,
    Core,
    Khr(ash::khr::synchronization2::Device),
}

pub(super) struct Dependency {
    pub graphics: vk::Semaphore,
    pub ready: u64,
    pub decode: vk::Semaphore,
    pub next: u64,
}

const VIDEO: Stage = Stage::VIDEO_DECODE_KHR;
const READ: Access = Access::VIDEO_DECODE_READ_KHR;
const WRITE: Access = Access::VIDEO_DECODE_WRITE_KHR;

fn scope(b: &vk::ImageMemoryBarrier<'_>) -> vk::ImageMemoryBarrier2<'static> {
    let dpb = vk::ImageLayout::VIDEO_DECODE_DPB_KHR;
    let dst = vk::ImageLayout::VIDEO_DECODE_DST_KHR;
    let mut image = vk::ImageMemoryBarrier2::default()
        .image(b.image)
        .subresource_range(b.subresource_range)
        .old_layout(b.old_layout)
        .new_layout(b.new_layout)
        .src_queue_family_index(b.src_queue_family_index)
        .dst_queue_family_index(b.dst_queue_family_index);
    if b.new_layout == dpb || b.new_layout == dst {
        // Chain the graphics timeline wait into the layout transition.
        // Foreign images are acquired only after compositor release.
        image = image.src_stage_mask(VIDEO);
        if b.old_layout != vk::ImageLayout::UNDEFINED
            && b.src_queue_family_index != vk::QUEUE_FAMILY_FOREIGN_EXT
        {
            image = image.src_access_mask(READ | WRITE);
        }
        image
            .dst_stage_mask(VIDEO)
            .dst_access_mask(if b.new_layout == dpb {
                READ | WRITE
            } else {
                WRITE
            })
    } else {
        // The timeline signal covers the release transition; the graphics
        // queue waits before sampling. Never use graphics stages on a video queue.
        image
            .src_stage_mask(VIDEO)
            .src_access_mask(if b.old_layout == dpb {
                READ | WRITE
            } else {
                WRITE
            })
    }
}

impl Path {
    pub fn new(api: Api, instance: &ash::Instance, raw: &ash::Device) -> Self {
        match api {
            Api::Core => Self::Core,
            Api::Khr => Self::Khr(ash::khr::synchronization2::Device::new(instance, raw)),
            Api::Legacy => Self::Legacy,
        }
    }

    pub fn enabled(&self) -> bool {
        !matches!(self, Self::Legacy)
    }
    pub fn graphics_stage(&self) -> vk::PipelineStageFlags {
        if self.enabled() {
            vk::PipelineStageFlags::FRAGMENT_SHADER
        } else {
            vk::PipelineStageFlags::ALL_COMMANDS
        }
    }
    pub unsafe fn barrier(
        &self,
        raw: &ash::Device,
        cmd: vk::CommandBuffer,
        images: &[vk::ImageMemoryBarrier<'_>],
    ) {
        if !self.enabled() {
            unsafe {
                raw.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    images,
                )
            };
            return;
        }
        let mut storage = [vk::ImageMemoryBarrier2::default(); MAX_FRAMES + 2];
        for images in images.chunks(storage.len()) {
            let barriers = &mut storage[..images.len()];
            for (out, b) in barriers.iter_mut().zip(images) {
                *out = scope(b);
            }
            let info = vk::DependencyInfo::default().image_memory_barriers(barriers);
            unsafe {
                match self {
                    Self::Core => raw.cmd_pipeline_barrier2(cmd, &info),
                    Self::Khr(ext) => ext.cmd_pipeline_barrier2(cmd, &info),
                    Self::Legacy => unreachable!(),
                }
            }
        }
    }
    pub unsafe fn submit(
        &self,
        raw: &ash::Device,
        queue: vk::Queue,
        cmd: vk::CommandBuffer,
        fence: vk::Fence,
        dep: Option<&Dependency>,
    ) -> Result<(), vk::Result> {
        if !self.enabled() {
            let commands = [cmd];
            let mut submit = vk::SubmitInfo::default().command_buffers(&commands);
            let mut timeline = vk::TimelineSemaphoreSubmitInfo::default();
            if let Some(d) = dep {
                timeline = timeline
                    .wait_semaphore_values(std::slice::from_ref(&d.ready))
                    .signal_semaphore_values(std::slice::from_ref(&d.next));
                submit = submit
                    .wait_semaphores(std::slice::from_ref(&d.graphics))
                    .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                    .signal_semaphores(std::slice::from_ref(&d.decode))
                    .push_next(&mut timeline);
            }
            return unsafe { raw.queue_submit(queue, &[submit], fence) };
        }
        let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
        let mut submit = vk::SubmitInfo2::default().command_buffer_infos(&commands);
        let (wait, signal);
        if let Some(d) = dep {
            if d.ready != 0 {
                wait = [vk::SemaphoreSubmitInfo::default()
                    .semaphore(d.graphics)
                    .value(d.ready)
                    .stage_mask(VIDEO)];
                submit = submit.wait_semaphore_infos(&wait);
            }
            // Keep the signal after all output layout transitions and timestamp writes.
            signal = [vk::SemaphoreSubmitInfo::default()
                .semaphore(d.decode)
                .value(d.next)
                .stage_mask(Stage::ALL_COMMANDS)];
            submit = submit.signal_semaphore_infos(&signal);
        }
        unsafe {
            match self {
                Self::Core => raw.queue_submit2(queue, &[submit], fence),
                Self::Khr(ext) => ext.queue_submit2(queue, &[submit], fence),
                Self::Legacy => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::c_void,
        sync::atomic::{AtomicU32, Ordering},
    };
    use vk::Handle as _;

    #[test]
    fn negotiate_only_supported_commands() {
        let mut names = vec![];
        let v = vk::API_VERSION_1_3;
        let old = vk::API_VERSION_1_2;
        assert!(Api::select(old, v, false).enable(true, &mut names) == Api::Legacy);
        assert!(Api::select(v, v, true).enable(false, &mut names) == Api::Legacy);
        assert!(Api::select(v, v, false).enable(true, &mut names) == Api::Core);
        assert!(Api::select(v, old, true).enable(false, &mut names) == Api::Legacy);
        assert!(names.is_empty());
        for _ in 0..2 {
            assert!(Api::select(v, old, true).enable(true, &mut names) == Api::Khr);
        }
        assert_eq!(names, [ash::khr::synchronization2::NAME]);
    }
    #[test]
    fn preserves_layers_and_ownership_for_dpb_output_and_foreign_images() {
        use vk::ImageLayout as L;
        for layout in [L::VIDEO_DECODE_DPB_KHR, L::VIDEO_DECODE_DST_KHR] {
            for old in [
                L::UNDEFINED,
                L::GENERAL,
                L::SHADER_READ_ONLY_OPTIMAL,
                layout,
            ] {
                let foreign = old == L::GENERAL;
                let src = if foreign {
                    vk::QUEUE_FAMILY_FOREIGN_EXT
                } else {
                    vk::QUEUE_FAMILY_IGNORED
                };
                let dst = if foreign { 2 } else { vk::QUEUE_FAMILY_IGNORED };
                let b = vk::ImageMemoryBarrier::default()
                    .old_layout(old)
                    .new_layout(layout)
                    .src_queue_family_index(src)
                    .dst_queue_family_index(dst)
                    .image(vk::Image::from_raw(7))
                    .subresource_range(vk::ImageSubresourceRange::default().base_array_layer(3));
                let a = scope(&b);
                assert!(a.image == b.image && a.subresource_range.base_array_layer == 3);
                assert!(a.old_layout == old && a.new_layout == layout);
                assert_eq!(
                    (a.src_queue_family_index, a.dst_queue_family_index),
                    (src, dst)
                );
                assert!(a.dst_stage_mask == VIDEO && a.dst_access_mask.contains(WRITE));
                assert_eq!(
                    a.dst_access_mask.contains(READ),
                    layout == L::VIDEO_DECODE_DPB_KHR
                );
                assert!(a.src_stage_mask == VIDEO);
                assert_eq!(a.src_access_mask.is_empty(), foreign || old == L::UNDEFINED);
                let release = scope(
                    &b.old_layout(layout)
                        .new_layout(if foreign {
                            L::GENERAL
                        } else {
                            L::SHADER_READ_ONLY_OPTIMAL
                        })
                        .src_queue_family_index(dst)
                        .dst_queue_family_index(src),
                );
                assert!(release.src_stage_mask == VIDEO && release.dst_stage_mask.is_empty());
                assert!(
                    release.src_access_mask == a.dst_access_mask
                        && release.dst_access_mask.is_empty()
                );
                assert_eq!(
                    (
                        release.src_queue_family_index,
                        release.dst_queue_family_index
                    ),
                    (dst, src)
                );
            }
        }
    }

    static CALLS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "system" fn barrier(_: vk::CommandBuffer, info: *const vk::DependencyInfo<'_>) {
        CALLS.fetch_add(
            unsafe { (*info).image_memory_barrier_count },
            Ordering::Relaxed,
        );
    }
    unsafe extern "system" fn submit(
        _: vk::Queue,
        count: u32,
        info: *const vk::SubmitInfo2<'_>,
        _: vk::Fence,
    ) -> vk::Result {
        let s = unsafe { &*info };
        if count != 1 || s.command_buffer_info_count != 1 {
            return vk::Result::ERROR_UNKNOWN;
        }
        if s.signal_semaphore_info_count == 0 && s.wait_semaphore_info_count == 0 {
            return vk::Result::SUCCESS;
        }
        let signal = unsafe { &*s.p_signal_semaphore_infos };
        if signal.semaphore.as_raw() != 3 || signal.stage_mask != Stage::ALL_COMMANDS {
            return vk::Result::ERROR_UNKNOWN;
        }
        if signal.value == 1 && s.wait_semaphore_info_count == 0 {
            return vk::Result::SUCCESS;
        }
        if s.wait_semaphore_info_count == 1 {
            let wait = unsafe { &*s.p_wait_semaphore_infos };
            if wait.semaphore.as_raw() == 2
                && wait.stage_mask == VIDEO
                && wait.value == 7
                && signal.value == 8
            {
                return vk::Result::SUCCESS;
            }
        }
        vk::Result::ERROR_DEVICE_LOST
    }
    unsafe extern "system" fn legacy(
        _: vk::Queue,
        _: u32,
        info: *const vk::SubmitInfo<'_>,
        _: vk::Fence,
    ) -> vk::Result {
        let s = unsafe { &*info };
        if s.wait_semaphore_count == 1 && s.signal_semaphore_count == 1 && !s.p_next.is_null() {
            vk::Result::SUCCESS
        } else {
            vk::Result::ERROR_UNKNOWN
        }
    }
    unsafe extern "system" fn legacy_barrier(
        _: vk::CommandBuffer,
        _: vk::PipelineStageFlags,
        _: vk::PipelineStageFlags,
        _: vk::DependencyFlags,
        _: u32,
        _: *const vk::MemoryBarrier<'_>,
        _: u32,
        _: *const vk::BufferMemoryBarrier<'_>,
        count: u32,
        _: *const vk::ImageMemoryBarrier<'_>,
    ) {
        CALLS.fetch_add(count, Ordering::Relaxed);
    }
    #[test]
    fn dispatch_preserves_dependencies_and_propagates_submit_errors() {
        let instance =
            unsafe { ash::Instance::load_with(|_| std::ptr::null(), vk::Instance::null()) };
        let raw = unsafe {
            ash::Device::load_with(
                |name| match name.to_bytes() {
                    b"vkCmdPipelineBarrier2" => {
                        barrier as vk::PFN_vkCmdPipelineBarrier2 as *const () as *const c_void
                    }
                    b"vkQueueSubmit2" => {
                        submit as vk::PFN_vkQueueSubmit2 as *const () as *const c_void
                    }
                    b"vkQueueSubmit" => {
                        legacy as vk::PFN_vkQueueSubmit as *const () as *const c_void
                    }
                    b"vkCmdPipelineBarrier" => {
                        legacy_barrier as vk::PFN_vkCmdPipelineBarrier as *const () as *const c_void
                    }
                    _ => std::ptr::null(),
                },
                vk::Device::null(),
            )
        };
        let cmd = vk::CommandBuffer::null();
        let d = Dependency {
            graphics: vk::Semaphore::from_raw(2),
            ready: 7,
            decode: vk::Semaphore::from_raw(3),
            next: 8,
        };
        for api in [Api::Legacy, Api::Core] {
            let path = Path::new(api, &instance, &raw);
            assert!(
                path.graphics_stage()
                    == if api == Api::Core {
                        vk::PipelineStageFlags::FRAGMENT_SHADER
                    } else {
                        vk::PipelineStageFlags::ALL_COMMANDS
                    }
            );
            unsafe { path.barrier(&raw, cmd, &[vk::ImageMemoryBarrier::default()]) };
            let send = |dep: Option<&Dependency>| unsafe {
                path.submit(&raw, vk::Queue::null(), cmd, vk::Fence::null(), dep)
            };
            assert!(send(Some(&d)).is_ok());
            if path.enabled() {
                unsafe {
                    path.barrier(
                        &raw,
                        cmd,
                        &[vk::ImageMemoryBarrier::default(); MAX_FRAMES + 3],
                    );
                }
                assert!(send(None).is_ok());
                let initial = Dependency {
                    ready: 0,
                    next: 1,
                    ..d
                };
                assert!(send(Some(&initial)).is_ok());
                let bad = Dependency { ready: 4, ..d };
                assert!(matches!(
                    send(Some(&bad)),
                    Err(vk::Result::ERROR_DEVICE_LOST)
                ));
            }
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), (MAX_FRAMES + 5) as u32);
    }
}
