//! Native input for the selected Windows desktop. Wire keys are Set 1 scan codes
//! with bit 7 representing the E0 prefix, independent of the keyboard layout.
use crate::device_io::Device;
use anyhow::{ensure, Result};
use rubylight_vgamepad_proto::protocol::{
    self as hid, VhidKeyboardSubmitRequest as K, VhidMouseSubmitRequest as M, VhidSimpleRequest,
};
use std::rc::Rc;

pub(super) trait Keyboard {
    fn key(&mut self, key: usize, down: bool) -> Result<()>;
}
#[derive(Clone, Copy, Debug)]
pub(super) enum MouseButton {
    Left,
    Right,
    Middle,
}
impl MouseButton {
    pub(super) const ALL: [Self; 3] = [Self::Left, Self::Right, Self::Middle];
}
pub(super) trait Mouse {
    fn move_physical(&mut self, x: i32, y: i32) -> Result<()>;
    fn move_abs(&mut self, x: u16, y: u16) -> Result<()>;
    fn move_rel(&mut self, x: i32, y: i32) -> Result<()>;
    fn button(&mut self, b: MouseButton, down: bool) -> Result<()>;
    fn wheel(&mut self, steps: i32) -> Result<()>;
}
pub(super) struct Native {
    device: Device,
}
struct Endpoint(Rc<Native>);
impl Native {
    pub fn open() -> Result<(Box<dyn Keyboard>, Box<dyn Mouse>)> {
        let dev = Device::open(hid::DEVICE_INTERFACE_GUID)?;
        let reply = dev.call::<{ hid::QueryInfoResponse::WIRE_SIZE }>(
            hid::IOCTL_QUERY_INFO,
            &hid::QueryInfoRequest::new().to_bytes(),
        )?;
        let info = hid::QueryInfoResponse::from_bytes(&reply)
            .ok_or_else(|| anyhow::anyhow!("invalid VHID reply"))?;
        let mask = hid::feature_mask::VIRTUAL_KEYBOARD | hid::feature_mask::VIRTUAL_MOUSE;
        ensure!(
            (info.minimum_protocol_version..=info.maximum_protocol_version)
                .contains(&hid::PROTOCOL_VERSION)
                && info.available_features & mask == mask,
            "incompatible Rubylight HID driver"
        );
        let open = VhidSimpleRequest::new().to_bytes();
        dev.send(hid::IOCTL_VHID_OPEN_KEYBOARD, &open)?;
        if let Err(err) = dev.send(hid::IOCTL_VHID_OPEN_MOUSE, &open) {
            let _ = dev.send(hid::IOCTL_VHID_CLOSE_KEYBOARD, &open);
            return Err(err);
        }
        let shared = Rc::new(Self { device: dev });
        Ok((
            Box::new(Endpoint(shared.clone())),
            Box::new(Endpoint(shared)),
        ))
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        let dev = &self.device;
        let close = VhidSimpleRequest::new().to_bytes();
        let _ = dev.send(
            hid::IOCTL_VHID_SUBMIT_KEYBOARD,
            &K::release_all().to_bytes(),
        );
        let _ = dev.send(hid::IOCTL_VHID_SUBMIT_MOUSE, &M::release_all().to_bytes());
        let _ = dev.send(hid::IOCTL_VHID_CLOSE_MOUSE, &close);
        let _ = dev.send(hid::IOCTL_VHID_CLOSE_KEYBOARD, &close);
    }
}
// Set 1 make codes -> USB HID keyboard page 0x07, E0 keys use bit 7.
fn key_packet(code: usize, down: bool) -> Option<K> {
    let usage = match code {
        1 => 41,
        2..=11 => code as u8 + 28,
        12 => 45,
        13 => 46,
        14 => 42,
        15 => 43,
        16..=25 => [20, 26, 8, 21, 23, 28, 24, 12, 18, 19][code - 16],
        26 => 47,
        27 => 48,
        28 => 40,
        29 => 224,
        30..=38 => [4, 22, 7, 9, 10, 11, 13, 14, 15][code - 30],
        39 => 51,
        40 => 52,
        41 => 53,
        42 => 225,
        43 => 49,
        44..=50 => [29, 27, 6, 25, 5, 17, 16][code - 44],
        51 => 54,
        52 => 55,
        53 => 56,
        54 => 229,
        55 => 85,
        56 => 226,
        57 => 44,
        58 => 57,
        59..=68 => code as u8 - 1,
        69 => 83,
        70 => 71,
        71..=83 => [95, 96, 97, 86, 92, 93, 94, 87, 89, 90, 91, 98, 99][code - 71],
        86 => 100,
        87 => 68,
        88 => 69,
        100..=110 => code as u8 + 4,
        118 => 115,
        0x9c => 88,
        0x9d => 228,
        0xb5 => 84,
        0xb7 => 70,
        0xb8 => 230,
        0xc5 => 72,
        0xc7 => 74,
        0xc8 => 82,
        0xc9 => 75,
        0xcb => 80,
        0xcd => 79,
        0xcf => 77,
        0xd0 => 81,
        0xd1 => 78,
        0xd2 => 73,
        0xd3 => 76,
        0xdb => 227,
        0xdc => 231,
        0xdd => 101,
        0xa0 => return Some(K::consumer(0xe2, down)),
        0xae => return Some(K::consumer(0xea, down)),
        0xb0 => return Some(K::consumer(0xe9, down)),
        0x90 => return Some(K::consumer(0xb6, down)),
        0x99 => return Some(K::consumer(0xb5, down)),
        0xa2 => return Some(K::consumer(0xcd, down)),
        0xa4 => return Some(K::consumer(0xb7, down)),
        _ => return None,
    };
    Some(K::key(usage, down))
}
impl Keyboard for Endpoint {
    fn key(&mut self, key: usize, down: bool) -> Result<()> {
        if let Some(req) = key_packet(key, down) {
            self.0
                .device
                .send(hid::IOCTL_VHID_SUBMIT_KEYBOARD, &req.to_bytes())?
        }
        Ok(())
    }
}
fn absolute(x: u16, y: u16) -> M {
    M::absolute(x >> 1, y >> 1)
}
fn motion(x: i32, y: i32) -> M {
    if (x, y) == (0, 0) {
        M::wake_cursor()
    } else {
        M::relative(x, y)
    }
}
fn wheel(steps: i32) -> M {
    M::scroll((steps.clamp(-32, 32) * 120) as i16, false)
}
impl Endpoint {
    fn submit(&self, req: M) -> Result<()> {
        self.0
            .device
            .send(hid::IOCTL_VHID_SUBMIT_MOUSE, &req.to_bytes())
    }
}
impl Mouse for Endpoint {
    fn move_physical(&mut self, x: i32, y: i32) -> Result<()> {
        // The HID absolute report has no virtual-desktop selector.
        super::in_physical_coordinates(|| {
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetPhysicalCursorPos(x, y)?;
            }
            Ok(())
        })
    }
    fn move_abs(&mut self, x: u16, y: u16) -> Result<()> {
        self.submit(absolute(x, y))
    }
    fn move_rel(&mut self, x: i32, y: i32) -> Result<()> {
        self.submit(motion(x, y))
    }
    fn button(&mut self, b: MouseButton, down: bool) -> Result<()> {
        self.submit(M::button(1 << b as u8, down))
    }
    fn wheel(&mut self, steps: i32) -> Result<()> {
        self.submit(wheel(steps))
    }
}
#[test]
fn packets_preserve_coordinates_edges_and_extended_keys() {
    for index in [0, 128, 256, 257] {
        assert!(key_packet(index, true).is_none());
    }
    for (index, usage) in [
        (1, 41),
        (30, 4),
        (29, 224),
        (157, 228),
        (0xc8, 82),
        (86, 100),
        (88, 69),
    ] {
        for down in [true, false] {
            assert_eq!(key_packet(index, down), Some(K::key(usage, down)));
        }
    }
    for code in 0..256 {
        if let Some(k) = key_packet(code, true) {
            assert_eq!(key_packet(code, false).unwrap().usage, k.usage);
            assert_eq!(K::from_bytes(&k.to_bytes()), Some(k));
        }
    }
    assert_eq!(absolute(0, 65535), M::absolute(0, 32767));
    assert_eq!(absolute(32768, 1), M::absolute(16384, 0));
    assert_eq!(wheel(-1), M::scroll(-120, false));
    assert_eq!(motion(0, 0), M::wake_cursor());
    assert_eq!(motion(-1, 4), M::relative(-1, 4));
}
