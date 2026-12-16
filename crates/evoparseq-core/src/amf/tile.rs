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

fn layout(bytes: &[u8], expected_reserve: usize) -> Layout {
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
        // On the 780M we observed TILE_LAST buffers with a zero-led
        // suffix the size of the preceding AMF output rounded up to 8.
        // This is a driver workaround, not an AV1 alignment rule. Only
        // match at an explicit OBU end. Parse any following sized OBUs
        // normally, and never search the compressed payload for a delimiter.
        complete_tile |= group && !payload.is_empty();
        if complete_tile
            && tail.first() == Some(&0)
            && (tail.len() == expected_reserve || tail.iter().all(|&b| b == 0))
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
    preceding_bytes: usize,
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
            self.preceding_bytes = 0;
        }
        // An OBU can span output buffers. Once the boundary is unknown, never
        // interpret the next buffer's entropy-coded bytes as a new OBU header.
        if self.fragmented {
            return subframe::pack(bytes, index, last, key);
        }
        // Count original AMF bytes, excluding transport headers and any
        // synthesized OBU lengths. At most 16 bounded chunks per picture.
        let expected_reserve = if last {
            self.preceding_bytes.next_multiple_of(8)
        } else {
            self.preceding_bytes += bytes.len();
            0
        };
        let framing = layout(bytes, expected_reserve);
        self.fragmented = matches!(framing, Layout::Unrecognized { .. });
        if !self.reported && !probe && index == 0 && !last {
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_output=early_tile");
            self.reported = true;
        }
        if probe || !self.reported_last {
            self.reported_last |= last && !probe;
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_tile index={index} last={last} bytes={} framing={framing:?} expected_reserve={expected_reserve} discarded={}",bytes.len(),match framing { Layout::Padded{end}=>bytes.len()-end,_=>0 });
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
        assert_eq!(layout(&bytes, 128), Layout::Padded { end });
        assert_eq!(
            &Picture {
                preceding_bytes: 121,
                ..Default::default()
            }
            .pack(&bytes, 1, true, false, false)
            .unwrap()[2..],
            &bytes[..end]
        );
        assert_eq!(layout(&bytes, 0), Layout::Unrecognized { offset: end });
        bytes.pop();
        assert_eq!(layout(&bytes, 128), Layout::Unrecognized { offset: end });
        bytes[end + 7] = 0;
        assert_eq!(layout(&bytes, 128), Layout::Padded { end });
        bytes.truncate(end);
        assert_eq!(layout(&bytes, 128), Layout::Sized);
        let mut payload = vec![34, 128, 1];
        payload.resize(131, 0);
        assert_eq!(layout(&payload, 128), Layout::Sized);
    }
    #[test]
    fn live_780m_tile_sizes_reach_the_client_as_split_inter_pictures() {
        use crate::{
            protocol::{Channel, Header},
            reassembly::Complete,
        };
        let mut picture = Picture::default();
        let mut join = subframe::Join::default();
        // Sizes from three 1080p120 sessions. Synthetic payloads only.
        for (first, end, reserve) in [(108, 98, 112), (85, 57, 88), (98, 57, 104), (121, 69, 128)] {
            let mut input = vec![26, 1, 48, 34, (first - 5) as u8];
            input.resize(first, 11);
            let mut last = vec![34, (end - 2) as u8];
            last.resize(end, 22);
            let expected = [input.as_slice(), last.as_slice()].concat();
            last.resize(end + reserve, 0);
            last[end + 1] = 0x81;
            let unit = |frame, bytes| Complete {
                header: Header {
                    channel: Channel::Video,
                    keyframe: false,
                    frame,
                    sequence: 0,
                    parts: 1,
                    part: 0,
                    generation: 0,
                    timestamp_us: 99,
                    budget_10ms: 2,
                },
                bytes,
            };
            let head = picture.pack(&input, 0, false, false, false).unwrap();
            assert!(!subframe::completed_split(&head));
            assert!(join.push(unit(1, head), 1).unwrap().is_none());
            let tail = picture.pack(&last, 1, true, false, false).unwrap();
            let (complete, split) = join.push(unit(2, tail), 2).unwrap().unwrap();
            assert!(split);
            assert_eq!(complete.bytes, expected);
            assert_eq!(av1_picture(&complete.bytes).unwrap(), (false, false));
        }
    }

    #[test]
    fn reserve_is_scoped_to_the_current_picture_and_only_to_tile_last() {
        let mut picture = Picture::default();
        let tile = [34, 1, 9];
        let mut suffix = tile.to_vec();
        suffix.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7]);
        picture.pack(&tile, 0, false, false, false).unwrap();
        assert_eq!(
            &picture.pack(&suffix, 1, false, false, false).unwrap()[2..],
            suffix
        );
        assert_eq!(
            &picture.pack(&suffix, 0, true, false, false).unwrap()[2..],
            suffix
        );
        assert_eq!(
            layout(&[34, 1, 1, 122, 6, 0, 1, 2, 3, 4, 5], 8),
            Layout::Sized
        );
        assert_eq!(
            layout(&[34, 1, 1, 0, 1, 2, 3, 4, 5, 6, 7], 16),
            Layout::Unrecognized { offset: 3 }
        );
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
            assert_eq!(layout(&out[2..], 0), Layout::Sized);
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
            assert!(matches!(layout(input, 0), Layout::Unrecognized { .. }));
            assert_eq!(&pack(input, 1, true, false, false).unwrap()[2..], input);
        }
        assert!(matches!(
            layout(&[18, 0].repeat(257), 0),
            Layout::Unrecognized { .. }
        ));
        let mut large = vec![0; MAX_FRAME - 2];
        large[0] = 32;
        assert!(pack(&large, 1, true, false, false).is_err());
        assert!(pack(&[32, 1], 16, true, false, false).is_err());
        assert!(pack(&[32, 1], 1, true, true, false).is_err());
    }
}
