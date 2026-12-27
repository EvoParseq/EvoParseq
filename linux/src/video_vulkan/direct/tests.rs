//! Isolated Wayland peer. Exercise the real bindings on a private socket.
//! No GPU, external display, file contents or real DMA-BUFs are required.
use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::atomic::{AtomicBool, Ordering},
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
                assert_eq!(planes, 2);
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
    for (ten, accept) in [(true, true), (false, true), (false, false)] {
        let (client, server) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || serve(server, fourcc(ten), accept));
        let display = Connection::from_socket(client).unwrap();
        let mut pool = Pool::negotiate(
            &display,
            ten,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
            Default::default(),
            |mods| {
                if let Some(first) = mods.first_mut() {
                    *first = vk::DrmFormatModifierPropertiesEXT::default()
                        .drm_format_modifier(MOD)
                        .drm_format_modifier_plane_count(2);
                }
                1
            },
            |info, props| {
                assert!(info.tiling == vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT);
                assert!(info.usage == vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR);
                assert!(!info.p_next.is_null());
                props.external_memory_properties.external_memory_features =
                    vk::ExternalMemoryFeatureFlags::EXPORTABLE;
                true
            },
        )
        .unwrap();
        assert_eq!(pool.modifier, MOD);
        assert_eq!(pool.state.modifiers, [(fourcc(ten), MOD)]);
        assert!(pool.ready().is_err());
        let candidate = |m, n| {
            vk::DrmFormatModifierPropertiesEXT::default()
                .drm_format_modifier(m)
                .drm_format_modifier_plane_count(n)
        };
        let options = [candidate(0, 2), candidate(MOD, 1), candidate(MOD, 2)];
        assert!(pool.choose(&options, |_| false).is_err());
        pool.choose(&options, |m| m == MOD).unwrap();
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
        pool.import(&fd, layouts, (1920, 1080)).unwrap();
        assert_eq!(pool.ready().is_ok(), accept);
        if accept {
            let blocked = AtomicBool::new(false);
            pool.select(&blocked).unwrap();
            assert!(pool.take().is_some());
            assert!(pool.take().is_none());
            assert!(pool.select(&blocked).is_err());
            assert!(blocked.load(Ordering::Relaxed));
            pool.queue.roundtrip(&mut pool.state).unwrap();
            assert!(!pool.state.busy[0]);
            assert!(pool.take().is_some());
        }
        peer.join().unwrap();
    }
}
