//! EvoParseq v2, independent wire format; only carried inside authenticated encryption.
//! No BUD/Phaze wire-compatibility or WebRTC application protocol is implied.
use anyhow::{bail, ensure, Result};
use std::ops::Range;

pub const VERSION: u8 = 2;
pub const HEADER: usize = 32;
/// Conservative application datagram cap, leaving room for DTLS and TURN overhead.
/// This is a fixed initial limit, not a path-MTU measurement.
pub const MAX_DATAGRAM: usize = 1100;
pub const MAX_PAYLOAD: usize = MAX_DATAGRAM - HEADER;
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
pub const MAX_PARTS: usize = MAX_FRAME.div_ceil(MAX_PAYLOAD);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Control = 0,
    Video = 1,
    Feedback = 2,
    Parity = 3,
    Audio = 4,
    Clipboard = 5,
    Cursor = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub channel: Channel,
    pub keyframe: bool,
    pub sequence: u32,
    pub frame: u32,
    pub part: u16,
    pub parts: u16,
    /// Sender monotonic microseconds, not wall time and not one-way latency.
    pub timestamp_us: u64,
    pub generation: u32,
    pub budget_10ms: u8,
}
impl Header {
    pub(crate) fn validate(self, payload: usize) -> Result<()> {
        ensure!(self.budget_10ms <= 100, "invalid frame deadline budget");
        ensure!(
            payload > 0 && payload <= MAX_PAYLOAD,
            "invalid payload size"
        );
        ensure!(
            self.parts > 0 && usize::from(self.parts) <= MAX_PARTS && self.part < self.parts,
            "invalid fragment indices"
        );
        ensure!(
            matches!(self.channel, Channel::Video | Channel::Parity)
                || (self.channel == Channel::Audio && !self.keyframe && self.parts <= 16)
                || (self.channel == Channel::Cursor
                    && !self.keyframe
                    && usize::from(self.parts) <= crate::cursor_image::MAX_FRAGMENTS)
                || (!self.keyframe && self.parts == 1 && self.part == 0),
            "non-video fragmentation or keyframe flag"
        );
        Ok(())
    }
    pub fn encode(self, payload: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.validate(payload.len())?;
        out.clear();
        out.extend_from_slice(b"EVPQ");
        out.extend_from_slice(&[
            VERSION,
            self.channel as u8,
            u8::from(self.keyframe),
            self.budget_10ms,
        ]);
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.extend_from_slice(&self.frame.to_be_bytes());
        out.extend_from_slice(&self.part.to_be_bytes());
        out.extend_from_slice(&self.parts.to_be_bytes());
        out.extend_from_slice(&self.timestamp_us.to_be_bytes());
        out.extend_from_slice(&self.generation.to_be_bytes());
        out.extend_from_slice(payload);
        Ok(())
    }
    pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8])> {
        ensure!(
            bytes.len() > HEADER && bytes.len() <= MAX_DATAGRAM,
            "invalid datagram length"
        );
        ensure!(
            &bytes[..4] == b"EVPQ" && bytes[4] == VERSION,
            "unsupported protocol"
        );
        ensure!(bytes[6] <= 1, "unsupported flags");
        let channel = match bytes[5] {
            0 => Channel::Control,
            1 => Channel::Video,
            2 => Channel::Feedback,
            3 => Channel::Parity,
            4 => Channel::Audio,
            5 => Channel::Clipboard,
            6 => Channel::Cursor,
            _ => bail!("unknown channel"),
        };
        let read32 = |at| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        let header = Self {
            channel,
            keyframe: bytes[6] == 1,
            sequence: read32(8),
            frame: read32(12),
            part: u16::from_be_bytes(bytes[16..18].try_into().unwrap()),
            parts: u16::from_be_bytes(bytes[18..20].try_into().unwrap()),
            timestamp_us: u64::from_be_bytes(bytes[20..28].try_into().unwrap()),
            generation: read32(28),
            budget_10ms: bytes[7],
        };
        header.validate(bytes.len() - HEADER)?;
        Ok((header, &bytes[HEADER..]))
    }
}

