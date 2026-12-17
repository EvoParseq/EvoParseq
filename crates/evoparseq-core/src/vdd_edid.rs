//! Session-owned Alluno EDID only. Never persist or log monitor identifiers.
use super::display_mode::target_header;
use windows::{
    core::HSTRING,
    Devices::Display::{DisplayMonitor, DisplayMonitorDescriptorKind},
    Win32::Devices::Display as dc,
};

#[derive(Debug, PartialEq, Eq)]
struct Capabilities {
    pq: bool,
    static_type1: bool,
    bt2020_rgb: bool,
    primaries: bool,
    depth_code: u8,
}

fn checksum(block: &[u8]) -> u8 {
    block.iter().copied().fold(0u8, u8::wrapping_add)
}

// Only accept the two-block ALN descriptor used by Alluno 1.0.1.4.
// Never infer that a missing/invalid descriptor means SDR.
fn inspect(bytes: &[u8]) -> Option<Capabilities> {
    if bytes.len() != 256
        || !bytes.starts_with(&[0, 255, 255, 255, 255, 255, 255, 0, 0x05, 0x8e])
        || bytes[18] != 1
        || !matches!(bytes[19], 3 | 4)
        || bytes[20] & 128 == 0
        || bytes[126] != 1
        || bytes[128..130] != [2, 3]
        || bytes.as_chunks::<128>().0.iter().any(|b| checksum(b) != 0)
    {
        return None;
    }
    let cta = &bytes[128..];
    let end = usize::from(cta[2]);
    if !(4..=127).contains(&end) {
        return None;
    }
    let mut caps = Capabilities {
        pq: false,
        static_type1: false,
        bt2020_rgb: false,
        primaries: bytes[25..35].iter().any(|&v| v != 0),
        depth_code: (bytes[20] >> 4) & 7,
    };
    let mut data = &cta[4..end];
    while let Some((&tag, rest)) = data.split_first() {
        let n = usize::from(tag & 31);
        let block = rest.get(..n)?;
        if tag >> 5 == 7 {
            match block {
                [6, eotf, metadata, ..] => {
                    caps.pq |= eotf & 4 != 0;
                    caps.static_type1 |= metadata & 1 != 0;
                }
                [5, colors, _, ..] => caps.bt2020_rgb |= colors & 128 != 0,
                _ => {}
            }
        }
        data = &rest[n..];
    }
    Some(caps)
}

// Keep all timings, serial, name and CTA metadata from this virtual monitor.
// Supply the virtual RGB BT.2020/D65 space only for the known empty base
// chromaticities. Never invent HDR support for an SDR descriptor.
fn corrected(bytes: &[u8], caps: &Capabilities) -> Option<[u8; 256]> {
    let mut out: [u8; 256] = bytes.try_into().ok()?;
    if caps.primaries
        || !caps.pq
        || !caps.static_type1
        || !caps.bt2020_rgb
        || out[8..12] != [0x05, 0x8e, 0xce, 0xd1]
        || out[19..21] != [3, 128]
    {
        return None;
    }
    out[19] = 4;
    out[20] = 0xb2; // EDID 1.4 digital, 10 bpc, HDMI type A
    out[24] &= !4; // not the sRGB default color space
    for (i, v) in [725u16, 299, 174, 816, 134, 47, 320, 337]
        .into_iter()
        .enumerate()
    {
        out[25 + i / 4] |= ((v & 3) as u8) << (6 - 2 * (i % 4));
        out[27 + i] = (v >> 2) as u8;
    }
    out[127] = checksum(&out[..127]).wrapping_neg();
    Some(out)
}

