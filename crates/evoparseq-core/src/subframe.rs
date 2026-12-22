//! Ordered chunks of one hardware picture. 0xff cannot start an Annex B
//! access unit or a low-overhead AV1 OBU. Each chunk has its own FEC window.
use crate::{protocol::MAX_FRAME, reassembly::Complete};
use anyhow::{ensure, Result};
#[cfg(all(test, windows, feature = "native-encoders"))]
/// Test fixture for complete and fragmented startup key pictures.
pub(crate) fn probe_tiles(
    mut first: Vec<u8>,
    mut next: impl FnMut() -> Result<Option<Vec<u8>>>,
) -> Result<Vec<u8>> {
    use anyhow::Context;
    if let Some((index, last, key)) = crate::subframe::flags(&first)? {
        ensure!(index == 0 && key, "missing initial AV1 key tile");
        first.drain(..2);
        let mut complete = last;
        let mut expected = 1;
        while !complete {
            let tile = next()?.context("incomplete AV1 key picture")?;
            let (index, last, _) =
                crate::subframe::flags(&tile)?.context("missing AV1 tile metadata")?;
            ensure!(
                index == expected && first.len() + tile.len() - 2 <= crate::protocol::MAX_FRAME,
                "invalid AV1 key tile"
            );
            first.extend_from_slice(&tile[2..]);
            expected += 1;
            complete = last;
        }
    }
    ensure!(
        crate::h264::av1_picture(&first)? == (true, true),
        "AV1 startup requires a sequence header and key picture"
    );
    Ok(first)
}

