//! Bounded video repair. Parity and retries use the original video sequence
//! space without consuming an additional video sequence or inventing RTTs.
use crate::{
    protocol::{Channel, Header, MAX_PAYLOAD},
    recovery::Ack,
};
use anyhow::Result;
use std::collections::VecDeque;
pub const OVERHEAD: usize = 3;
pub const GROUP: u16 = 10;

pub struct Sending {
    pub queued_at_us: u64,
    pub bytes: Vec<u8>,
    pub header: Header,
    pub offset: usize,
    pub ends: Vec<usize>,
}
impl Sending {
    fn expires(&self) -> u64 {
        self.queued_at_us
            .saturating_add(u64::from(self.header.budget_10ms) * 10_000)
    }
    fn part(&self, i: u16, limit: usize) -> &[u8] {
        let n = usize::from(i);
        if !self.ends.is_empty() {
            let start = if n == 0 { 0 } else { self.ends[n - 1] };
            return &self.bytes[start..self.ends[n]];
        }
        let at = n * limit;
        &self.bytes[at..(at + limit).min(self.bytes.len())]
    }
    fn sequence(&self, i: u16) -> u32 {
        self.header
            .sequence
            .wrapping_sub(u32::from(self.header.part - 1 - i))
    }
}
#[derive(Default)]
pub struct Repair {
    last: Option<Sending>,
    retried: VecDeque<u32>,
    until: u64,
    pub parity: u64,
    pub retries: u64,
}
impl Repair {
    pub fn protect(&mut self, now: u64) {
        self.until = now.saturating_add(2_000_000);
    }
    pub fn finish(&mut self, frame: Sending) {
        self.last = Some(frame);
    }
    pub fn parity_packet(
        &self,
        s: &Sending,
        limit: usize,
        now: u64,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let end = s.header.part;
        if now >= self.until || end == 0 || (!end.is_multiple_of(GROUP) && end != s.header.parts) {
            return Ok(false);
        }
        let start = (end - 1) / GROUP * GROUP;
        let count = end - start;
        if count < 2 {
            return Ok(false);
        }
        let mut xor = [0u8; MAX_PAYLOAD];
        xor[0] = count as u8;
        let mut length = 0u16;
        for i in start..end {
            let part = s.part(i, limit);
            length ^= part.len() as u16;
            for (dst, b) in xor[OVERHEAD..].iter_mut().zip(part) {
                *dst ^= *b;
            }
        }
        xor[1..3].copy_from_slice(&length.to_be_bytes());
        Header {
            channel: Channel::Parity,
            part: start,
            sequence: s.sequence(start),
            ..s.header
        }
        .encode(&xor[..limit + OVERHEAD], out)?;
        Ok(true)
    }
    pub fn retry(
        &mut self,
        current: Option<&Sending>,
        ack: Ack,
        limit: usize,
        now: u64,
        rtt: u64,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let Some(latest) = ack.newest else {
            return Ok(false);
        };
        // Require two later packets. Scan only sent parts within ACK coverage.
        for s in current.into_iter().chain(self.last.as_ref()) {
            if s.header.part == 0 {
                continue;
            }
            let last = s.header.part - 1;
            let skip = s.sequence(last).wrapping_sub(latest);
            let stop = if skip < 32768 {
                s.header.part.saturating_sub(skip as u16)
            } else {
                s.header.part
            };
            for i in (stop.saturating_sub(65)..stop).rev() {
                let seq = s.sequence(i);
                let distance = latest.wrapping_sub(seq);
                if !(2..=64).contains(&distance) || ack.contains(seq) || self.retried.contains(&seq)
                {
                    continue;
                }
                if self.retried.len() == 65 {
                    self.retried.pop_front();
                }
                self.retried.push_back(seq);
                self.until = now.saturating_add(2_000_000);
                if now.saturating_add(rtt.div_ceil(2)).saturating_add(3_000) >= s.expires() {
                    break;
                }
                Header {
                    part: i,
                    sequence: seq,
                    ..s.header
                }
                .encode(s.part(i, limit), out)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Assembly;
    #[test]
    fn selective_retry_wraps_and_parity_repairs_one_missing_variable_length_fragment() {
        let h = Header {
            channel: Channel::Video,
            keyframe: true,
            sequence: 0,
            frame: 1,
            part: 3,
            parts: 3,
            timestamp_us: 0,
            generation: 0,
            budget_10ms: 10,
        };
        let s = Sending {
            queued_at_us: 0,
            bytes: b"abcdefg".to_vec(),
            header: h,
            offset: 7,
            ends: vec![3, 6, 7],
        };
        let mut r = Repair::default();
        let mut out = vec![];
        assert!(!r.parity_packet(&s, 3, 1, &mut out).unwrap());
        let ack = Ack {
            newest: Some(0),
            previous: 1,
        };
        assert!(r.retry(Some(&s), ack, 3, 1000, 10000, &mut out).unwrap());
        let (header, p) = Header::decode(&out).unwrap();
        assert_eq!((header.sequence, p), (u32::MAX - 1, &b"abc"[..]));
        assert!(!r.retry(Some(&s), ack, 3, 2000, 10000, &mut out).unwrap());
        assert!(r.parity_packet(&s, 3, 1000, &mut out).unwrap());
        let (parity, payload) = Header::decode(&out).unwrap();
        for missing in 0..3 {
            let mut a = Assembly::new(100_000).unwrap();
            assert!(a.repair(parity, payload, 0).unwrap().is_none());
            for i in 0..3 {
                if i != missing {
                    a.push(Header { part: i, ..h }, s.part(i, 3), 1).unwrap();
                }
            }
            let (fixed, bytes) = a.repair(parity, payload, 2).unwrap().unwrap();
            assert_eq!(fixed.part, missing);
            assert_eq!(a.push(fixed, &bytes, 3).unwrap().unwrap(), b"abcdefg");
            assert!(a.repair(parity, payload, 4).unwrap().is_none());
        }
        assert!(!r.parity_packet(&s, 3, 3_000_000, &mut out).unwrap());
        let mut expired = Repair::default();
        expired.finish(s);
        assert!(!expired.retry(None, ack, 3, 90000, 30000, &mut out).unwrap());
    }
}
