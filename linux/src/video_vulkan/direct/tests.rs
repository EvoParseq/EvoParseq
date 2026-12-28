//! Isolated Wayland peer. Exercise the real bindings on a private socket.
//! No GPU, external display, file contents or real DMA-BUFs are required.
use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

const MOD: u64 = 0x100000002;

fn send(socket: &mut UnixStream, id: u32, opcode: u32, data: &[u32]) {
    let size = (8 + data.len() * 4) as u32;
    let bytes = [id, (size << 16) | opcode]
        .into_iter()
        .chain(data.iter().copied())
        .flat_map(u32::to_ne_bytes)
        .collect::<Vec<_>>();
    socket.write_all(&bytes).unwrap();
}

fn serve(mut socket: UnixStream, format: u32, accept: bool) {
    socket
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut registry = 0;
    let mut manager = 0;
    let mut params = 0;
    let mut planes = 0;
    let mut created = false;
    let mut release = false;
    loop {
        let mut header = [0; 8];
        socket.read_exact(&mut header).unwrap();
        let id = u32::from_ne_bytes(header[..4].try_into().unwrap());
        let meta = u32::from_ne_bytes(header[4..].try_into().unwrap());
        let opcode = meta & 65535;
        let mut body = vec![0; (meta >> 16) as usize - 8];
        socket.read_exact(&mut body).unwrap();
        let args = body
            .chunks_exact(4)
            .map(|w| u32::from_ne_bytes(w.try_into().unwrap()))
            .collect::<Vec<_>>();
        match (id, opcode) {
            (1, 1) => {
                registry = args[0];
                let name = b"zwp_linux_dmabuf_v1\0";
                let mut words = vec![7, name.len() as u32];
                words.extend(
                    name.chunks_exact(4)
                        .map(|w| u32::from_ne_bytes(w.try_into().unwrap())),
                );
                words.push(3);
                send(&mut socket, registry, 0, &words);
            }
            (1, 0) => {
                if release {
                    send(&mut socket, 0xff000000, 0, &[]);
                    release = false;
                } else if created && accept {
                    release = true;
                }
                send(&mut socket, args[0], 0, &[0]);
                send(&mut socket, 1, 1, &[args[0]]);
                if created && (!accept || !release) {
                    return;
                }
            }
            (r, 0) if r == registry => {
                assert_eq!(args[0], 7);
                manager = *args.last().unwrap();
                send(&mut socket, manager, 1, &[format, 1, 2]);
            }
            (m, 1) if m == manager => params = args[0],
            (p, 1) if p == params => {
                assert_eq!(args, [planes, planes * 2048 * 1088, 2048, 1, 2]);
                planes += 1;
            }
            (p, 2) if p == params => {
                assert_eq!(planes, plane_count(format));
                assert_eq!(args, [1920, 1080, format, 0]);
                if accept {
                    send(&mut socket, params, 0, &[0xff000000]);
                } else {
                    send(&mut socket, params, 1, &[]);
                }
                created = true;
            }
            (p, 0) if p == params => {}
            _ => panic!("unexpected request {id} {opcode}"),
        }
    }
}

