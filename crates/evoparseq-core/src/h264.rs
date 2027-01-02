//! Bounded Annex B inspection, not a decoder or a hardware-execution claim.
use anyhow::{ensure, Result};
pub fn idr(bytes: &[u8]) -> Result<bool> {
    Ok(layout(bytes, crate::protocol::MAX_PAYLOAD)?.0)
}
/// Start each additional coded slice in a fresh datagram. The common single
/// slice path allocates no offset table. SPS/PPS stay ahead of the first VCL.
pub fn layout(bytes: &[u8], limit: usize) -> Result<(bool, Vec<usize>)> {
    video_layout(bytes, limit, crate::config::VideoCodec::H264)
}
pub fn video_layout(
    bytes: &[u8],
    limit: usize,
    codec: crate::config::VideoCodec,
) -> Result<(bool, Vec<usize>)> {
    ensure!(
        limit > 0 && limit <= crate::protocol::MAX_PAYLOAD,
        "invalid slice datagram size"
    );
    let mut ends = Vec::new();
    let mut vcl = false;
    let mut start = 0;
    ensure!(
        !bytes.is_empty() && bytes.len() <= crate::protocol::MAX_FRAME,
        "invalid access unit length"
    );
    if codec == crate::config::VideoCodec::Av1 {
        return Ok((av1_picture(bytes)? == (true, true), ends));
    }
    let hevc = codec == crate::config::VideoCodec::Hevc;
    let mut found = false;
    let mut keyframe = false;
    let mut zeros = 0;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if byte == 1 && zeros >= 2 {
            let header = *bytes
                .get(index + 1)
                .ok_or_else(|| anyhow::anyhow!("truncated Annex B NAL"))?;
            ensure!(
                header & 0x80 == 0
                    && if hevc {
                        bytes.get(index + 2).is_some_and(|b| b & 7 != 0)
                    } else {
                        header & 0x1f != 0
                    },
                "invalid NAL header"
            );
            if !found {
                ensure!(
                    bytes[..index].iter().all(|b| *b == 0),
                    "not an Annex B access unit"
                );
            }
            let kind = (header >> 1) & 63;
            if if hevc {
                kind <= 31
            } else {
                matches!(header & 31, 1 | 5)
            } {
                if vcl {
                    let end = index - zeros.min(3);
                    ends.extend((start..end).step_by(limit).map(|p| (p + limit).min(end)));
                    start = end;
                }
                vcl = true;
            }
            found = true;
            keyframe |= if hevc {
                matches!(kind, 16..=21)
            } else {
                header & 0x1f == 5
            };
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    ensure!(found && (!hevc || vcl), "missing coded Annex B unit");
    if start != 0 {
        ends.extend(
            (start..bytes.len())
                .step_by(limit)
                .map(|p| (p + limit).min(bytes.len())),
        );
    }
    Ok((keyframe, ends))
}
/// Split one size-prefixed OBU payload without interpreting its contents.
pub(crate) fn sized_obu(mut data: &[u8]) -> Result<(&[u8], &[u8])> {
    let mut size = 0u64;
    for shift in (0..56).step_by(7) {
        let (&b, rest) = data
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("missing OBU length"))?;
        data = rest;
        size |= u64::from(b & 127) << shift;
        if b < 128 {
            break;
        }
        ensure!(shift < 49, "overlong OBU length");
    }
    ensure!(size <= data.len() as u64, "truncated OBU");

    Ok(data.split_at(size as usize))
}
/// A parsed picture that cannot start a new decoder reference chain.
#[derive(Debug)]
pub struct MissingAv1Start {
    pub key: bool,
    pub sequence: bool,
}
impl std::fmt::Display for MissingAv1Start {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AV1 startup requires a sequence header and key picture")
    }
}
impl std::error::Error for MissingAv1Start {}

