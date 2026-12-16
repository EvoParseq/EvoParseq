//! Compressed parameter metadata for system decoders, never decoded pixels.
//! H.264 SPS syntax follows ITU-T H.264 7.3.2.1 / 7.4.2.1 and the same bounded
//! geometry rules as lowlat's pinned H.264 parser. No decoder SDK is imported.
use crate::video_stream::Codec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub visible_width: u32,
    pub visible_height: u32,
    pub depth: u32,
}

pub struct Initialization {
    pub geometry: Geometry,
    pub csd0: Vec<u8>,
    pub csd1: Vec<u8>,
}

pub fn avc_sps(nal: &[u8]) -> Option<(u32, Geometry)> {
    use crate::video_stream::ParameterBits;
    if nal.first()? & 31 != 7 {
        return None;
    }
    let mut bits = ParameterBits::new(nal.get(1..)?);
    let profile = bits.read(8)?;
    if !matches!(
        profile,
        66 | 77 | 88 | 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        return None;
    }
    bits.skip(16)?;
    let id = bits.ue()?;
    if id > 31 {
        return None;
    }
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        // This application's AVC path is 8-bit 4:2:0. HEVC owns Main10.
        if bits.ue()? != 1 || bits.ue()? != 0 || bits.ue()? != 0 {
            return None;
        }
        bits.skip(1)?;
        if bits.read(1)? != 0 {
            for index in 0..8 {
                if bits.read(1)? != 0 {
                    let mut last = 8i32;
                    let mut next = 8i32;
                    for _ in 0..if index < 6 { 16 } else { 64 } {
                        if next != 0 {
                            next = (last + signed(bits.ue()?)?).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    if bits.ue()? > 12 {
        return None;
    }
    match bits.ue()? {
        0 => {
            if bits.ue()? > 12 {
                return None;
            }
        }
        1 => {
            bits.skip(1)?;
            signed(bits.ue()?)?;
            signed(bits.ue()?)?;
            let count = bits.ue()?;
            if count > 255 {
                return None;
            }
            for _ in 0..count {
                signed(bits.ue()?)?;
            }
        }
        2 => {}
        _ => return None,
    }
    if bits.ue()? > 32 {
        return None;
    }
    bits.skip(1)?;
    let width = bits.ue()?.checked_add(1)?.checked_mul(16)?;
    let map_height = bits.ue()?.checked_add(1)?;
    let frame_only = bits.read(1)?;
    if frame_only == 0 {
        bits.skip(1)?;
    }
    bits.skip(1)?;
    let height = map_height.checked_mul(16 * (2 - frame_only))?;
    if width > 8192 || height > 8192 {
        return None;
    }
    let (mut visible_width, mut visible_height) = (width, height);
    if bits.read(1)? != 0 {
        let horizontal = bits.ue()?.checked_add(bits.ue()?)?.checked_mul(2)?;
        let vertical = bits
            .ue()?
            .checked_add(bits.ue()?)?
            .checked_mul(2 * (2 - frame_only))?;
        visible_width = width.checked_sub(horizontal)?;
        visible_height = height.checked_sub(vertical)?;
    }
    if visible_width == 0 || visible_height == 0 {
        return None;
    }
    Some((
        id,
        Geometry {
            width,
            height,
            visible_width,
            visible_height,
            depth: 8,
        },
    ))
}

fn signed(code: u32) -> Option<i32> {
    let magnitude = i32::try_from(code.div_ceil(2)).ok()?;
    Some(if code & 1 != 0 { magnitude } else { -magnitude })
}

pub fn initialize(units: &[Vec<u8>], codec: Codec) -> Option<Initialization> {
    if units.is_empty() || units.iter().any(Vec::is_empty) {
        return None;
    }
    use crate::video_stream::ParameterBits;
    let mut csd0 = Vec::new();
    let mut csd1 = Vec::new();
    let append = |out: &mut Vec<u8>, unit: &[u8]| {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
    };
    let geometry = match codec {
        Codec::Av1 => return None,
        Codec::H264 => {
            let (_, geometry) = units.iter().rev().find_map(|u| avc_sps(u))?;
            let mut ids = 0u32;
            for unit in units {
                if let Some((id, shape)) = avc_sps(unit) {
                    if shape == geometry {
                        ids |= 1 << id;
                        append(&mut csd0, unit);
                    }
                }
            }
            for unit in units {
                if unit[0] & 31 == 8 {
                    let mut bits = ParameterBits::new(&unit[1..]);
                    bits.ue()?;
                    let id = bits.ue()?;
                    if id < 32 && ids & (1 << id) != 0 {
                        append(&mut csd1, unit);
                    }
                }
            }
            if csd1.is_empty() {
                return None;
            }
            geometry
        }
        Codec::Hevc => {
            let bytes = units.iter().rev().find(|u| (u[0] >> 1) & 63 == 33)?;
            let mut framed = vec![0, 0, 0, 1];
            framed.extend_from_slice(bytes);
            let shape = crate::video_stream::hevc_configuration(&framed)?;
            if shape.chroma != 1 || !matches!(shape.bit_depth, 8 | 10) {
                return None;
            }
            let mut seen = 0u8;
            for unit in units {
                let kind = (unit[0] >> 1) & 63;
                if (32..=34).contains(&kind) {
                    seen |= 1 << (kind - 32);
                    append(&mut csd0, unit);
                }
            }
            if seen != 7 {
                return None;
            }
            Geometry {
                width: shape.width,
                height: shape.height,
                visible_width: shape.visible_width,
                visible_height: shape.visible_height,
                depth: shape.bit_depth,
            }
        }
    };
    Some(Initialization {
        geometry,
        csd0,
        csd1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    // Construct only the HEVC syntax prefix read by our metadata parser.
    // These are synthetic headers, not encoded pictures or decoder input.
    fn hevc_unit(width: u32, height: u32, chroma: u32, depth: u32) -> Vec<u8> {
        fn put(bits: &mut Vec<u8>, value: u32, count: u32) {
            for shift in (0..count).rev() {
                bits.push(((value >> shift) & 1) as u8);
            }
        }
        fn ue(bits: &mut Vec<u8>, value: u32) {
            let value = value + 1;
            let count = 32 - value.leading_zeros();
            bits.extend(std::iter::repeat_n(0, (count - 1) as usize));
            put(bits, value, count);
        }
        let mut bits = Vec::new();
        put(&mut bits, 0, 4); // VPS id
        put(&mut bits, 0, 3); // no sublayers
        put(&mut bits, 1, 1);
        put(
            &mut bits,
            if chroma == 3 {
                4
            } else if depth == 10 {
                2
            } else {
                1
            },
            8,
        );
        bits.extend([0; 80]);
        put(&mut bits, 120, 8);
        ue(&mut bits, 0); // SPS id
        ue(&mut bits, chroma);
        if chroma == 3 {
            put(&mut bits, 0, 1);
        } // no separate colour planes
        ue(&mut bits, width);
        ue(&mut bits, height);
        put(&mut bits, 0, 1); // no crop
        ue(&mut bits, depth - 8);
        ue(&mut bits, depth - 8);
        put(&mut bits, 1, 1);
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }
        let mut unit = vec![0, 0, 0, 1, 0x40, 1, 0]; // VPS id 0
        unit.extend([0, 0, 0, 1, 0x42, 1]);
        let mut zeros = 0;
        for chunk in bits.chunks(8) {
            let byte = chunk.iter().fold(0, |v, b| (v << 1) | b);
            if zeros == 2 && byte <= 3 {
                unit.push(3);
                zeros = 0;
            }
            unit.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        unit.extend([0, 0, 0, 1, 0x44, 1, 0xc0]); // PPS 0 -> SPS 0
        unit.extend([0, 0, 0, 1, 0x26, 1, 0x80]); // IDR header
        unit
    }
    const HEVC_FORMATS: [(u32, u32, u32, u32); 3] =
        [(144, 144, 1, 8), (256, 256, 1, 10), (384, 216, 3, 10)];
    #[test]
    fn synthetic_hevc_headers_preserve_metadata_and_the_system_decoder_boundary() {
        use crate::video_stream::{hevc_configuration, Inspector, ParameterCache};
        for (width, height, chroma, depth) in HEVC_FORMATS {
            let mut inspector = Inspector::default();
            inspector.enable_hevc(true);
            let mut cache = ParameterCache::default();
            for frame in 0..3 {
                let unit = if frame == 0 {
                    hevc_unit(width, height, chroma, depth)
                } else {
                    vec![0, 0, 0, 1, 2, 1, 0x80]
                };
                let packet = inspector.receive(&unit).expect("synthetic access unit");
                assert_eq!(packet.codec, Codec::Hevc);
                assert!(packet.picture);
                assert_eq!(packet.idr, frame == 0);
                assert_eq!(packet.parameters, frame == 0);
                cache.observe(&unit, Codec::Hevc);
                let headers = cache.bytes().expect("retained synthetic parameters");
                let shape = hevc_configuration(&headers).unwrap();
                assert_eq!((shape.visible_width, shape.visible_height), (width, height));
                assert_eq!((shape.chroma, shape.bit_depth), (chroma, depth));
                cache.retain_hevc_configuration(shape);
                assert_eq!(hevc_configuration(&cache.bytes().unwrap()), Some(shape));
                if chroma == 3 {
                    assert!(cache.decoder_initialization(Codec::Hevc).is_none());
                } else {
                    let config = cache.decoder_initialization(Codec::Hevc).unwrap();
                    assert_eq!(
                        (config.geometry.width, config.geometry.height),
                        (width, height)
                    );
                    assert_eq!(
                        (
                            config.geometry.visible_width,
                            config.geometry.visible_height
                        ),
                        (width, height)
                    );
                    assert_eq!(config.geometry.depth, depth);
                    assert!(config.csd1.is_empty());
                    let mut csd_inspector = Inspector::default();
                    csd_inspector.enable_hevc(true);
                    let header = csd_inspector.receive(&config.csd0).unwrap();
                    assert!(header.parameters);
                    assert!(!header.picture);
                }
            }
            let observed = inspector.snapshot();
            assert!(observed.vps_observed && observed.sps_observed && observed.pps_observed);
            assert!(observed.parameter_sets_and_idr_observed);
        }
    }
    #[test]
    fn synthetic_format_changes_retire_stale_parameter_geometry() {
        use crate::video_stream::{hevc_configuration, ParameterCache};
        let mut cache = ParameterCache::default();
        for (width, height, chroma, depth) in HEVC_FORMATS
            .into_iter()
            .chain(HEVC_FORMATS.into_iter().rev())
        {
            let unit = hevc_unit(width, height, chroma, depth);
            let shape = hevc_configuration(&unit).unwrap();
            cache.observe(&unit, Codec::Hevc);
            cache.retain_hevc_configuration(shape);
            let actual = hevc_configuration(&cache.bytes().unwrap()).unwrap();
            assert_eq!(
                (actual.visible_width, actual.visible_height),
                (width, height)
            );
            assert_eq!((actual.chroma, actual.bit_depth), (chroma, depth));
            assert_eq!(actual, shape);
            if chroma == 1 {
                let initialized = cache.decoder_initialization(Codec::Hevc).unwrap();
                assert_eq!(initialized.geometry.depth, depth);
                assert_eq!(
                    (
                        initialized.geometry.visible_width,
                        initialized.geometry.visible_height
                    ),
                    (width, height)
                );
            } else {
                assert!(cache.decoder_initialization(Codec::Hevc).is_none());
            }
        }
    }
    // Build standard baseline SPS syntax through frame cropping. No driver,
    // network, account or decoded image is involved in metadata validation.
    fn sps(width_mbs: u32, height_mbs: u32, bottom_crop: u32) -> Vec<u8> {
        let mut bits = Vec::new();
        fn word(bits: &mut Vec<bool>, n: u32, len: u32) {
            for shift in (0..len).rev() {
                bits.push(n & (1 << shift) != 0);
            }
        }
        fn ue(bits: &mut Vec<bool>, n: u32) {
            let n = n + 1;
            let len = 32 - n.leading_zeros();
            bits.extend(std::iter::repeat_n(false, (len - 1) as usize));
            word(bits, n, len);
        }
        word(&mut bits, 66, 8);
        word(&mut bits, 0, 8);
        word(&mut bits, 40, 8);
        for n in [0, 0, 0, 0, 1] {
            ue(&mut bits, n);
        }
        bits.push(false);
        ue(&mut bits, width_mbs - 1);
        ue(&mut bits, height_mbs - 1);
        bits.extend([true, true, true]);
        for n in [0, 0, 0, bottom_crop] {
            ue(&mut bits, n);
        }
        bits.push(true);
        while bits.len() % 8 != 0 {
            bits.push(false);
        }
        let mut nal = vec![0x67];
        for chunk in bits.chunks(8) {
            nal.push(
                chunk
                    .iter()
                    .fold(0, |value, bit| (value << 1) | u8::from(*bit)),
            );
        }
        nal
    }
    #[test]
    fn cropped_avc_keeps_coded_and_visible_dimensions_and_requires_pps() {
        let unit = sps(120, 68, 4);
        let (_, geometry) = avc_sps(&unit).unwrap();
        assert_eq!((geometry.width, geometry.height), (1920, 1088));
        assert_eq!(
            (geometry.visible_width, geometry.visible_height),
            (1920, 1080)
        );
        assert!(initialize(std::slice::from_ref(&unit), Codec::H264).is_none());
        let config = initialize(&[unit.clone(), vec![0x68, 0xc0]], Codec::H264).unwrap();
        assert_eq!(config.csd0, [vec![0, 0, 0, 1], unit].concat());
        assert_eq!(config.csd1, vec![0, 0, 0, 1, 0x68, 0xc0]);
    }
    #[test]
    fn reject_truncated_oversized_and_unrelated_parameters_without_panicking() {
        let unit = sps(120, 68, 4);
        for end in 0..unit.len() - 1 {
            assert!(avc_sps(&unit[..end]).is_none());
        }
        assert!(avc_sps(&sps(1024, 68, 0)).is_none());
        assert!(initialize(&[vec![]], Codec::H264).is_none());
        assert!(initialize(&[unit, vec![0x68, 0xa0]], Codec::H264).is_none()); // PPS references SPS 1.
    }
}