#[test]
fn import_release_and_rejection() {
    for (pixel, accept) in [
        (vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16, true),
        (vk::Format::G8_B8R8_2PLANE_420_UNORM, true),
        (vk::Format::G8_B8R8_2PLANE_420_UNORM, false),
        (vk::Format::G8_B8_R8_3PLANE_444_UNORM, true),
    ] {
        let format = fourcc(pixel).unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || serve(server, format, accept));
        let display = Connection::from_socket(client).unwrap();
        let (instance, device) = fixture();

        let mut pool = Pool::new(
            &display,
            &instance,
            vk::PhysicalDevice::null(),
            Default::default(),
            pixel,
            vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
        )
        .unwrap();
        assert_eq!(pool.modifier, MOD);
        assert_eq!(pool.state.modifiers, [(format, MOD)]);
        assert!(pool.ready().is_err());
        let candidate = |m, n| {
            vk::DrmFormatModifierPropertiesEXT::default()
                .drm_format_modifier(m)
                .drm_format_modifier_plane_count(n)
        };
        let options = [
            candidate(0, 2),
            candidate(MOD, 1),
            candidate(MOD, plane_count(format)),
        ];
        assert!(pool.choose(&options, |_| false).is_err());
        pool.choose(&options, |m| m == MOD).unwrap();
        let info = pool.modifiers(
            &options,
            vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
            Some(MOD),
        );
        assert_eq!(info["gpu_count"], 3);
        assert_eq!(info["wayland_count"], 1);
        assert_eq!(info["gpu"][0]["wayland_match"], false);
        assert_eq!(info["gpu"][1]["planes"], 1);
        assert_eq!(info["selected"], info["wayland"][0]);
        for (candidates, stage) in [
            (&options[..1], "no_common_modifier"),
            (&options[..2], "modifier_plane_count"),
            (&options[..], "modifier_not_exportable"),
        ] {
            let error = pool.choose(candidates, |_| false).unwrap_err();
            assert_eq!(failure(&error)["stage"], stage);
        }
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let layouts = [0, 2048 * 1088].map(|offset| {
            vk::SubresourceLayout::default()
                .offset(offset)
                .row_pitch(2048)
        });
        assert!(pool.import(&fd, layouts, (0, 1)).is_err());
        assert!(pool.import(&fd, layouts, (u32::MAX, 1)).is_err());
        for invalid in [
            layouts[0].row_pitch(0),
            layouts[0].row_pitch(u64::MAX),
            layouts[1].offset(u64::MAX),
        ] {
            assert!(
                pool.import(&fd, [layouts[0], invalid], (1920, 1080))
                    .is_err()
            );
        }
        assert!(pool.state.buffers.is_empty());
        use ash::vk::Handle;
        let image = vk::Image::from_raw(1);
        assert!(
            pool.register(
                &instance,
                &device,
                image,
                vk::DeviceMemory::null(),
                (1920, 1080)
            )
            .is_err()
        );
        assert!(pool.state.buffers.is_empty());
        pool.register(
            &instance,
            &device,
            image,
            vk::DeviceMemory::from_raw(7),
            (1920, 1080),
        )
        .unwrap();
        assert_eq!(pool.ready().is_ok(), accept);
        let mut timing = crate::video_output::Timing::default();
        assert!(!pool.presented);
        if accept {
            pool.select().unwrap();
            assert!(pool.present(&mut timing, |_| Ok(())).unwrap());
            assert!(pool.presented);
            assert!(!pool.present(&mut timing, |_| panic!()).unwrap());
            assert!(
                pool.select()
                    .unwrap_err()
                    .is::<super::super::RejectedPicture>()
            );
            pool.queue.roundtrip(&mut pool.state).unwrap();
            assert!(!pool.state.busy[0]);
            pool.select().unwrap();
            assert!(
                pool.present(&mut timing, |_| anyhow::bail!("commit failed"))
                    .is_err()
            );
            assert!(pool.state.busy[0]);
            assert!(!pool.present(&mut timing, |_| panic!()).unwrap());
            assert_eq!(timing.count, 1);
        } else {
            assert!(pool.present(&mut timing, |_| panic!()).is_err());
            assert_eq!(timing.count, 0);
        }
        peer.join().unwrap();
    }
}