/// Typed validation context. Device failures must not trigger framing recovery.
#[derive(Debug)]
pub struct InvalidAv1;
impl std::fmt::Display for InvalidAv1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Invalid AV1 access unit")
    }
}
// AV1 5.11 and 6.11. A single group may have no range at all. Multiple
// groups require explicit contiguous ranges, using the same index width.
// Without the decoder's reference state we cannot always know the tile grid.
// Reject only if *no* permitted width works. Never infer a grid from packets,
// or use these candidates to truncate or rewrite any payload.
#[derive(Default)]
struct TileGroups {
    count: usize,
    // At most 64 columns and 64 rows: up to 6+6 index bits.
    next: [u16; 12],
}
impl TileGroups {
    fn push(&mut self, payload: &[u8]) -> Result<()> {
        ensure!(!payload.is_empty(), "empty AV1 tile group");
        let mut prefix = [0u8; 4];
        let len = payload.len().min(prefix.len());
        prefix[..len].copy_from_slice(&payload[..len]);
        let word = u32::from_be_bytes(prefix);
        for (i, next) in self.next.iter_mut().enumerate() {
            if *next == u16::MAX {
                continue;
            }
            let bits = i + 1;
            let fields = 1 + 2 * bits;
            let bytes = fields.div_ceil(8);
            let mask = (1u32 << bits) - 1;
            let start = ((word >> (31 - bits)) & mask) as u16;
            let end = ((word >> (32 - fields)) & mask) as u16;
            let pad = (word >> (32 - bytes * 8)) & ((1 << (bytes * 8 - fields)) - 1);
            *next = if word >> 31 == 1
                && start == *next
                && end >= start
                && pad == 0
                && payload.len() > bytes + usize::from(end - start)
            {
                end + 1
            } else {
                u16::MAX
            };
        }
        self.count += 1;
        if self.count > 1 {
            ensure!(
                self.next.iter().any(|&n| n != u16::MAX),
                "inconsistent AV1 tile group ranges"
            );
        }
        Ok(())
    }
}
#[path = "av1_grid.rs"]
pub(crate) mod av1_grid;
pub use av1_grid::TileInput;

/// Startup hint for the hardware transform, never a substitute for the
/// negotiated display aperture. Only inspect the leading sequence header.
pub fn av1_sequence_size(mut data: &[u8]) -> Option<(u32, u32)> {
    for _ in 0..256 {
        let (&header, rest) = data.split_first()?;
        if header & 0x83 != 2 || (header & 4 != 0 && rest.first()? & 7 != 0) {
            return None;
        }
        let (payload, tail) = sized_obu(rest.get(usize::from(header & 4 != 0)..)?).ok()?;
        match header >> 3 {
            1 => {
                let (w, h) = av1_grid::Sequence::read(payload)?.maximum;
                return (w <= 8192 && h <= 8192).then_some((w as u32, h as u32));
            }
            2 | 5 | 15 => data = tail,
            _ => return None,
        }
    }
    None
}
#[test]
fn av1_sequence_hint_accepts_delimiter_and_bounded_extensions() {
    let seq = [0, 0, 0, 3, 191, 255, 248, 0, 0];
    for prefix in [
        &[10, 9][..],
        &[18, 0, 14, 0, 9],
        &[42, 1, 1, 122, 1, 2, 10, 9],
    ] {
        assert_eq!(
            av1_sequence_size(&[prefix, &seq].concat()),
            Some((256, 256))
        );
    }
    for broken in [
        &[][..],
        &[10, 9],
        &[14, 7, 9],
        &[26, 1, 1],
        &[10, 1, 0],
        &[8],
        &[14],
    ] {
        assert_eq!(av1_sequence_size(broken), None);
    }
}

