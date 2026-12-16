//! Adapt one AMF TILE / TILE_LAST buffer to low-overhead AV1 framing.
//! AMF's TileGroupObu mode puts one tile in each tile group. Only the
//! driver boundary can supply an omitted final tile-group payload length.
use crate::{h264::sized_obu, subframe};
use anyhow::Result;

const TILE_GROUP: u8 = 4;
const HAS_SIZE: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
enum Layout {
    Sized,
    External { header: usize, payload: usize },
    Padded { end: usize },
    Unrecognized { offset: usize },
}

fn layout(bytes: &[u8], last: bool) -> Layout {
    let mut complete_tile = false;
    let mut remaining = bytes;
    for _ in 0..256 {
        let offset = bytes.len() - remaining.len();
        let unknown = Layout::Unrecognized { offset };
        let Some((&header, rest)) = remaining.split_first() else {
            return Layout::Sized;
        };
        if header & 0x81 != 0 {
            return unknown;
        }
        let extension = usize::from(header & 4 != 0);
        let Some(body) = rest.get(extension..) else {
            return unknown;
        };
        let group = header >> 3 == TILE_GROUP;
        if header & HAS_SIZE == 0 {
            if group && !body.is_empty() && (extension == 0 || rest[0] & 7 == 0) {
                return Layout::External {
                    header: offset,
                    payload: bytes.len() - body.len(),
                };
            }
            return unknown;
        }
        let Ok((payload, tail)) = sized_obu(body) else {
            return unknown;
        };
        // Never look for headers inside entropy data. Some TILE_LAST buffers
        // have a 128-byte suffix after the declared OBUs. Only recognize it
        // at a zero (not a sized OBU) boundary after a complete tile.
        complete_tile |= group && !payload.is_empty();
        if complete_tile
            && tail.first() == Some(&0)
            && ((last && tail.len() == 128) || tail.iter().all(|&b| b == 0))
        {
            return Layout::Padded {
                end: bytes.len() - tail.len(),
            };
        }
        remaining = tail;
    }
    Layout::Unrecognized {
        offset: bytes.len() - remaining.len(),
    }
}

#[derive(Default)]
pub(super) struct Picture {
    fragmented: bool,
    reported: bool,
    reported_last: bool,
}