// Isolated ash dispatch table. None of these synthetic handles can reach a GPU.
// Each callback has the Vulkan ABI and returns an error instead of unwinding.
fn fixture() -> (ash::Instance, ash::Device) {
    use std::ffi::{CStr, c_char, c_void};
    use std::os::fd::IntoRawFd;
    unsafe extern "system" fn formats(
        _: vk::PhysicalDevice,
        format: vk::Format,
        out: *mut vk::FormatProperties2<'_>,
    ) {
        // SAFETY: Pool supplies the writable Vulkan output chain, with array
        // storage only on the second enumeration call.
        unsafe {
            let Some(list) = (*out)
                .p_next
                .cast::<vk::DrmFormatModifierPropertiesListEXT<'_>>()
                .as_mut()
            else {
                return;
            };
            if list.s_type != vk::StructureType::DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT {
                return;
            }
            if list.drm_format_modifier_count > 0
                && !list.p_drm_format_modifier_properties.is_null()
            {
                list.p_drm_format_modifier_properties.write(
                    vk::DrmFormatModifierPropertiesEXT::default()
                        .drm_format_modifier(MOD)
                        .drm_format_modifier_plane_count(
                            if format == vk::Format::G8_B8_R8_3PLANE_444_UNORM {
                                3
                            } else {
                                2
                            },
                        ),
                );
            }
            list.drm_format_modifier_count = 1;
        }
    }
    unsafe extern "system" fn properties(
        _: vk::PhysicalDevice,
        info: *const vk::PhysicalDeviceImageFormatInfo2<'_>,
        out: *mut vk::ImageFormatProperties2<'_>,
    ) -> vk::Result {
        // SAFETY: the query provides these structures for the duration of this call.
        unsafe {
            let i = &*info;
            if i.tiling != vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
                || i.usage != vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                || i.p_next.is_null()
            {
                return vk::Result::ERROR_FORMAT_NOT_SUPPORTED;
            }
            let Some(props) = (*out)
                .p_next
                .cast::<vk::ExternalImageFormatProperties<'_>>()
                .as_mut()
            else {
                return vk::Result::ERROR_FORMAT_NOT_SUPPORTED;
            };
            props.external_memory_properties.external_memory_features =
                vk::ExternalMemoryFeatureFlags::EXPORTABLE;
        }
        vk::Result::SUCCESS
    }
    unsafe extern "system" fn export(
        _: vk::Device,
        info: *const vk::MemoryGetFdInfoKHR<'_>,
        out: *mut i32,
    ) -> vk::Result {
        // SAFETY: ash provides a valid info and writable fd. Transfer ownership exactly once.
        unsafe {
            if (*info).memory == vk::DeviceMemory::null() || (*info).handle_type != HANDLE {
                return vk::Result::ERROR_INVALID_EXTERNAL_HANDLE;
            }
            let Ok(file) = std::fs::File::open("/dev/null") else {
                return vk::Result::ERROR_OUT_OF_HOST_MEMORY;
            };
            out.write(file.into_raw_fd());
        }
        vk::Result::SUCCESS
    }
    unsafe extern "system" fn layout(
        _: vk::Device,
        _: vk::Image,
        plane: *const vk::ImageSubresource,
        out: *mut vk::SubresourceLayout,
    ) {
        // SAFETY: ash passes a populated subresource and writable layout.
        unsafe {
            let aspect = (*plane).aspect_mask;
            let offset = if aspect == vk::ImageAspectFlags::MEMORY_PLANE_0_EXT {
                0
            } else if aspect == vk::ImageAspectFlags::MEMORY_PLANE_1_EXT {
                2048 * 1088
            } else if aspect == vk::ImageAspectFlags::MEMORY_PLANE_2_EXT {
                2 * 2048 * 1088
            } else {
                u64::MAX
            };
            out.write(
                vk::SubresourceLayout::default()
                    .offset(offset)
                    .row_pitch(2048),
            );
        }
    }
    unsafe extern "system" fn proc_addr(
        _: vk::Device,
        name: *const c_char,
    ) -> vk::PFN_vkVoidFunction {
        // SAFETY: ash requests a NUL-terminated symbol, mapped to its exact typed ABI.
        if unsafe { CStr::from_ptr(name) } == c"vkGetMemoryFdKHR" {
            Some(unsafe {
                std::mem::transmute::<vk::PFN_vkGetMemoryFdKHR, unsafe extern "system" fn()>(export)
            })
        } else {
            None
        }
    }
    // SAFETY: dispatch only the named calls through matching typed functions.
    unsafe {
        let instance = ash::Instance::load_with(
            |name| match name.to_bytes() {
                b"vkGetDeviceProcAddr" => proc_addr as vk::PFN_vkGetDeviceProcAddr as *const c_void,
                b"vkGetPhysicalDeviceFormatProperties2" => {
                    formats as vk::PFN_vkGetPhysicalDeviceFormatProperties2 as *const c_void
                }
                b"vkGetPhysicalDeviceImageFormatProperties2" => {
                    properties as vk::PFN_vkGetPhysicalDeviceImageFormatProperties2 as *const c_void
                }
                _ => std::ptr::null(),
            },
            vk::Instance::null(),
        );
        let device = ash::Device::load_with(
            |name| {
                if name == c"vkGetImageSubresourceLayout" {
                    layout as vk::PFN_vkGetImageSubresourceLayout as *const c_void
                } else {
                    std::ptr::null()
                }
            },
            vk::Device::null(),
        );
        (instance, device)
    }
}
