//! Exercise actual client requests against an isolated Wayland socket.
use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};
use wayland_client::protocol::{wl_compositor, wl_surface};
delegate_noop!(Caps:ignore wl_compositor::WlCompositor);
delegate_noop!(Caps:ignore wl_surface::WlSurface);

fn emit(peer: &mut UnixStream, id: u32, opcode: u32, data: &[u32]) {
    let header = [id, ((8 + 4 * data.len()) as u32) << 16 | opcode];
    for word in header.iter().chain(data) {
        peer.write_all(&word.to_ne_bytes()).unwrap();
    }
}

fn advertise(peer: &mut UnixStream, id: u32, global: u32, name: &str) {
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    let mut words = vec![global, bytes.len() as u32];
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    words.extend(
        bytes
            .chunks_exact(4)
            .map(|w| u32::from_ne_bytes(w.try_into().unwrap())),
    );
    words.push(1);
    emit(peer, id, 0, &words);
}

fn serve(mut peer: UnixStream, accept: bool) {
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut registry = 0;
    let mut compositor = 0;
    let mut target = 0;
    let mut manager = 0;
    let mut representation = 0;
    let mut creator = 0;
    let mut image = 0;
    let mut color = 0;
    let mut yuv = 0;
    let mut assigned = [false; 2];
    loop {
        let mut header = [0; 8];
        peer.read_exact(&mut header).unwrap();
        let id = u32::from_ne_bytes(header[..4].try_into().unwrap());
        let meta = u32::from_ne_bytes(header[4..].try_into().unwrap());
        let mut args = vec![0u8; (meta >> 16) as usize - 8];
        peer.read_exact(&mut args).unwrap();
        let a: Vec<u32> = args
            .chunks_exact(4)
            .map(|w| u32::from_ne_bytes(w.try_into().unwrap()))
            .collect();
        match (id, meta & 65535) {
            (1, 1) => {
                registry = a[0];
                advertise(&mut peer, registry, 1, "wl_compositor");
                advertise(&mut peer, registry, 2, "wp_color_manager_v1");
                advertise(&mut peer, registry, 3, "wp_color_representation_manager_v1");
            }
            (1, 0) => {
                emit(&mut peer, a[0], 0, &[0]);
                emit(&mut peer, 1, 1, &[a[0]]);
            }
            (r, 0) if r == registry => {
                let object = *a.last().unwrap();
                match a[0] {
                    1 => compositor = object,
                    2 => {
                        manager = object;
                        for (op, value) in [
                            cm::RenderIntent::Perceptual as u32,
                            cm::Feature::Parametric as u32,
                            cm::TransferFunction::St2084Pq as u32,
                            cm::Primaries::Bt2020 as u32,
                        ]
                        .into_iter()
                        .enumerate()
                        {
                            emit(&mut peer, object, op as u32, &[value]);
                        }
                        emit(&mut peer, object, 4, &[]);
                    }
                    3 => {
                        representation = object;
                        emit(
                            &mut peer,
                            object,
                            1,
                            &[rs::Coefficients::Bt2020 as u32, rs::Range::Limited as u32],
                        );
                        emit(&mut peer, object, 2, &[]);
                    }
                    _ => panic!(),
                }
            }
            (c, 0) if c == compositor => target = a[0],
            (m, 5) if m == manager => creator = a[0],
            (c, 1) if c == creator => assert_eq!(a, [cm::TransferFunction::St2084Pq as u32]),
            (c, 3) if c == creator => assert_eq!(a, [cm::Primaries::Bt2020 as u32]),
            (c, 0) if c == creator => {
                image = a[0];
                if accept {
                    emit(&mut peer, image, 1, &[42]);
                } else {
                    emit(&mut peer, image, 0, &[1, 1, 0]);
                }
            }
            (m, 2) if m == manager => {
                assert_eq!(a[1], target);
                color = a[0];
            }
            (m, 1) if m == representation => {
                assert_eq!(a[1], target);
                yuv = a[0];
            }
            (c, 1) if c == color => {
                assert_eq!(a, [image, cm::RenderIntent::Perceptual as u32]);
                assigned[0] = true;
            }
            (y, 2) if y == yuv => {
                assert_eq!(
                    a,
                    [rs::Coefficients::Bt2020 as u32, rs::Range::Limited as u32]
                );
                assigned[1] = true;
            }
            (m, 0) if m == manager => {
                assert_eq!(assigned, [accept; 2]);
                if !accept {
                    return;
                }
            }
            (c, 0) if c == color => {
                assert_eq!(assigned, [true; 2]);
                return;
            }
            (i, 0) if i == image || i == representation || i == yuv => {}
            other => panic!("unexpected request {other:?}"),
        }
    }
}

#[test]
fn pq_description_is_assigned_only_after_ready() {
    for accept in [true, false] {
        let (client, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || serve(server, accept));
        // Keep the socket open for the peer's trailing wl_display.delete_id.
        let connection = Connection::from_socket(client).unwrap();
        let (configured, flushed) = {
            let (globals, queue) = registry_queue_init::<Caps>(&connection).unwrap();
            let compositor: wl_compositor::WlCompositor =
                globals.bind(&queue.handle(), 1..=1, ()).unwrap();
            let surface = compositor.create_surface(&queue.handle(), ());
            let result = configure_surface(&connection, &surface);
            let configured = result.is_ok();
            drop(result);
            (configured, connection.flush())
        };
        worker.join().unwrap();
        flushed.unwrap();
        assert_eq!(configured, accept);
    }
}