const MAGIC: u8 = 0xff;
const LAST: u8 = 0x80;
const KEY: u8 = 0x40;
const COMPLETED: u8 = 0x20;
/// The driver returned a complete picture with a verified slice/tile offset.
/// Distinguish split transport from early encoder output on the receiver.
pub fn split_completed(
    bytes: &[u8],
    offset: usize,
    key: bool,
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_FRAME,
        "invalid picture"
    );
    if offset == 0 || offset >= bytes.len() || offset.max(bytes.len() - offset) > MAX_FRAME - 2 {
        return Ok((bytes.to_vec(), None));
    }
    let mut last = pack(&bytes[offset..], 1, true, false)?;
    last[1] |= COMPLETED;
    Ok((pack(&bytes[..offset], 0, false, key)?, Some(last)))
}
pub fn completed_split(data: &[u8]) -> bool {
    data.first() == Some(&MAGIC) && data.get(1).is_some_and(|v| v & COMPLETED != 0)
}
const MAX_CHUNKS: u8 = 16;
pub fn pack(data: &[u8], index: u8, last: bool, key: bool) -> Result<Vec<u8>> {
    let mut out = chunk(data.len(), index, last, key)?;
    out.extend_from_slice(data);
    Ok(out)
}
pub(crate) fn chunk(len: usize, index: u8, last: bool, key: bool) -> Result<Vec<u8>> {
    ensure!(
        index < MAX_CHUNKS && (!key || index == 0) && (1..=MAX_FRAME - 2).contains(&len),
        "invalid encoded chunk"
    );
    let mut out = Vec::with_capacity(len + 2);
    out.extend_from_slice(&[
        MAGIC,
        index | if last { LAST } else { 0 } | if key { KEY } else { 0 },
    ]);
    Ok(out)
}
pub fn flags(data: &[u8]) -> Result<Option<(u8, bool, bool)>> {
    if data.first() != Some(&MAGIC) {
        return Ok(None);
    }
    ensure!(data.len() > 2, "short video chunk");
    let index = data[1] & 0x1f;
    ensure!(
        !completed_split(data) || data[1] == (COMPLETED | LAST | 1),
        "invalid split marker"
    );
    let key = data[1] & KEY != 0;
    ensure!(
        index < MAX_CHUNKS && (!key || index == 0),
        "invalid chunk flags"
    );
    Ok(Some((index, data[1] & LAST != 0, key)))
}
// Some encoders repeat the complete prefix with each newly finished group.
// Only collapse a byte-exact duplicate at a sized frame-header/group boundary.
fn continuation<'a>(head: &[u8], incoming: &'a [u8]) -> &'a [u8] {
    let Some(suffix) = incoming.strip_prefix(head) else {
        return incoming;
    };
    if !matches!(suffix.first(), Some(34 | 38)) {
        return incoming;
    }
    let mut data = head;
    let mut frame = false;
    let mut group = false;
    for _ in 0..256 {
        let Some((&h, rest)) = data.split_first() else {
            break;
        };
        if h & 0x83 != 2 || (h & 4 != 0 && !rest.first().is_some_and(|b| b & 7 == 0)) {
            return incoming;
        }
        let Ok((payload, tail)) = crate::h264::sized_obu(&rest[usize::from(h & 4 != 0)..]) else {
            return incoming;
        };
        match h >> 3 {
            1 | 2 | 5 if !frame => {}
            3 if !frame && !payload.is_empty() => frame = true,
            4 if frame && !payload.is_empty() => group = true,
            _ => return incoming,
        }
        data = tail;
    }
    if data.is_empty() && group {
        suffix
    } else {
        incoming
    }
}
#[derive(Default)]
pub struct Join {
    pending: Option<(Complete, u8, u64)>,
}
impl Join {
    pub(crate) fn pending_key(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(first, _, _)| first.header.keyframe)
    }
    pub fn deadline(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.2)
    }
    pub fn expire(&mut self, now: u64) -> bool {
        if self.deadline().is_some_and(|d| now >= d) {
            self.pending = None;
            true
        } else {
            false
        }
    }
    pub fn push(&mut self, unit: Complete, now: u64) -> Result<Option<(Complete, bool)>> {
        self.push_codec(unit, now, false)
    }
    pub(crate) fn push_codec(
        &mut self,
        mut unit: Complete,
        now: u64,
        av1: bool,
    ) -> Result<Option<(Complete, bool)>> {
        let Some((index, last, key)) = flags(&unit.bytes)? else {
            ensure!(
                self.pending.take().is_none() || unit.header.keyframe,
                "incomplete picture"
            );
            return Ok(Some((unit, false)));
        };
        ensure!(unit.header.keyframe == key, "chunk key mismatch");
        if index == 0 {
            ensure!(self.pending.take().is_none() || key, "lost chunk");
            let deadline = now.saturating_add(u64::from(unit.header.budget_10ms.max(1)) * 10_000);
            unit.bytes.drain(..2);
            if last {
                return Ok(Some((unit, false)));
            }
            self.pending = Some((unit, 1, deadline));
            return Ok(None);
        }
        let (mut first, next, deadline) = self
            .pending
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing first chunk"))?;
        ensure!(
            index == next
                && now < deadline
                && unit.header.generation == first.header.generation
                && unit.header.timestamp_us == first.header.timestamp_us
                && unit.header.frame == first.header.frame.wrapping_add(u32::from(index)),
            "chunk discontinuity"
        );
        let incoming = &unit.bytes[2..];
        let tail = if av1 {
            continuation(&first.bytes, incoming)
        } else {
            incoming
        };
        ensure!(
            first.bytes.len() + tail.len() <= MAX_FRAME,
            "picture too large"
        );
        first.bytes.extend_from_slice(tail);
        if last {
            return Ok(Some((first, true)));
        }
        self.pending = Some((first, index + 1, deadline));
        Ok(None)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Channel, Header};
    #[test]
    fn cumulative_av1_requires_exact_complete_prefix() {
        let head = [18, 0, 26, 1, 16, 34, 2, 128, 9];
        let tile = [34, 2, 224, 4];
        let full = [head.as_slice(), &tile].concat();
        for av1 in [true, false] {
            let mut j = Join::default();
            let mut first = unit(0, false);
            first.bytes = pack(&head, 0, false, true).unwrap();
            let mut last = unit(1, true);
            last.bytes = pack(&full, 1, true, false).unwrap();
            assert!(j.push_codec(first, 0, av1).unwrap().is_none());
            let (out, split) = j.push_codec(last, 1, av1).unwrap().unwrap();
            assert!(split);
            assert_eq!(
                out.bytes,
                if av1 {
                    full.clone()
                } else {
                    [head.as_slice(), &full].concat()
                }
            );
        }
        for prefix in [
            &head[..3],
            &head[..5],
            &head[..8],
            &head[5..],
            &[0, 1],
            &[30, 1, 2],
            &[26, 2, 0],
        ] {
            let bad = [prefix, &tile].concat();
            assert_eq!(continuation(prefix, &bad), bad);
        }
        assert_eq!(continuation(&head, &head), head);
        assert_eq!(continuation(&head, &full[1..]), &full[1..]);
    }
    fn unit(index: u8, last: bool) -> Complete {
        Complete {
            header: Header {
                channel: Channel::Video,
                keyframe: index == 0,
                frame: 1 + u32::from(index),
                sequence: 0,
                parts: 1,
                part: 0,
                generation: 0,
                timestamp_us: 99,
                budget_10ms: 2,
            },
            bytes: pack(&[index, 9], index, last, index == 0).unwrap(),
        }
    }
    #[test]
    fn completed_output_splits_only_at_valid_offsets() {
        let bytes = [1, 2, 3, 4, 5];
        for i in [0, 5, 6, usize::MAX] {
            assert_eq!(
                split_completed(&bytes, i, false).unwrap(),
                (bytes.to_vec(), None)
            );
        }
        for i in 1..5 {
            let (head, tail) = split_completed(&bytes, i, true).unwrap();
            let mut j = Join::default();
            let mut a = unit(0, false);
            a.bytes = head;
            let mut b = unit(1, true);
            b.bytes = tail.unwrap();
            assert!(!completed_split(&a.bytes) && completed_split(&b.bytes));
            assert!(j.push(a, 0).unwrap().is_none());
            assert_eq!(j.push(b, 1).unwrap().unwrap().0.bytes, bytes);
        }
        assert!(flags(&[MAGIC, COMPLETED, 1]).is_err());
        assert!(split_completed(&[], 0, true).is_err());
    }
    #[test]
    fn chunks_drain_in_order_and_recover() {
        let mut j = Join::default();
        for n in 2..=MAX_CHUNKS {
            for i in 0..n - 1 {
                assert!(j.push(unit(i, false), 50).unwrap().is_none());
            }
            assert_eq!(j.deadline(), Some(20050));
            let (out, split) = j.push(unit(n - 1, true), 20049).unwrap().unwrap();
            assert!(split && out.header.keyframe);
            assert_eq!(out.bytes, (0..n).flat_map(|i| [i, 9]).collect::<Vec<_>>());
            assert!(!j.expire(99999));
        }
        let mut plain = unit(0, true);
        plain.bytes = vec![0, 0, 1, 5];
        assert!(!j.push(plain, 0).unwrap().unwrap().1);
        assert!(!j.push(unit(0, true), 0).unwrap().unwrap().1);
    }
    #[test]
    fn lost_or_mixed_chunks_never_reach_decoder() {
        let mut j = Join::default();
        j.push(unit(0, false), 0).unwrap();
        assert!(j.expire(20000));
        assert!(j.push(unit(1, true), 1).is_err());
        // Two payload bytes plus MAX_FRAME minus the two-byte chunk header.
        j.push(unit(0, false), 0).unwrap();
        let mut largest = unit(1, true);
        largest.bytes.resize(MAX_FRAME, 1);
        assert_eq!(
            j.push(largest, 5).unwrap().unwrap().0.bytes.len(),
            MAX_FRAME
        );
        for i in 0..5 {
            let mut first = unit(0, false);
            if i == 4 {
                first.bytes.push(1);
            }
            j.push(first, 0).unwrap();
            let mut bad = unit(1, true);
            match i {
                0 => bad.header.timestamp_us += 1,
                1 => bad.header.generation += 1,
                2 => bad.header.frame += 1,
                3 => bad.bytes[1] = 7,
                _ => bad.bytes.resize(MAX_FRAME, 1),
            }
            assert!(j.push(bad, 5).is_err(), "case {i}");
            assert!(j.deadline().is_none());
        }
        assert!(pack(&[], 0, true, true).is_err());
        assert!(pack(&[1], 1, true, true).is_err());
        assert!(flags(&[255]).is_err());
        assert!(flags(&[255, 65, 2]).is_err());
    }
}
