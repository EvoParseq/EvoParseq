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

#[cfg(test)]
fn inspect(bytes: &[u8], expected_reserve: usize, aligned_output: bool) -> Layout {
    Cursor::default().inspect(bytes, expected_reserve, aligned_output, true)
}
use crate::h264::av1_grid::{Grid, Sequence};
#[derive(Default)]
struct Cursor {
    reported_inter: Option<bool>,
    sequence: Option<Sequence>,
    grid: Option<Grid>,
    next: usize,
}
impl Cursor {
    fn inspect(
        &mut self,
        bytes: &[u8],
        expected_reserve: usize,
        aligned_output: bool,
        last: bool,
    ) -> Layout {
        let mut reserve_at = None;
        let mut complete_tile = false;
        let mut remaining = bytes;
        for _ in 0..256 {
            let offset = bytes.len() - remaining.len();
            // Until this encoder demonstrates the aligned layout, give a
            // complete sequence of sized trailing OBUs priority over a size match.
            let unknown = match reserve_at {
                Some(end) => Layout::Padded { end },
                None => Layout::Unrecognized { offset },
            };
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
                if reserve_at.is_none()
                    && group
                    && !body.is_empty()
                    && (extension == 0 || rest[0] & 7 == 0)
                {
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
            if extension != 0 && rest[0] & 7 != 0 {
                return unknown;
            }
            match header >> 3 {
                1 => self.sequence = Sequence::read(payload),
                3 => {
                    self.grid = self.sequence.and_then(|seq| seq.grid(payload));
                    // Normal displayed INTER_FRAME: show_existing_frame=0,
                    // frame_type=01, show_frame=1, then error_resilient_mode.
                    if self.reported_inter.is_none()
                        && self.grid.is_some()
                        && payload.first().is_some_and(|b| b & 0xf0 == 0x30)
                    {
                        let resilient = payload[0] & 8 != 0;
                        self.reported_inter = Some(resilient);
                        log::info!(target:crate::diagnostics::TARGET,"amf_av1_inter error_resilient={resilient}");
                    }
                    self.next = 0;
                }
                TILE_GROUP => {
                    if let Some(grid) = self.grid {
                        let Ok(next) = grid.check(payload, self.next) else {
                            return unknown;
                        };
                        self.next = next;
                        // TILE_LAST with the entire signalled grid accounted for.
                        // No alignment or scanning entropy bytes for an end marker.
                        if last && grid.complete(next) && !tail.is_empty() {
                            return Layout::Padded {
                                end: bytes.len() - tail.len(),
                            };
                        }
                    }
                }
                _ => {}
            }
            // The 780M may report TILE_LAST with the preceding output's
            // aligned length still included. This is an observed AMF layout,
            // not an AV1 rule. Only cut at an explicitly sized OBU boundary.
            complete_tile |= group && !payload.is_empty();
            if self.grid.is_none() && complete_tile && !tail.is_empty() {
                let end = bytes.len() - tail.len();
                if tail.len() == expected_reserve {
                    if aligned_output {
                        return Layout::Padded { end };
                    }
                    reserve_at = Some(end);
                }
                if reserve_at.is_none() && tail.iter().all(|&b| b == 0) {
                    return Layout::Padded { end };
                }
            }
            remaining = tail;
        }
        Layout::Unrecognized {
            offset: bytes.len() - remaining.len(),
        }
    }
}
#[derive(Default)]
pub(super) struct Picture {
    cursor: Cursor,
    pub(super) ambiguous: bool,
    fragmented: bool,
    preceding_bytes: usize,
    aligned_output: bool,
    reported: bool,
    reported_last: bool,
    reported_unknown: bool,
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
            self.cursor.grid = None;
            self.cursor.next = 0;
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
        let framing = self
            .cursor
            .inspect(bytes, expected_reserve, self.aligned_output, last);
        if last && self.preceding_bytes != 0 && matches!(framing, Layout::External { .. }) {
            // A second, independent length is unavailable for this buffer.
            // Never send a possibly uninitialized suffix as compressed data.
            self.ambiguous = true;
            anyhow::bail!("ambiguous AMF AV1 final tile length");
        }
        // Learn from the first TILE_LAST without holding earlier tiles.
        // The receiver checks the assembled picture before decoding.
        if self.cursor.grid.is_none()
            && probe
            && expected_reserve != 0
            && matches!(framing, Layout::Padded {end} if bytes.len()-end == expected_reserve)
        {
            self.aligned_output = true;
        }
        self.fragmented = matches!(framing, Layout::Unrecognized { .. });
        if !self.reported && index == 0 && !last {
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_output=early_tile");
            self.reported = true;
        }
        if probe || !self.reported_last || (self.fragmented && !self.reported_unknown) {
            self.reported_unknown |= self.fragmented;
            self.reported_last |= last;
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_tile index={index} last={last} bytes={} framing={framing:?} expected_reserve={expected_reserve} aligned_output={} discarded={}",bytes.len(),self.aligned_output,match framing { Layout::Padded{end}=>bytes.len()-end,_=>0 });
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
    #[test]
    fn reports_only_valid_displayed_inter_headers() {
        for flag in [0u8, 8] {
            let mut cursor = Cursor::default();
            cursor.inspect(
                &[10, 9, 0, 0, 0, 3, 191, 255, 248, 0, 0, 26, 2, 0x19, 128],
                0,
                false,
                false,
            );
            assert_eq!(cursor.reported_inter, None);
            cursor.inspect(&[26, 1, 0x30 | flag], 0, false, false);
            assert_eq!(cursor.reported_inter, None);
            let mut picture = vec![26, 16, 0x30 | flag];
            picture.extend([0; 15]);
            cursor.inspect(&picture, 0, false, false);
            assert_eq!(cursor.reported_inter, Some(flag != 0));
        }
    }
    #[test]
    fn declared_grid_overrides_alignment_and_never_guesses_missing_size() {
        let mut picture = Picture::default();
        let seq = [0u8, 0u8, 0u8, 3u8, 191u8, 255u8, 248u8, 0u8, 0u8];
        let mut bytes = vec![10, seq.len() as u8];
        bytes.extend(seq);
        bytes.extend([26, 2, 0x19, 128, 34, 2, 128, 5]);
        picture.pack(&bytes, 0, false, true, true).unwrap();
        assert!(picture.cursor.grid.is_some());
        for len in [1, 3, 7, 17, 257] {
            let mut last = vec![34, 2, 224, 6];
            last.resize(4 + len, 0x99);
            picture.pack(&bytes, 0, false, true, true).unwrap();
            assert_eq!(
                &picture.pack(&last, 1, true, false, true).unwrap()[2..],
                &last[..4]
            );
        }
        picture.pack(&bytes, 0, false, true, true).unwrap();
        assert!(picture
            .pack(&[32, 224, 6, 0], 1, true, false, false)
            .is_err());
        assert!(picture.ambiguous);
    }
    fn layout(bytes: &[u8], expected_reserve: usize) -> Layout {
        inspect(bytes, expected_reserve, false)
    }
    #[test]
    fn aligned_last_after_probe_ignores_every_possible_leading_byte() {
        let mut picture = Picture::default();
        let tile = [34, 2, 0xe0, 7];
        let first = picture
            .pack(&[PREFIX, &[34, 2, 0x80, 7]].concat(), 0, false, true, true)
            .unwrap();
        let mut last = [tile.as_slice(), &[0x80; 16]].concat();
        let tail = picture.pack(&last, 1, true, false, true).unwrap();
        super::super::probe_tiles(first, || Ok(Some(tail.clone()))).unwrap();
        assert!(picture.aligned_output);
        // Include a suffix which happens to parse as a complete sized OBU.
        last[5] = 14;
        for leading in 0..=u8::MAX {
            last[4] = leading;
            let head = picture
                .pack(&[26, 1, 48, 34, 4, 0x80, 0, 0, 0], 0, false, false, false)
                .unwrap();
            let end = picture.pack(&last, 1, true, false, false).unwrap();
            assert_eq!(&end[2..], tile);
            assert_eq!(
                av1_picture(&[&head[2..], &end[2..]].concat()).unwrap(),
                (false, false)
            );
        }
        // A declared payload with an internal size coincidence stays intact.
        assert_eq!(inspect(&[34, 3, 7, 0, 0], 2, true), Layout::Sized);
        assert_eq!(
            inspect(&[34, 4, 7, 0, 0], 2, true),
            Layout::Unrecognized { offset: 0 }
        );
        assert_eq!(
            inspect(&[18, 0, 128, 128], 2, true),
            Layout::Unrecognized { offset: 2 }
        );
        assert_eq!(
            inspect(&[34, 1, 7, 128, 128], 8, true),
            Layout::Unrecognized { offset: 3 }
        );
    }
    #[test]
    fn invalid_tail_after_apparent_obus_uses_original_boundary() {
        let mut last = vec![34, 1, 7, 122, 1, 1];
        last.extend_from_slice(&[42, 1, 3, 32, 1, 2, 3, 4]);
        assert_eq!(layout(&last, 8), Layout::Padded { end: 6 });
        assert_eq!(inspect(&last, 8, true), Layout::Padded { end: 6 });
        assert_eq!(
            layout(&[34, 1, 7, 42, 1, 3, 122, 3, 1, 2, 3], 8),
            Layout::Sized
        );
    }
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
    fn nonzero_488_byte_reserve_after_638_declared_bytes() {
        // Synthetic split producing the recorded client offset and remainder.
        let mut picture = Picture::default();
        let mut first = vec![26, 1, 48, 34, 226, 3, 0x80];
        first.resize(488, 5);
        let mut last = vec![34, 147, 1, 0xe0];
        last.resize(150, 7);
        last.resize(638, 0x80);
        let head = picture.pack(&first, 0, false, false, false).unwrap();
        let tail = picture.pack(&last, 1, true, false, false).unwrap();
        let joined = [&head[2..], &tail[2..]].concat();
        assert_eq!(joined.len(), 638);
        assert_eq!(av1_picture(&joined).unwrap(), (false, false));
        assert!(!picture.aligned_output);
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
            let mut input = vec![26, 1, 48, 34, (first - 5) as u8, 0x80];
            input.resize(first, 11);
            let mut last = vec![34, (end - 2) as u8, 0xe0];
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
        first.extend_from_slice(&[34, 3, 0x80, 0, 0, 0, 0]);
        let second = [36, 8, 0xe0, 0, 0];
        let head = pack(&first, 0, false, true, true).unwrap();
        let tail = pack(&second, 1, true, false, true).unwrap();
        assert_eq!(subframe::flags(&head).unwrap(), Some((0, false, true)));
        assert_eq!(subframe::flags(&tail).unwrap(), Some((1, true, false)));
        let picture = super::super::probe_tiles(head, || Ok(Some(tail.clone()))).unwrap();
        assert_eq!(
            &picture[PREFIX.len()..],
            &[34, 3, 0x80, 0, 0, 38, 8, 3, 0xe0, 0, 0]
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