#[derive(Default)]
pub struct Av1Inspector {
    sequence: Option<av1_grid::Sequence>,
}
/// Low-overhead AV1, one displayed picture per sample. Hardware sessions
/// use normal sequence headers, no hidden pictures or display reordering.
pub fn av1_picture(data: &[u8]) -> Result<(bool, bool)> {
    Av1Inspector::default().inspect(data)
}
impl Av1Inspector {
    pub fn inspect(&mut self, data: &[u8]) -> Result<(bool, bool)> {
        self.parse(data, false)
    }
    /// The first AMF tile carries the frame header but not the complete grid.
    /// The receiver still validates the entire picture before decoding.
    #[cfg(any(all(windows, feature = "native-encoders"), test))]
    pub(crate) fn key_prefix(data: &[u8]) -> bool {
        matches!(Self::default().parse(data, true), Ok((true, true)))
    }
    fn parse(&mut self, mut data: &[u8], prefix_only: bool) -> Result<(bool, bool)> {
        let mut stream = self.sequence;
        let mut grid = None;
        let mut next = 0;
        ensure!(
            data.len() <= crate::protocol::MAX_FRAME,
            "oversize AV1 sample"
        );
        let sample_size = data.len();
        let mut sequence = false;
        let mut picture = None;
        let mut needs_tiles = false;
        let mut groups = TileGroups::default();
        for _ in 0..256 {
            let Some((&header, rest)) = data.split_first() else {
                break;
            };
            if header & 0x83 != 2 {
                log::warn!(target:crate::diagnostics::TARGET,"av1_obu=invalid_header offset={} remaining={} zero_header={} forbidden={} has_size={} reserved={}",sample_size-data.len(),data.len(),header==0,header&128!=0,header&2!=0,header&1!=0);
                anyhow::bail!("invalid AV1 OBU header");
            }
            if header & 4 != 0 {
                ensure!(
                    rest.first().is_some_and(|b| b & 7 == 0),
                    "invalid AV1 extension bits"
                );
            }
            data = rest
                .get(usize::from(header & 4 != 0)..)
                .ok_or_else(|| anyhow::anyhow!("missing OBU extension"))?;
            let (payload, rest) = sized_obu(data)?;
            data = rest;
            match (header >> 3) & 15 {
                1 => {
                    ensure!(
                        picture.is_none() && !payload.is_empty() && payload[0] & 8 == 0,
                        "invalid streaming sequence"
                    );
                    sequence = true;
                    stream = av1_grid::Sequence::read(payload);
                }
                2 => ensure!(
                    picture.is_none() && payload.is_empty(),
                    "misplaced AV1 temporal delimiter"
                ),
                4 => {
                    ensure!(needs_tiles, "unexpected AV1 tile group");
                    if let Some(layout) = grid {
                        next = av1_grid::Grid::check(layout, payload, next)?;
                    } else {
                        groups.push(payload)?;
                    }
                }
                3 | 6 => {
                    ensure!(
                        picture.is_none() && !payload.is_empty(),
                        "invalid AV1 picture"
                    );
                    if prefix_only {
                        return Ok((payload[0] & 0xf0 == 0x10, sequence));
                    }
                    needs_tiles = header >> 3 == 3 && payload[0] & 0x80 == 0;
                    if needs_tiles {
                        grid = stream.and_then(|seq| seq.grid(payload));
                    }
                    picture = Some(payload[0] & 0xf0 == 0x10);
                }
                _ => {}
            }
        }
        ensure!(data.is_empty(), "too many OBUs");
        if let Some(layout) = grid {
            ensure!(layout.complete(next), "incomplete AV1 tile grid");
        } else {
            ensure!(!needs_tiles || groups.count > 0, "missing AV1 tile group");
        }
        let idr = picture.ok_or_else(|| anyhow::anyhow!("missing AV1 picture"))?;
        self.sequence = stream;
        Ok((idr, sequence))
    }
}
#[cfg(test)]
mod modern_tests {
    use super::*;
    use crate::config::VideoCodec::*;
    #[test]
    fn av1_checks_group_order_independent_of_transport_boundaries() {
        let frame = |headers: &[u8]| {
            let mut input = vec![26, 1, 48];
            for &h in headers {
                input.extend_from_slice(&[34, 2, h, 7]);
            }
            av1_picture(&input)
        };
        assert!(frame(&[0x80, 0xe0]).is_ok());
        assert!(frame(&[0x80, 0xa8, 0xd0, 0xf8]).is_ok());
        assert!(frame(&[0]).is_ok());
        assert!(av1_picture(&[26, 1, 128]).is_ok());
        for headers in [
            &[][..],
            &[0x80, 0x80],
            &[0xe0, 0x80],
            &[0x80, 0xd0],
            &[0, 0xe0],
            &[0x80, 0xe1],
        ] {
            assert!(frame(headers).is_err());
        }
        for bad in [
            &[34, 1, 7, 26, 1, 16][..],
            &[26, 1, 48, 34, 0],
            &[50, 1, 16, 34, 1, 7],
            &[54, 1, 1, 16],
            &[26, 1, 48, 18, 0],
            &[50, 1, 16, 10, 1, 0],
        ] {
            assert!(av1_picture(bad).is_err());
        }
    }
    #[test]
    fn obu_bounds_and_random_access() {
        let key = [18, 0, 10, 1, 0, 50, 1, 16];
        assert_eq!(av1_picture(&key).unwrap(), (true, true));
        assert!(video_layout(&key, 50, Av1).unwrap().0);
        assert!(!video_layout(&key[5..], 50, Av1).unwrap().0);
        let mut first = [18, 0, 10, 1, 0, 26, 1, 16, 34, 2, 128, 9];
        assert!(Av1Inspector::key_prefix(&first));
        assert!(!Av1Inspector::key_prefix(&first[5..]));
        assert!(!Av1Inspector::key_prefix(&first[..7]));
        first[7] = 48;
        assert!(!Av1Inspector::key_prefix(&first));
        assert_eq!(av1_picture(&[54, 0, 1, 48]).unwrap(), (false, false));
        for n in 0..key.len() {
            assert!(av1_picture(&key[..n]).is_err());
        }
        for bad in [
            &[50, 0][..],
            &[50, 1, 0, 50, 1, 0],
            &[10, 1, 8],
            &[0],
            &[54],
            &[50, 255, 255, 255, 255, 255, 255, 255, 255],
        ] {
            assert!(av1_picture(bad).is_err());
        }
    }
    #[test]
    fn hevc_irap_and_slices() {
        for typ in [0u8, 1, 19, 20, 21] {
            let bytes = [0, 0, 1, typ * 2, 1, 22, 0, 0, 1, 2, 1, 33];
            assert_eq!(
                video_layout(&bytes, 5, Hevc).unwrap(),
                (typ >= 16, vec![5, 6, 11, 12])
            );
        }
        assert!(video_layout(&[0, 0, 1, 38, 0], 20, Hevc).is_err());
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slice_starts_are_packet_boundaries() {
        let bytes = [0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 7, 0, 0, 0, 1, 0x65, 8];
        assert_eq!(layout(&bytes, 8).unwrap(), (true, vec![8, 10, 16]));
        assert!(layout(&bytes, 0).is_err());
        assert!(layout(&bytes[..10], 8).unwrap().1.is_empty());
    }
    #[test]
    fn three_and_four_byte_nals_classify_idr_without_guessing_from_frame_order() {
        assert!(idr(&[0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x65, 7]).unwrap());
        assert!(!idr(&[0, 0, 1, 0x41, 0, 0, 3, 1, 0x65]).unwrap());
        for bytes in [
            &[][..],
            &[0, 0, 1][..],
            &[0, 0, 1, 0x80][..],
            &[1, 2, 0, 0, 1, 0x65][..],
            &[0, 0, 0, 5, 0x65][..],
        ] {
            assert!(idr(bytes).is_err());
        }
    }
}