impl Picture {
    pub(super) fn pack(
        &mut self,
        bytes: &[u8],
        index: u8,
        last: bool,
        key: bool,
        probe: bool,
    ) -> Result<Vec<u8>> {
        if index == 0 {
            self.fragmented = false;
        }
        // An OBU can span output buffers. Once the boundary is unknown, never
        // interpret the next buffer's entropy-coded bytes as a new OBU header.
        if self.fragmented {
            return subframe::pack(bytes, index, last, key);
        }
        let framing = layout(bytes, last);
        self.fragmented = matches!(framing, Layout::Unrecognized { .. });
        if !self.reported && !probe && index == 0 && !last {
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_output=early_tile");
            self.reported = true;
        }
        if probe || !self.reported_last {
            self.reported_last |= last && !probe;
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_tile index={index} last={last} bytes={} framing={framing:?}",bytes.len());
        }
        match framing {
            // Preserve possible cross-buffer OBUs for the complete-picture
            // validator. Never invent lengths for unrecognized fragments.
            Layout::Sized | Layout::Unrecognized { .. } => subframe::pack(bytes, index, last, key),
            Layout::Padded { end } => subframe::pack(&bytes[..end], index, last, key),
            Layout::External { header, payload } => {
                let mut size = bytes.len() - payload;
                let octets = (usize::BITS - size.leading_zeros()).div_ceil(7) as usize;
                let mut out = subframe::chunk(bytes.len() + octets, index, last, key)?;
                out.extend_from_slice(&bytes[..header]);
                out.push(bytes[header] | HAS_SIZE);
                out.extend_from_slice(&bytes[header + 1..payload]);
                while size >= 128 {
                    out.push((size as u8 & 127) | 128);
                    size >>= 7;
                }
                out.push(size as u8);
                out.extend_from_slice(&bytes[payload..]);
                Ok(out)
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn pack(bytes: &[u8], index: u8, last: bool, key: bool, probe: bool) -> Result<Vec<u8>> {
        Picture::default().pack(bytes, index, last, key, probe)
    }
    #[test]
    fn last_tile_reserve_is_outside_declared_obus_only() {
        let mut bytes = vec![34, 3, 9, 0, 0, 122, 1, 7];
        let end = bytes.len();
        bytes.resize(end + 128, 0);
        bytes[end + 7] = 0x81;
        assert_eq!(layout(&bytes, true), Layout::Padded { end });
        assert_eq!(
            &pack(&bytes, 1, true, false, false).unwrap()[2..],
            &bytes[..end]
        );
        assert_eq!(layout(&bytes, false), Layout::Unrecognized { offset: end });
        bytes.pop();
        assert_eq!(layout(&bytes, true), Layout::Unrecognized { offset: end });
        bytes[end + 7] = 0;
        assert_eq!(layout(&bytes, true), Layout::Padded { end });
        bytes.truncate(end);
        assert_eq!(layout(&bytes, true), Layout::Sized);
        let mut payload = vec![34, 128, 1];
        payload.resize(131, 0);
        assert_eq!(layout(&payload, true), Layout::Sized);
    }
    #[test]
    fn continuation_is_not_an_external_header() {
        let mut picture = Picture::default();
        let head = picture.pack(&[34, 4, 0], 0, false, false, false).unwrap();
        let tail = picture.pack(&[32, 3, 4], 1, true, false, false).unwrap();
        assert_eq!([&head[2..], &tail[2..]].concat(), [34, 4, 0, 32, 3, 4]);
        let new_head = picture.pack(&[32, 3, 4], 0, false, false, false).unwrap();
        assert_eq!(&new_head[2..], &[34, 2, 3, 4]);
    }
    use crate::{h264::av1_picture, protocol::MAX_FRAME};
    const PREFIX: &[u8] = &[18, 0, 10, 1, 0, 26, 1, 16];

    #[test]
    fn normalize_before_joining_then_verify_with_the_client_parser() {
        let mut first = PREFIX.to_vec();
        first.extend_from_slice(&[34, 3, 1, 0, 0, 0, 0]);
        let second = [36, 8, 2, 0, 0];
        let head = pack(&first, 0, false, true, true).unwrap();
        let tail = pack(&second, 1, true, false, true).unwrap();
        assert_eq!(subframe::flags(&head).unwrap(), Some((0, false, true)));
        assert_eq!(subframe::flags(&tail).unwrap(), Some((1, true, false)));
        let picture = super::super::probe_tiles(head, || Ok(Some(tail.clone()))).unwrap();
        assert_eq!(
            &picture[PREFIX.len()..],
            &[34, 3, 1, 0, 0, 38, 8, 3, 2, 0, 0]
        );
        assert_eq!(av1_picture(&picture).unwrap(), (true, true));
    }

    #[test]
    fn explicit_sizes_preserve_the_entire_payload() {
        for n in [1, 127, 128, 212, 16383, 16384, 16907, 54293, 54354] {
            let mut input = PREFIX.to_vec();
            input.push(32);
            input.resize(input.len() + n, 0);
            let out = pack(&input, 0, false, true, false).unwrap();
            assert_eq!(out[PREFIX.len() + 2], 34);
            let (body, tail) = sized_obu(&out[PREFIX.len() + 3..]).unwrap();
            assert_eq!(body, &input[PREFIX.len() + 1..]);
            assert!(tail.is_empty());
            assert_eq!(layout(&out[2..], false), Layout::Sized);
            assert_eq!(pack(&out[2..], 0, false, true, false).unwrap(), out);
        }
    }

    #[test]
    fn never_guess_unknown_boundaries_or_exceed_the_wire_limit() {
        for input in [
            &[32][..],
            &[36],
            &[36, 1, 9],
            &[128],
            &[33, 1],
            &[24, 1],
            &[34, 7, 0],
            &[34, 128],
            &[34, 1, 1, 0, 3],
            &[34, 0, 0],
        ] {
            assert!(matches!(layout(input, true), Layout::Unrecognized { .. }));
            assert_eq!(&pack(input, 1, true, false, false).unwrap()[2..], input);
        }
        assert!(matches!(
            layout(&[18, 0].repeat(257), true),
            Layout::Unrecognized { .. }
        ));
        let mut large = vec![0; MAX_FRAME - 2];
        large[0] = 32;
        assert!(pack(&large, 1, true, false, false).is_err());
        assert!(pack(&[32, 1], 16, true, false, false).is_err());
        assert!(pack(&[32, 1], 1, true, true, false).is_err());
    }
}