/// One bounded incomplete access unit. Video is not an indefinitely reliable byte stream.
/// Losing an access unit requires a keyframe; arbitrary reference frames cannot be skipped.
pub struct Assembly {
    generation: Option<u32>,
    frame: Option<u32>,
    keyframe: bool,
    timestamp: u64,
    parts: u16,
    fragments: Vec<Range<usize>>,
    encoded: Vec<u8>,
    received: u16,
    reordered: bool,
    started_us: u64,
    deadline_us: u64,
    active_deadline_us: u64,
    needs_keyframe: bool,
    interframe: bool,
    memory_limit: usize,
}
impl Assembly {
    pub fn new(deadline_us: u64) -> Result<Self> {
        ensure!(
            (1_000..=500_000).contains(&deadline_us),
            "invalid video deadline"
        );
        Ok(Self {
            generation: None,
            frame: None,
            keyframe: false,
            timestamp: 0,
            parts: 0,
            fragments: Vec::new(),
            encoded: Vec::new(),
            received: 0,
            reordered: false,
            started_us: 0,
            deadline_us,
            active_deadline_us: deadline_us,
            needs_keyframe: true,
            interframe: false,
            memory_limit: MAX_FRAME,
        })
    }
    pub(crate) fn continuation(deadline: u64) -> Result<Self> {
        let mut assembly = Self::new(deadline)?;
        assembly.interframe = true;
        Ok(assembly)
    }
    pub(crate) fn storage(&self) -> usize {
        self.encoded.capacity()
    }
    pub(crate) fn limit(&mut self, bytes: usize) {
        self.memory_limit = bytes.min(MAX_FRAME);
    }
    pub(crate) fn one_missing(&self) -> bool {
        self.parts.saturating_sub(self.received) == 1
    }
    pub(crate) fn fragment(&self, part: u16) -> Option<&[u8]> {
        self.fragments
            .get(usize::from(part))
            .filter(|range| !range.is_empty())
            .map(|range| &self.encoded[range.clone()])
    }
    pub fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
    }
    pub fn next_deadline_us(&self) -> Option<u64> {
        (!self.fragments.is_empty())
            .then_some(self.started_us.saturating_add(self.active_deadline_us))
    }
    pub fn expire(&mut self, now_us: u64) -> bool {
        if !self.fragments.is_empty()
            && now_us.saturating_sub(self.started_us) >= self.active_deadline_us
        {
            self.fragments.clear();
            self.encoded.clear();
            self.received = 0;
            self.reordered = false;
            self.needs_keyframe = true;
            return true;
        }
        false
    }
    pub fn push(&mut self, h: Header, payload: &[u8], now_us: u64) -> Result<Option<Vec<u8>>> {
        h.validate(payload.len())?;
        ensure!(h.channel == Channel::Video, "not video");
        self.expire(now_us);
        if let Some(generation) = self.generation {
            if h.generation != generation && !newer(h.generation, generation) {
                return Ok(None);
            }
        }
        let changed_generation = self.generation != Some(h.generation);
        if !changed_generation {
            if let Some(frame) = self.frame {
                if h.frame != frame && !newer(h.frame, frame) {
                    return Ok(None);
                }
                // A completed or abandoned frame must not be delivered twice.
                if h.frame == frame && self.fragments.is_empty() {
                    return Ok(None);
                }
            }
        }
        if changed_generation || self.frame != Some(h.frame) {
            if !self.interframe
                && (changed_generation
                    || !self.fragments.is_empty()
                    || self
                        .frame
                        .is_some_and(|previous| h.frame != previous.wrapping_add(1)))
            {
                self.needs_keyframe = true;
            }
            self.fragments.clear();
            self.encoded.clear();
            self.received = 0;
            self.reordered = false;
            self.generation = Some(h.generation);
            self.frame = Some(h.frame);
            self.keyframe = h.keyframe;
            self.timestamp = h.timestamp_us;
            self.parts = h.parts;
            self.started_us = now_us;
            self.active_deadline_us = if h.budget_10ms == 0 {
                self.deadline_us
            } else {
                u64::from(h.budget_10ms) * 10_000
            };
        }
        ensure!(
            self.parts == h.parts
                && self.keyframe == h.keyframe
                && self.timestamp == h.timestamp_us,
            "inconsistent access unit"
        );
        if h.budget_10ms > 0 {
            self.active_deadline_us = self.active_deadline_us.min(
                now_us
                    .saturating_sub(self.started_us)
                    .saturating_add(u64::from(h.budget_10ms) * 10_000),
            );
        }
        if !self.interframe && self.needs_keyframe && !h.keyframe {
            return Ok(None);
        }
        self.append(h.part, payload)
    }

    pub fn repair(
        &mut self,
        h: Header,
        payload: &[u8],
        now: u64,
    ) -> Result<Option<(Header, Vec<u8>)>> {
        h.validate(payload.len())?;
        ensure!(h.channel == Channel::Parity, "invalid parity channel");
        let (count, row) = crate::fec::validate(payload, h.part, h.parts)?;
        if self.next_deadline_us().is_none_or(|d| now >= d)
            || self.frame != Some(h.frame)
            || self.generation != Some(h.generation)
            || self.parts != h.parts
            || self.timestamp != h.timestamp_us
            || self.keyframe != h.keyframe
        {
            return Ok(None);
        }
        let mut rows = [None, None];
        rows[row] = Some(payload.to_vec());
        let fixed = crate::fec::recover(count, &rows, |i| self.fragment(h.part + i))?;
        Ok(fixed.into_iter().next().map(|(i, bytes)| {
            (
                Header {
                    channel: Channel::Video,
                    part: h.part + i,
                    sequence: h.sequence.wrapping_add(u32::from(i)),
                    ..h
                },
                bytes,
            )
        }))
    }

    fn append(&mut self, part: u16, payload: &[u8]) -> Result<Option<Vec<u8>>> {
        // Part counts and non-empty payloads were validated by Header.
        // Store ranges in arrival order's backing buffer. A zero-length
        // range marks an absent part, even if a later part arrived first.
        if self.fragments.is_empty() {
            self.fragments.resize(usize::from(self.parts), 0..0);
            let estimate = (payload.len() * usize::from(self.parts)).min(self.memory_limit);
            self.encoded.reserve_exact(estimate);
        }
        let slot = &mut self.fragments[usize::from(part)];
        if slot.end != 0 {
            ensure!(
                &self.encoded[slot.clone()] == payload,
                "conflicting duplicate fragment"
            );
            return Ok(None);
        }
        let offset = self.encoded.len();
        let end = offset + payload.len();
        ensure!(end <= MAX_FRAME, "access unit exceeds memory limit");
        if end > self.memory_limit {
            return Err(crate::reassembly::StorageFull.into());
        }
        if end > self.encoded.capacity() {
            let target = end
                .max(self.encoded.capacity().saturating_mul(2))
                .min(self.memory_limit);
            self.encoded.reserve_exact(target - offset);
        }
        self.encoded.extend_from_slice(payload);
        *slot = offset..end;
        self.reordered |= part != self.received;
        self.received += 1;
        if self.received != self.parts {
            return Ok(None);
        }
        let frame = if self.reordered {
            let mut sorted = Vec::with_capacity(end);
            for range in &self.fragments {
                sorted.extend_from_slice(&self.encoded[range.clone()]);
            }
            self.encoded.clear();
            sorted
        } else {
            std::mem::take(&mut self.encoded)
        };
        self.fragments.clear();
        self.needs_keyframe = false;
        Ok(Some(frame))
    }
}
pub fn newer(sequence: u32, previous: u32) -> bool {
    let delta = sequence.wrapping_sub(previous);
    delta != 0 && delta < (1 << 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header() -> Header {
        Header {
            channel: Channel::Video,
            keyframe: true,
            sequence: 7,
            frame: 9,
            part: 0,
            parts: 2,
            timestamp_us: 42,
            generation: 1,
            budget_10ms: 0,
        }
    }
    #[test]
    fn wire_is_versioned_bounded_and_roundtrips_without_payload_copy() {
        let h = header();
        let mut b = Vec::new();
        h.encode(b"abc", &mut b).unwrap();
        assert_eq!(b.len(), HEADER + 3);
        assert_eq!(Header::decode(&b).unwrap(), (h, &b"abc"[..]));
        for len in 0..=HEADER {
            assert!(Header::decode(&b[..len]).is_err());
        }
        for at in [0, 4, 5, 6, 7] {
            let mut bad = b.clone();
            bad[at] = 255;
            assert!(Header::decode(&bad).is_err());
        }
        assert!(Header::decode(&vec![0; MAX_DATAGRAM + 1]).is_err());
        for (part, parts) in [(0, 0), (2, 2), (0, u16::MAX)] {
            assert!(Header { part, parts, ..h }.encode(b"x", &mut b).is_err());
        }
        assert!(h.encode(&[], &mut b).is_err());
        assert!(h.encode(&vec![0; MAX_PAYLOAD + 1], &mut b).is_err());
        for channel in [Channel::Control, Channel::Feedback] {
            assert!(Header { channel, ..h }.encode(b"x", &mut b).is_err());
            let control = Header {
                channel,
                keyframe: false,
                part: 0,
                parts: 1,
                ..h
            };
            control.encode(b"x", &mut b).unwrap();
            assert_eq!(Header::decode(&b).unwrap().0, control);
        }
    }
    #[test]
    fn ordered_delivery_transfers_the_encoded_buffer_and_reordering_preserves_variable_sizes() {
        let mut a = Assembly::new(100_000).unwrap();
        let h = Header {
            parts: 3,
            part: 0,
            keyframe: true,
            ..header()
        };
        assert!(a.push(h, b"abc", 0).unwrap().is_none());
        let storage = a.encoded.as_ptr();
        assert!(a.push(h, b"abc", 1).unwrap().is_none());
        assert!(a.push(h, b"bad", 2).is_err());
        assert!(a
            .push(Header { part: 1, ..h }, b"def", 3)
            .unwrap()
            .is_none());
        let data = a.push(Header { part: 2, ..h }, b"g", 4).unwrap().unwrap();
        assert_eq!(data.as_ptr(), storage);
        assert_eq!(data, b"abcdefg");
        for (part, bytes) in [(2, &b"g"[..]), (0, b"abc"), (2, b"g"), (1, b"def")] {
            let result = a
                .push(
                    Header {
                        frame: h.frame + 1,
                        part,
                        ..h
                    },
                    bytes,
                    5,
                )
                .unwrap();
            assert_eq!(result.as_deref(), (part == 1).then_some(data.as_slice()));
        }
    }
    #[test]
    fn remaining_frame_budget_never_extends_an_existing_deadline() {
        let h = Header {
            budget_10ms: 30,
            ..header()
        };
        let mut assembly = Assembly::new(100_000).unwrap();
        assert_eq!(assembly.next_deadline_us(), None);
        assembly.push(h, b"a", 100).unwrap();
        assert_eq!(assembly.next_deadline_us(), Some(300_100));
        assert!(!assembly.expire(100_100));
        assert!(assembly
            .push(
                Header {
                    part: 0,
                    budget_10ms: 31,
                    ..h
                },
                b"a",
                120_100
            )
            .unwrap()
            .is_none());
        assert_eq!(
            assembly.next_deadline_us(),
            Some(300_100),
            "a larger advertised TTL cannot renew a frame"
        );
        assert_eq!(
            assembly
                .push(Header { part: 1, ..h }, b"b", 200_100)
                .unwrap()
                .unwrap(),
            b"ab"
        );
        assert_eq!(assembly.next_deadline_us(), None);
        assembly
            .push(
                Header {
                    frame: h.frame + 1,
                    ..h
                },
                b"a",
                300_000,
            )
            .unwrap();
        assert!(assembly.expire(600_000));
        assert!(assembly.needs_keyframe());
        assert!(Header {
            budget_10ms: 101,
            ..h
        }
        .encode(b"a", &mut Vec::new())
        .is_err());
    }
    #[test]
    fn reordering_duplicates_deadlines_and_reference_loss_are_bounded() {
        let h = header();
        let mut a = Assembly::new(10_000).unwrap();
        assert!(a.needs_keyframe());
        assert!(!a.expire(10_000));
        assert!(a.push(Header { part: 1, ..h }, b"b", 0).unwrap().is_none());
        assert!(a.push(Header { part: 1, ..h }, b"b", 1).unwrap().is_none());
        assert!(a.push(Header { part: 1, ..h }, b"c", 1).is_err());
        assert_eq!(a.push(h, b"a", 2).unwrap().unwrap(), b"ab");
        assert!(!a.needs_keyframe());
        assert!(a.push(h, b"a", 3).unwrap().is_none());
        let next = Header {
            frame: 10,
            keyframe: false,
            ..h
        };
        a.push(next, b"x", 4).unwrap();
        assert!(!a.expire(10_003));
        assert!(a.expire(10_004));
        assert!(a.needs_keyframe());
        assert!(a
            .push(
                Header {
                    frame: 11,
                    keyframe: false,
                    ..h
                },
                b"x",
                10_005
            )
            .unwrap()
            .is_none());
        assert!(a
            .push(Header { frame: 8, ..h }, b"x", 10_006)
            .unwrap()
            .is_none());
        let idr = Header {
            frame: 12,
            parts: 1,
            ..h
        };
        assert_eq!(a.push(idr, b"idr", 10_007).unwrap().unwrap(), b"idr");
        let reset = Header {
            generation: 2,
            budget_10ms: 0,
            frame: 0,
            parts: 1,
            keyframe: false,
            ..h
        };
        assert!(a.push(reset, b"p", 10_008).unwrap().is_none());
        assert!(a.needs_keyframe());
        assert!(a
            .push(Header { parts: 1, ..h }, b"old", 10_009)
            .unwrap()
            .is_none());
        assert_eq!(
            a.push(
                Header {
                    frame: 1,
                    keyframe: true,
                    ..reset
                },
                b"new",
                10_010
            )
            .unwrap()
            .unwrap(),
            b"new"
        );
    }
    #[test]
    fn loss_discontinuity_metadata_and_memory_limits() {
        assert!(Assembly::new(0).is_err());
        assert!(Assembly::new(500_001).is_err());
        let h = header();
        let mut a = Assembly::new(1000).unwrap();
        a.push(h, b"a", 0).unwrap();
        for bad in [
            Header { parts: 3, ..h },
            Header {
                keyframe: false,
                ..h
            },
            Header {
                timestamp_us: 1,
                ..h
            },
            Header {
                channel: Channel::Control,
                ..h
            },
        ] {
            assert!(a.push(bad, b"x", 0).is_err());
        }
        assert!(a
            .push(
                Header {
                    frame: 10,
                    keyframe: false,
                    ..h
                },
                b"p",
                0
            )
            .unwrap()
            .is_none());
        assert!(a.needs_keyframe());
        let huge = Header {
            frame: 11,
            parts: MAX_PARTS as u16,
            ..h
        };
        for part in 0..MAX_PARTS - 1 {
            a.push(
                Header {
                    part: part as u16,
                    ..huge
                },
                &vec![0; MAX_PAYLOAD],
                0,
            )
            .unwrap();
        }
        assert!(a
            .push(
                Header {
                    part: (MAX_PARTS - 1) as u16,
                    ..huge
                },
                &vec![0; MAX_PAYLOAD],
                0
            )
            .is_err());
        assert!(newer(0, u32::MAX));
        assert!(!newer(u32::MAX, 0));
        assert!(!newer(4, 4));
        assert!(!newer(1 << 31, 0));
    }
}