fn read(target: &alluno_vdd::AddResult) -> anyhow::Result<windows::core::Array<u8>> {
    let _apartment = crate::cursorless_capture::Apartment::open()?;
    let mut name = dc::DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: target_header(
            target,
            dc::DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            std::mem::size_of::<dc::DISPLAYCONFIG_TARGET_DEVICE_NAME>(),
        ),
        ..Default::default()
    };
    // SAFETY: the target packet starts with a correctly sized header.
    let rc = unsafe { dc::DisplayConfigGetDeviceInfo(std::ptr::from_mut(&mut name).cast()) };
    anyhow::ensure!(rc == 0, "monitor interface unavailable");
    let len = name
        .monitorDevicePath
        .iter()
        .position(|&v| v == 0)
        .unwrap_or(0);
    anyhow::ensure!(len != 0, "empty monitor path");
    let id = HSTRING::from_wide(&name.monitorDevicePath[..len]);
    let op = DisplayMonitor::FromInterfaceIdAsync(&id)?;
    // Bound discovery on the capture worker; never wait on a pending operation.
    let start = std::time::Instant::now();
    while op.Status()?.0 == 0 {
        if start.elapsed() >= std::time::Duration::from_millis(100) {
            let _ = op.Cancel();
            anyhow::bail!("monitor query timeout");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(op
        .GetResults()?
        .GetDescriptor(DisplayMonitorDescriptorKind::Edid)?)
}

pub(crate) fn probe(target: &alluno_vdd::AddResult) -> Option<[u8; 256]> {
    let Ok(data) = read(target) else {
        log::warn!(target:crate::diagnostics::TARGET,"vdd_hdr edid=unavailable");
        return None;
    };
    let Some(caps) = inspect(&data) else {
        log::warn!(target:crate::diagnostics::TARGET,"vdd_hdr edid=unrecognized length={}",data.len());
        return None;
    };
    log::info!(target:crate::diagnostics::TARGET,"vdd_hdr edid=valid pq={} static_type1={} bt2020_rgb={} primaries={} depth_code={}",caps.pq,caps.static_type1,caps.bt2020_rgb,caps.primaries,caps.depth_code);
    corrected(&data, &caps)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn seal(data: &mut [u8]) {
        for b in data.as_chunks_mut::<128>().0 {
            b[127] = checksum(&b[..127]).wrapping_neg();
        }
    }
    fn fixture() -> [u8; 256] {
        let mut b = [0; 256];
        b[..12].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0, 5, 142, 206, 209]);
        b[18..21].copy_from_slice(&[1, 3, 128]);
        b[24] = 15;
        b[126..142]
            .copy_from_slice(&[1, 0, 2, 3, 14, 0, 0x41, 16, 0xe3, 5, 224, 1, 0xe3, 6, 15, 1]);
        seal(&mut b);
        b
    }
    #[test]
    fn cta_header_is_independent_of_base_checksum() {
        let mut b = fixture();
        for serial in 0..=u8::MAX {
            b[12] = serial;
            seal(&mut b);
            let caps = inspect(&b).unwrap();
            let updated = corrected(&b, &caps).unwrap();
            assert_eq!(updated[12], serial);
            assert!(inspect(&updated).is_some());
        }
    }
    #[test]
    fn repairs_only_empty_virtual_chromaticities() {
        let src = fixture();
        let caps = inspect(&src).unwrap();
        let b = corrected(&src, &caps).unwrap();
        assert_eq!(b[19..21], [4, 178]);
        assert_eq!(b[24] & 4, 0);
        assert_eq!(&b[128..], &src[128..]);
        assert_eq!(&b[35..127], &src[35..127]);
        let fixed = inspect(&b).unwrap();
        assert_eq!(
            fixed,
            Capabilities {
                pq: true,
                static_type1: true,
                bt2020_rgb: true,
                primaries: true,
                depth_code: 3
            }
        );
        assert_eq!(&b[25..35], &[0x78, 0xb1, 181, 74, 43, 204, 33, 11, 80, 84]);
        assert!(corrected(&b, &fixed).is_none());
        for index in [10, 19, 20, 25, 136, 140, 141] {
            let mut b = src;
            b[index] ^= match index {
                19 => 7,
                136 => 128,
                140 => 4,
                _ => 1,
            };
            seal(&mut b);
            assert!(corrected(&b, &inspect(&b).unwrap()).is_none());
        }
    }
    #[test]
    fn rejects_broken_or_unrelated_descriptors() {
        let b = fixture();
        for n in 0..256 {
            assert!(inspect(&b[..n]).is_none());
        }
        for i in [31, 128, 255] {
            let mut v = b;
            v[i] ^= 1;
            assert!(inspect(&v).is_none());
        }
        for (i, x) in [
            (0, 1),
            (18, 2),
            (19, 5),
            (20, 0),
            (126, 2),
            (128, 1),
            (129, 2),
            (130, 3),
            (130, 128),
            (134, 255),
        ] {
            let mut v = b;
            v[i] = x;
            seal(&mut v);
            assert!(inspect(&v).is_none());
        }
    }
}
