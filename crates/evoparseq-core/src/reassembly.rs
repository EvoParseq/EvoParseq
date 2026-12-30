//! At most sixteen compressed access units, eight MiB aggregate encoded capacity.
//! Complete units leave immediately in dependency order; no playout delay is added.
use crate::protocol::{newer, Assembly, Channel, Header, MAX_FRAME};
use anyhow::{ensure, Result};
use std::collections::VecDeque;
pub const FRAMES: usize = 16;
pub const ENCODED_BYTES: usize = 2 * MAX_FRAME;
const PARITY_GROUPS: usize = 8;
const BURST_PARTS: u16 = 16;
pub(crate) const CLOSING_PARTS: u16 = 3;

fn burst_budget(path: Option<(u64, u64)>) -> Option<u64> {
    let (rtt @ 1..=12_000, jitter @ 0..=4_000) = path? else {
        return None;
    };
    // At least three existing NACK intervals. Never extend sender TTL.
    Some((3 * rtt + 4 * jitter + 12_000).max(32_000))
}
#[derive(Debug)]
pub(crate) struct StorageFull;
impl std::fmt::Display for StorageFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bounded reassembly storage full")
    }
}
impl std::error::Error for StorageFull {}
struct Parity {
    header: Header,
    lane: crate::fec::Stripe,
    rows: [Option<Vec<u8>>; 2],
}
impl Parity {
    fn covers(&self, part: u16) -> bool {
        part < self.lane.end()
            && part
                .checked_sub(self.lane.start)
                .is_some_and(|offset| offset.is_multiple_of(self.lane.stride))
    }
}
struct Slot {
    header: Header,
    deadline: u64,
    started: u64,
    seen_end: u16,
    gap_due: u64,
    single_due: Option<u64>,
    tail_due: Option<u64>,
    burst_due: Option<u64>,
    burst_seen: bool,
    continued: bool,
    striped: Option<bool>,
    nacked: bool,
    fec_helped: bool,
    cursor: u16,
    assembly: Option<Assembly>,
    complete: Option<Vec<u8>>,
    parity: VecDeque<Parity>,
}
impl Slot {
    // Video sequences are contiguous across transport units. A following
    // unit proves the previous tail was sent only when both counters agree.
    fn observe_successor(&mut self, next: Header, now: u64, scan: bool) {
        let h = self.header;
        if self.assembly.is_some()
            && self.seen_end < h.parts
            && next.generation == h.generation
            && next.frame == h.frame.wrapping_add(1)
            && next.sequence.wrapping_sub(u32::from(next.part))
                == h.sequence
                    .wrapping_sub(u32::from(h.part))
                    .wrapping_add(u32::from(h.parts))
        {
            self.tail_due = Some(now.saturating_add(if scan { 1_000 } else { 2_000 }));
        }
    }

    // Only the first full page of the blocked unit can earn an early
    // continuation. Require another observed hole, never guess a suffix.
    fn has_continuation(&self, page: Option<(u32, u16)>) -> bool {
        let Some((frame, next)) = page else {
            return false;
        };
        !self.continued
            && frame == self.header.frame
            && next >= self.cursor
            && next < self.seen_end
            && self
                .assembly
                .as_ref()
                .is_some_and(|a| a.fragment(next).is_none())
    }
    // Only an incomplete parity group covering the actual hole can
    // justify extra reorder grace. Never wait for an unobserved suffix.
    fn awaiting_parity(&self) -> bool {
        self.parity
            .iter()
            .any(|group| group.rows.iter().any(Option::is_none) && group.covers(self.cursor))
    }
    // Keep every NACK and the original rotation cursor. Within this unit
    // request enough originals to unlock each retained P/Q lane first.
    // The remaining IDs stay on the page in case a repair is lost.
    fn prioritize_fec(&self, a: &Assembly, base: u32, ids: &mut [u32]) {
        if ids.len() < 3 || self.parity.is_empty() {
            return;
        }
        let mut end = ids.len();
        for group in &self.parity {
            let lane = group.lane;
            let missing = (0..lane.count)
                .filter(|i| a.fragment(lane.start + i * lane.stride).is_none())
                .count();
            let rows = group.rows.iter().flatten().count();
            // fix() already handles immediately solvable groups.
            let mut required = missing.saturating_sub(rows).max(1);
            let mut i = 0;
            while i < end {
                if group.covers(ids[i].wrapping_sub(base) as u16) {
                    if required == 0 {
                        ids[i..end].rotate_left(1);
                        end -= 1;
                        continue;
                    }
                    required -= 1;
                }
                i += 1;
            }
        }
    }
    fn repair_at(&self) -> Option<u64> {
        self.assembly.as_ref()?;
        if self.cursor >= self.seen_end {
            return self.tail_due;
        }
        // A successor only establishes the suffix. It must not bypass
        // the grace for a newly exposed interior hole.
        Some(
            self.single_due
                .unwrap_or_else(|| self.started.saturating_add(2_000))
                .max(self.gap_due),
        )
    }
    fn observed_end(&self, now: u64) -> u16 {
        if self.tail_due.is_some_and(|due| now >= due) {
            self.header.parts
        } else {
            self.seen_end
        }
    }
    fn storage(&self) -> usize {
        self.complete.as_ref().map_or_else(
            || self.assembly.as_ref().map_or(0, Assembly::storage),
            Vec::capacity,
        )
    }
    fn consistent(&self, h: Header) -> bool {
        self.header.frame == h.frame
            && self.header.generation == h.generation
            && self.header.parts == h.parts
            && self.header.timestamp_us == h.timestamp_us
            && self.header.keyframe == h.keyframe
            && self
                .header
                .sequence
                .wrapping_sub(u32::from(self.header.part))
                == h.sequence.wrapping_sub(u32::from(h.part))
    }
    fn append(&mut self, h: Header, bytes: &[u8], now: u64) -> Result<()> {
        let Some(a) = self.assembly.as_mut() else {
            return Ok(());
        };
        // Any actual progress inside the confirmed run cancels early expiry,
        // including out-of-order repairs and locally reconstructed fragments.
        if self.burst_seen && h.part >= self.cursor && h.part - self.cursor < BURST_PARTS {
            self.burst_due = None;
            self.burst_seen = false;
        }
        if let Some(frame) = a.push(h, bytes, now)? {
            self.complete = Some(frame);
            self.assembly = None;
            self.parity.clear();
        }
        if let Some(a) = &self.assembly {
            while self.cursor < self.seen_end && a.fragment(self.cursor).is_some() {
                self.cursor += 1;
            }
        }
        Ok(())
    }
    fn fix(&mut self, now: u64, recovered: &mut Vec<u32>) -> Result<()> {
        let mut at = 0;
        while at < self.parity.len() && self.assembly.is_some() {
            let group = &self.parity[at];
            let h = group.header;
            let count = group.lane.count;
            let stride = group.lane.stride;
            let a = self.assembly.as_ref().unwrap();
            let source = |i| a.fragment(h.part + i * stride);
            if (0..count).all(|i| source(i).is_some()) {
                self.parity.remove(at);
                continue;
            }
            let fixed = crate::fec::recover(count, &group.rows, source)?;
            if fixed.is_empty() {
                at += 1;
                continue;
            }
            self.parity.remove(at);
            self.fec_helped = true;
            for (i, bytes) in fixed {
                let offset = i * stride;
                let header = Header {
                    channel: Channel::Video,
                    part: h.part + offset,
                    sequence: h.sequence.wrapping_add(u32::from(offset)),
                    ..h
                };
                // Use the ordinary insertion path so a parity repair inside
                // the observed loss run also disarms early expiry.
                self.append(header, &bytes, now)?;
                if recovered.len() < 32 {
                    recovered.push(header.sequence);
                }
            }
        }
        Ok(())
    }
}
pub struct Complete {
    pub header: Header,
    pub bytes: Vec<u8>,
}
type RepairPage = (([u32; 8], u8), Option<(u32, u16)>);
/// Relative to the first datagram observed for a unit on the receiver.
/// A retired unit may have completed normally or been abandoned.
#[derive(Default)]
pub(crate) struct FecTiming {
    pub striped_received: u64,
    pub striped_fixed: u64,
    pub fixed_before_nack: u64,
    pub units_without_nack: u64,
    pub received: u64,
    pub past_unit: u64,
    pub crossed_q: u64,
    pub fixed_on_q: u64,
    pub arrival_peak_us: u64,
    pub recovery_peak_us: u64,
}
pub struct Window {
    pub(crate) wifi: bool,
    // A scan can interrupt between units without causing an intra-unit
    // read stall. Only a proven whole-unit gap uses the watch alone.
    pub(crate) scan_watch: bool,
    pub(crate) scan_stall: bool,
    // Continuations do not carry KEY on the wire.
    pub(crate) key_continuation: bool,
    pub(crate) striped_fec: bool,
    pub(crate) fec: FecTiming,
    generation: Option<u32>,
    next: Option<u32>,
    floor: Option<u32>,
    waiting_keyframe: bool,
    slots: VecDeque<Slot>,
    recovered: Vec<u32>,
    repair_cursor: Option<(u32, u16)>,
    deadline: u64,
}
impl Window {
    pub fn new(deadline: u64) -> Result<Self> {
        Assembly::new(deadline)?;
        Ok(Self {
            scan_watch: false,
            wifi: false,
            scan_stall: false,
            key_continuation: false,
            striped_fec: false,
            fec: FecTiming::default(),
            generation: None,
            next: None,
            floor: None,
            waiting_keyframe: true,
            slots: VecDeque::with_capacity(FRAMES),
            recovered: Vec::new(),
            repair_cursor: None,
            deadline,
        })
    }
    // Count only successfully transmitted explicit requests. A speculative
    // page or a folded ACK does not mean the unit needed a round trip.
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-client"), test))]
    pub(crate) fn note_nack(&mut self, ids: &[u32]) {
        for slot in &mut self.slots {
            let base = slot
                .header
                .sequence
                .wrapping_sub(u32::from(slot.header.part));
            if !slot.nacked
                && ids
                    .iter()
                    .any(|id| id.wrapping_sub(base) < u32::from(slot.header.parts))
            {
                slot.nacked = true;
            }
        }
    }
    pub(crate) fn assembling_key(&self) -> bool {
        self.slots.front().is_some_and(|s| s.header.keyframe)
    }
    pub fn needs_keyframe(&self) -> bool {
        self.waiting_keyframe && self.next.is_none()
    }
    pub fn require_keyframe(&mut self) {
        self.next = None;
        self.waiting_keyframe = true;
        self.slots.clear();
        self.repair_cursor = None;
    }
    // Only inspect a blocked head at an existing full NACK opportunity.
    // Neither a later slot nor an unobserved suffix proves a missing run.
    pub(crate) fn observe_burst(&mut self, now: u64, path: Option<(u64, u64)>) {
        let Some(slot) = self.slots.front_mut() else {
            return;
        };
        if Some(slot.header.frame) != self.next || slot.header.keyframe {
            return;
        }
        let Some(a) = slot.assembly.as_ref() else {
            return;
        };
        let end = slot.observed_end(now);
        if end.saturating_sub(slot.cursor) < BURST_PARTS
            || (slot.cursor..slot.cursor + BURST_PARTS).any(|p| a.fragment(p).is_some())
        {
            return;
        }
        let budget = burst_budget(path);
        if !slot.burst_seen {
            slot.burst_seen = true;
            log::info!(target:crate::diagnostics::TARGET,"video_burst parts_min={BURST_PARTS} path_us={path:?} budget_us={budget:?} relay_refreshes={}",crate::diagnostics::active_relay_refreshes());
        }
        if budget.is_none() {
            slot.burst_due = None;
        }
        if slot.burst_due.is_none() {
            slot.burst_due = budget
                .map(|b| now.saturating_add(b))
                .filter(|&due| due < slot.deadline);
        }
    }

    // A missing whole successor can strand an otherwise continuous
    // prefix. Apply bounded whole-unit reordering from evidence of that
    // gap. Never invent sequence numbers or shorten a key's life.
    fn scan_gap_deadline(&self) -> Option<u64> {
        if !(self.scan_watch || self.scan_stall) || self.key_continuation {
            return None;
        }
        let head = self.slots.front()?;
        let later = self.slots.get(1)?;
        if Some(head.header.frame) != self.next
            || head.header.keyframe
            || head.assembly.is_none()
            || head.cursor != head.seen_end
            || head.tail_due.is_some()
            || later.header.frame == head.header.frame.wrapping_add(1)
        {
            return None;
        }
        let grace = (head.deadline.saturating_sub(head.started) / 4).clamp(10_000, 25_000);
        // A closer but still non-adjacent arrival must not slide the timer.
        let first = self.slots.iter().skip(1).map(|s| s.started).min()?;
        Some(first.max(head.started).saturating_add(grace))
    }

    pub fn next_deadline_us(&self) -> Option<u64> {
        let frame = self.slots.iter().map(|s| s.deadline).min();
        // If the expected frame was not observed at all, there is no honest
        // sequence range to NACK. Allow bounded whole-frame reordering, then
        // recover a reference instead of waiting a long WAN frame budget.
        let gap = self
            .slots
            .front()
            .filter(|s| Some(s.header.frame) != self.next)
            .map(|s| {
                s.started.saturating_add(
                    (s.deadline.saturating_sub(s.started) / 4).clamp(10_000, 50_000),
                )
            });
        frame
            .into_iter()
            .chain(gap)
            .chain(self.scan_gap_deadline())
            .chain(self.slots.front().and_then(|s| s.burst_due))
            .min()
    }
    // Inspect only the blocked head on exceptional paths. If an entire
    // dependency is absent, its packet count and key flag are unknown.
    fn blocked_head(&self) -> Option<(bool, u16, usize)> {
        let slot = self.slots.front()?;
        if self.next != Some(slot.header.frame) {
            return None;
        }
        let missing = slot.assembly.as_ref().map_or(0, |a| {
            (slot.cursor..slot.header.parts)
                .filter(|&i| a.fragment(i).is_none())
                .count()
        });
        Some((slot.header.keyframe, slot.header.parts, missing))
    }
    fn trace_reset(&self, cause: &str, now: u64) {
        if log::log_enabled!(target:crate::diagnostics::TARGET,log::Level::Info) {
            let head = self.blocked_head();
            let oldest = self
                .slots
                .iter()
                .map(|s| now.saturating_sub(s.started))
                .max();
            let blocked = self
                .slots
                .front()
                .filter(|s| Some(s.header.frame) == self.next);
            log::info!(target:crate::diagnostics::TARGET,"video_window_reset cause={cause} units={} oldest_us={oldest:?} head_key={:?} head_parts={:?} absent_parts={:?} unconfirmed_tail={:?} head_nacked={:?} retained_lanes={:?} relay_refreshes={}",
                self.slots.len(),head.map(|v|v.0),head.map(|v|v.1),head.map(|v|v.2),
                blocked.map(|s|s.header.parts.saturating_sub(s.observed_end(now))),
                blocked.map(|s|s.nacked),blocked.map(|s|s.parity.len()),crate::diagnostics::active_relay_refreshes());
        }
    }
    pub fn expire(&mut self, now: u64) -> bool {
        if self.next_deadline_us().is_some_and(|d| now >= d) {
            let burst = self
                .slots
                .front()
                .and_then(|s| s.burst_due)
                .is_some_and(|due| due <= now);
            let scan = self.scan_gap_deadline().is_some_and(|due| due <= now);
            self.trace_reset(
                if burst {
                    "burst_deadline"
                } else if scan {
                    "scan_gap"
                } else {
                    "deadline"
                },
                now,
            );
            self.floor = self.next.or(self.floor);
            self.require_keyframe();
            true
        } else {
            false
        }
    }
    pub fn storage(&self) -> usize {
        self.slots.iter().map(Slot::storage).sum()
    }
    pub fn take_recovered(&mut self) -> impl Iterator<Item = u32> + '_ {
        self.recovered.drain(..)
    }
    pub fn push(&mut self, h: Header, payload: &[u8], now: u64) -> Result<()> {
        self.push_with_path(h, payload, now, || None)
    }

    pub(crate) fn push_with_path(
        &mut self,
        h: Header,
        payload: &[u8],
        now: u64,
        path: impl FnOnce() -> Option<(u64, u64)>,
    ) -> Result<()> {
        h.validate(payload.len())?;
        ensure!(
            matches!(h.channel, Channel::Video | Channel::Parity),
            "invalid reassembly channel"
        );
        if self
            .generation
            .is_some_and(|g| g != h.generation && !newer(h.generation, g))
        {
            return Ok(());
        }
        if self.generation != Some(h.generation) {
            self.require_keyframe();
            self.floor = None;
            self.generation = Some(h.generation);
        }
        self.expire(now);
        if h.channel == Channel::Parity {
            self.fec.received += 1;
        }
        if self.floor.is_some_and(|f| !newer(h.frame, f)) {
            self.fec.past_unit += u64::from(h.channel == Channel::Parity);
            return Ok(());
        }
        if self.next.is_none() {
            if !h.keyframe {
                return Ok(());
            }
            self.next = Some(h.frame);
        }
        let next = self.next.unwrap();
        if h.frame != next && !newer(h.frame, next) {
            return Ok(());
        }
        if h.frame.wrapping_sub(next) >= FRAMES as u32 || (h.keyframe && h.frame != next) {
            self.trace_reset(
                if h.keyframe {
                    "replacement_key"
                } else {
                    "window_limit"
                },
                now,
            );
            self.require_keyframe();
            if !h.keyframe {
                return Ok(());
            }
            self.next = Some(h.frame);
        }
        let index = if let Some(i) = self.slots.iter().position(|s| s.header.frame == h.frame) {
            i
        } else {
            ensure!(self.slots.len() < FRAMES, "reassembly slot bound");
            let offset = h.frame.wrapping_sub(self.next.unwrap());
            let i = self
                .slots
                .iter()
                .position(|s| s.header.frame.wrapping_sub(self.next.unwrap()) > offset)
                .unwrap_or(self.slots.len());
            let budget = if h.budget_10ms == 0 {
                self.deadline
            } else {
                u64::from(h.budget_10ms) * 10_000
            };
            self.slots.insert(
                i,
                Slot {
                    header: h,
                    deadline: now.saturating_add(budget),
                    started: now,
                    seen_end: 0,
                    gap_due: 0,
                    single_due: None,
                    tail_due: None,
                    burst_due: None,
                    burst_seen: false,
                    continued: false,
                    striped: None,
                    nacked: false,
                    fec_helped: false,
                    cursor: 0,
                    assembly: Some(Assembly::continuation(self.deadline)?),
                    complete: None,
                    parity: VecDeque::new(),
                },
            );
            // A scan notification alone is not loss. A contiguous successor
            // proves the missing suffix and permits the existing short grace.
            let fast_tail = self.scan_stall || (self.wifi && self.scan_watch);
            if i > 0 {
                self.slots[i - 1].observe_successor(h, now, fast_tail);
            }
            if let Some(next) = self.slots.get(i + 1).map(|s| s.header) {
                self.slots[i].observe_successor(next, now, fast_tail);
            }
            i
        };
        ensure!(
            self.slots[index].consistent(h),
            "inconsistent bounded access unit"
        );
        if h.budget_10ms > 0 {
            self.slots[index].deadline = self.slots[index]
                .deadline
                .min(now.saturating_add(u64::from(h.budget_10ms) * 10_000));
        }
        if self.slots[index].complete.is_some() {
            self.fec.past_unit += u64::from(h.channel == Channel::Parity);
            return Ok(());
        }
        let other = self.storage() - self.slots[index].storage();
        self.slots[index]
            .assembly
            .as_mut()
            .unwrap()
            .limit(ENCODED_BYTES.saturating_sub(other));
        let had_gap = self.slots[index].cursor < self.slots[index].seen_end;
        let result = self.insert(index, h, payload, now);
        if result.as_ref().is_err_and(|e| e.is::<StorageFull>()) || self.storage() > ENCODED_BYTES {
            self.trace_reset("storage_limit", now);
            self.require_keyframe();
            return Ok(());
        }
        result?;
        let slot = &mut self.slots[index];
        // A late hole can appear after the unit's initial reorder grace.
        // Allow 1 ms for data or up to 2 ms for observed parity on fast paths.
        // Never restart the clock on duplicates or progress in an open gap.
        let single = slot.seen_end == slot.header.parts
            && slot.single_due.is_none()
            && slot
                .assembly
                .as_ref()
                .is_some_and(|a| a.remaining_parts() == 1);
        let fresh = !had_gap && slot.assembly.is_some() && slot.cursor < slot.seen_end;
        if !fresh && !single {
            return Ok(());
        }
        let measured = path();
        if single {
            // All but one fragment received and the suffix actually observed.
            // Never infer an unsent tail, slide expiry or postpone an older hole.
            let grace = match measured {
                Some((rtt @ 1..=2000, jitter @ 0..=1000)) => (rtt + jitter).clamp(750, 2000),
                _ => 2000,
            };
            slot.single_due = Some(slot.started.saturating_add(grace));
        }
        if fresh {
            slot.gap_due = match measured {
                Some((rtt @ 1..=2_000, jitter @ 0..=1_000)) => now
                    .saturating_add(if !slot.header.keyframe && slot.awaiting_parity() {
                        (rtt + jitter + 500).min(2000)
                    } else {
                        rtt.min(1_000)
                    })
                    .min(slot.deadline.saturating_sub(4_000)),
                _ => 0,
            };
        }
        Ok(())
    }
    fn insert(&mut self, index: usize, h: Header, payload: &[u8], now: u64) -> Result<()> {
        let slot = &mut self.slots[index];
        let mut arrived_q = false;
        if h.channel == Channel::Video {
            slot.seen_end = slot.seen_end.max(h.part + 1);
            slot.append(h, payload, now)?;
        } else {
            let (lane, row) =
                crate::fec::Stripe::parse(payload, h.part, h.parts, self.striped_fec)?;
            let striped = payload[1] & crate::fec::STRIPED != 0;
            ensure!(
                *slot.striped.get_or_insert(striped) == striped,
                "mixed FEC layouts"
            );
            self.fec.striped_received += u64::from(striped);
            // Observed arrival order, including any network reordering.
            arrived_q = row == 1;
            if arrived_q && slot.seen_end.saturating_sub(lane.end()) >= crate::fec::GROUP {
                self.fec.crossed_q += 1;
            }
            self.fec.arrival_peak_us = self
                .fec
                .arrival_peak_us
                .max(now.saturating_sub(slot.started));
            slot.seen_end = slot.seen_end.max(lane.end());
            if slot.cursor >= lane.end() {
                return Ok(());
            }
            let i = if let Some(i) = slot.parity.iter().position(|p| p.header.part == h.part) {
                i
            } else {
                if slot.parity.len() == PARITY_GROUPS {
                    // A late row for a complete lane must not displace
                    // the very parity needed to finish a blocked unit.
                    let Some(a) = slot.assembly.as_ref() else {
                        return Ok(());
                    };
                    if (0..lane.count).all(|i| a.fragment(lane.start + i * lane.stride).is_some()) {
                        return Ok(());
                    }
                    let oldest = slot
                        .parity
                        .iter()
                        .position(|p| !p.covers(slot.cursor))
                        .unwrap_or(0);
                    slot.parity.remove(oldest);
                }
                slot.parity.push_back(Parity {
                    header: h,
                    lane,
                    rows: [None, None],
                });
                slot.parity.len() - 1
            };
            let rows = &mut slot.parity[i].rows;
            if let Some(previous) = &rows[row] {
                ensure!(previous[2..] == payload[2..], "conflicting FEC duplicate");
            } else {
                let mut symbol = payload.to_vec();
                symbol[1] = row as u8;
                rows[row] = Some(symbol);
            }
        }
        if !slot.parity.is_empty() {
            let before = self.recovered.len();
            slot.fix(now, &mut self.recovered)?;
            if self.recovered.len() > before {
                let fixed = (self.recovered.len() - before) as u64;
                if slot.striped == Some(true) {
                    self.fec.striped_fixed += fixed;
                }
                if !slot.nacked {
                    self.fec.fixed_before_nack += fixed;
                }
                // Count only repairs triggered by the arrival of Q itself.
                if arrived_q {
                    self.fec.fixed_on_q += (self.recovered.len() - before) as u64;
                }
                self.fec.recovery_peak_us = self
                    .fec
                    .recovery_peak_us
                    .max(now.saturating_sub(slot.started));
            }
        }
        Ok(())
    }
    pub fn ready(&mut self) -> Option<Complete> {
        self.ready_timed().map(|(unit, _)| unit)
    }
    pub(crate) fn ready_timed(&mut self) -> Option<(Complete, u64)> {
        let slot = self.slots.front()?;
        if Some(slot.header.frame) != self.next || slot.complete.is_none() {
            return None;
        }
        let mut slot = self.slots.pop_front().unwrap();
        if slot.fec_helped && !slot.nacked {
            self.fec.units_without_nack += 1;
        }
        self.floor = Some(slot.header.frame);
        self.next = Some(slot.header.frame.wrapping_add(1));
        if slot.header.keyframe {
            self.waiting_keyframe = false;
        }
        Some((
            Complete {
                header: Header {
                    channel: Channel::Video,
                    part: 0,
                    sequence: slot
                        .header
                        .sequence
                        .wrapping_sub(u32::from(slot.header.part)),
                    ..slot.header
                },
                bytes: slot.complete.take().unwrap(),
            },
            slot.started,
        ))
    }
    /// NACK only observed holes after a short reordering grace. No fabricated
    /// sequence numbers for an entirely unobserved frame or an unsent tail.
    pub fn next_repair_us(&self, last_nack: u64) -> Option<u64> {
        self.repair_wake(last_nack, || None)
    }
    pub(crate) fn repair_wake(
        &self,
        last_nack: u64,
        path: impl FnOnce() -> Option<(u64, u64)>,
    ) -> Option<u64> {
        let due = self.slots.iter().filter_map(Slot::repair_at).min()?;
        if last_nack == 0 {
            return Some(due);
        }
        // A NACK for the lost chain must not delay the first repair of its
        // replacement. Keep reorder grace and all normal repeat limits.
        if self.scan_stall
            && (self.assembling_key() || self.key_continuation)
            && self.slots.front().is_some_and(|h| {
                Some(h.header.frame) == self.next && !h.nacked && h.repair_at() == Some(due)
            })
        {
            return Some(due.max(last_nack.saturating_add(1_000)));
        }
        let measured = path();
        // A full page ended in the head unit, so falling to at most three
        // missing parts proves progress even if its first hole hasn't moved.
        // A short report consumes the cursor. Never guess an unseen tail.
        if let Some((rtt @ 2_001..=12_000, jitter @ 0..=2_000)) = measured {
            if let Some(head) = self.slots.front().filter(|s| {
                Some(s.header.frame) == self.next
                    && s.continued
                    && s.seen_end == s.header.parts
                    && self
                        .repair_cursor
                        .is_some_and(|(frame, _)| frame == s.header.frame)
                    && s.assembly
                        .as_ref()
                        .is_some_and(|a| (1..=CLOSING_PARTS).contains(&a.remaining_parts()))
            }) {
                let at = last_nack.saturating_add((rtt.div_ceil(2) + jitter).max(2_000));
                if head.repair_at().is_some_and(|t| t <= at)
                    && at.saturating_add(rtt + jitter * 2 + 3_000) < head.deadline
                {
                    return Some(due.max(at));
                }
            }
        }
        let continuation = match measured {
            Some((rtt @ 1..=1500, jitter @ 0..=500)) => Some((rtt + 2 * jitter).max(1000)),
            // Only page two of an observed hole run. It requests new parts,
            // so it need not wait for the full first repair round trip.
            Some((rtt @ 1501..=6000, jitter @ 0..=1000)) => {
                Some((rtt.div_ceil(2) + jitter).max(2000))
            }
            // Page two carries new holes. Advance it only if a full
            // measured flight can still finish inside the existing budget.
            Some((rtt @ 1501..=12_000, jitter @ 0..=3_000)) if self.wifi => {
                let interval = (rtt.div_ceil(2) + jitter).max(2_000);
                let finish = last_nack.saturating_add(interval + rtt + 2 * jitter + 3_000);
                self.slots
                    .front()
                    .filter(|s| {
                        Some(s.header.frame) == self.next
                            && !s.header.keyframe
                            && finish < s.deadline
                    })
                    .map(|_| interval)
            }
            _ => None,
        };
        if let Some(interval) = continuation {
            if let Some(head) = self
                .slots
                .front()
                .filter(|s| s.has_continuation(self.repair_cursor))
            {
                let earliest = last_nack.saturating_add(interval);
                if head.repair_at().is_some_and(|at| at <= earliest) {
                    return Some(due.max(earliest));
                }
            }
        }
        let interval = measured
            .filter(|(rtt, _)| *rtt > 0)
            .map_or(10_000, |(rtt, jitter)| {
                rtt.saturating_add(jitter.saturating_mul(2))
                    .clamp(4_000, 10_000)
            });
        Some(due.max(last_nack.saturating_add(interval)))
    }
    // A due repair wake must make progress even if expiry or recovery
    // removed the last hole. An unrelated ACK must not defer a first NACK.
    pub(crate) fn poll_repair(
        &mut self,
        now: u64,
        due: Option<u64>,
        last_check: &mut u64,
    ) -> ([u32; 8], u8) {
        let (missing, next) = self.page(now, self.repair_cursor);
        if missing.1 > 0 {
            if let Some(head) = self.slots.front_mut() {
                if self
                    .repair_cursor
                    .is_some_and(|(frame, _)| frame == head.header.frame)
                {
                    head.continued = true;
                }
            }
        }
        self.repair_cursor = next;
        if missing.1 > 0 || due.is_some_and(|at| at <= now) {
            *last_check = now;
        }
        missing
    }

    pub fn missing(&self, now: u64) -> ([u32; 8], u8) {
        self.page(now, None).0
    }

    // Keep the first known hole of the blocked dependency in every report.
    // Rotate the other entries within that unit so a lost reply cannot hide
    // parts 9..N. Never extrapolate an unobserved suffix.
    fn page(&self, now: u64, page: Option<(u32, u16)>) -> RepairPage {
        let mut out = [0; 8];
        let mut len = 0;
        for slot in &self.slots {
            if slot.repair_at().is_none_or(|due| now < due) {
                continue;
            }
            let Some(a) = &slot.assembly else {
                continue;
            };
            let base = slot
                .header
                .sequence
                .wrapping_sub(u32::from(slot.header.part));
            let end = slot.observed_end(now);
            if end <= slot.cursor {
                continue;
            }
            let start = page
                .filter(|&(frame, _)| frame == slot.header.frame)
                .map_or(slot.cursor, |(_, next)| next.clamp(slot.cursor, end));
            let after = slot.cursor + 1;
            let split = start.max(after);
            let first = len;
            for part in std::iter::once(slot.cursor)
                .chain(split..end)
                .chain(after..split)
            {
                if a.fragment(part).is_none() {
                    out[len] = base.wrapping_add(u32::from(part));
                    len += 1;
                    if len == 8 {
                        slot.prioritize_fec(a, base, &mut out[first..len]);
                        return ((out, 8), Some((slot.header.frame, part + 1)));
                    }
                }
            }
            slot.prioritize_fec(a, base, &mut out[first..len]);
        }
        ((out, len as u8), None)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn h(frame: u32, part: u16, keyframe: bool) -> Header {
        Header {
            channel: Channel::Video,
            keyframe,
            sequence: frame.wrapping_mul(3).wrapping_add(u32::from(part)),
            frame,
            part,
            parts: 3,
            timestamp_us: u64::from(frame),
            generation: 1,
            budget_10ms: 0,
        }
    }
    #[test]
    fn fec_first_order_unlocks_three_lanes_without_changing_the_nack_page() {
        let mut w = Window::new(100_000).unwrap();
        let base = u32::MAX - 5;
        let part = |i| Header {
            parts: 30,
            sequence: base.wrapping_add(u32::from(i)),
            ..h(1, i, true)
        };
        for i in 0..30 {
            if i % 10 >= 3 {
                w.push(part(i), b"x", 10).unwrap();
            }
        }
        let before = w.page(3000, None);
        for start in [0, 10, 20] {
            let header = Header {
                channel: Channel::Parity,
                ..part(start)
            };
            for row in 0..2 {
                let p = crate::fec::encode(10, row, 1, |_| b"x").unwrap();
                w.push(header, &p, 20).unwrap();
            }
        }
        let ((ids, count), next) = w.page(3000, None);
        assert_eq!((count, next), (8, Some((1, 22))));
        let mut expected = before.0 .0;
        expected.sort_unstable();
        let mut sorted = ids;
        sorted.sort_unstable();
        assert_eq!(sorted, expected);
        for (i, start) in [0, 10, 20].into_iter().enumerate() {
            assert_eq!(ids[i], part(start).sequence);
            w.push(part(start), b"x", 3100).unwrap();
        }
        assert_eq!(w.take_recovered().count(), 6);
        assert_eq!(w.ready().unwrap().bytes, vec![b'x'; 30]);
    }

    #[test]
    fn four_requested_originals_unlock_twelve_striped_losses() {
        let mut w = Window::new(100_000).unwrap();
        w.striped_fec = true;
        let part = |i| Header {
            parts: 40,
            ..h(1, i, true)
        };
        let losses = [0, 4, 8, 9, 10, 11, 13, 14, 15, 17, 18, 19];
        for i in 0..40 {
            if !losses.contains(&i) {
                w.push(part(i), b"x", 10).unwrap();
            }
        }
        for row in 0..2 {
            let mut symbol = crate::fec::encode(10, row, 1, |_| b"x").unwrap();
            symbol[1] |= crate::fec::STRIPED;
            for start in 0..4 {
                let header = Header {
                    channel: Channel::Parity,
                    ..part(start)
                };
                w.push(header, &symbol, 20).unwrap();
            }
        }
        let ((ids, count), next) = w.page(3000, None);
        assert_eq!((count, next), (8, Some((1, 15))));
        for (i, start) in [0, 9, 10, 11].into_iter().enumerate() {
            assert_eq!(ids[i], part(start).sequence);
            w.push(part(start), b"x", 3100).unwrap();
        }
        assert_eq!(w.fec.striped_fixed, 8);
        assert_eq!(w.ready().unwrap().bytes, vec![b'x'; 40]);
    }

    #[test]
    fn full_parity_store_protects_the_blocking_lane_without_growing() {
        let mut w = Window::new(100_000).unwrap();
        let part = |i| Header {
            parts: 100,
            ..h(1, i, true)
        };
        let parity = |i| Header {
            channel: Channel::Parity,
            ..part(i)
        };
        let p = crate::fec::encode(10, 0, 1, |_| b"x").unwrap();
        let q = crate::fec::encode(10, 1, 1, |_| b"x").unwrap();
        for i in (3..10).chain(80..90) {
            w.push(part(i), b"x", 1).unwrap();
        }
        w.push(parity(0), &q, 2).unwrap();
        for start in (0..80).step_by(10) {
            w.push(parity(start), &p, 3).unwrap();
        }
        assert_eq!(w.slots[0].parity.len(), PARITY_GROUPS);
        w.push(parity(80), &p, 4).unwrap();
        assert!(w.slots[0].parity.iter().any(|g| g.covers(10)));
        w.push(parity(90), &p, 5).unwrap();
        assert_eq!(w.slots[0].parity.len(), PARITY_GROUPS);
        assert!(w.slots[0].parity.iter().any(|g| g.covers(90)));
        w.push(part(0), b"x", 6).unwrap();
        assert_eq!(w.take_recovered().count(), 2);
        assert_eq!(w.slots[0].cursor, 10);
        for i in (10..80).chain(90..100) {
            w.push(part(i), b"x", 7).unwrap();
        }
        // A late datagram cannot recreate or evict state after completion.
        w.push(parity(90), &q, 8).unwrap();
        assert!(w.slots[0].parity.is_empty());
        assert_eq!(w.ready().unwrap().bytes, vec![b'x'; 100]);
        w.push(parity(90), &q, 9).unwrap();
        assert!(w.slots.is_empty());
    }

    #[test]
    fn striped_parity_never_mixes_layouts_or_counts_a_late_fix_as_early() {
        let mut w = Window::new(100_000).unwrap();
        let packet = |part| Header {
            parts: 20,
            ..h(1, part, true)
        };
        let row = Header {
            channel: Channel::Parity,
            ..packet(0)
        };
        let mut p = crate::fec::encode(10, 0, 1, |_| b"x").unwrap();
        p[1] |= crate::fec::STRIPED;
        assert!(w.push(row, &p, 10).is_err());
        w.striped_fec = true;
        w.push(row, &p, 11).unwrap();
        w.push(row, &p, 12).unwrap();
        assert!(w.slots[0].awaiting_parity());
        w.push(packet(0), b"x", 13).unwrap();
        assert!(!w.slots[0].awaiting_parity());
        p[4] ^= 1;
        assert!(w.push(row, &p, 14).is_err());
        p[1] = 0;
        assert!(w.push(row, &p, 15).is_err());
        w.note_nack(&[packet(2).sequence]);
        for i in 1..20 {
            if i != 2 {
                w.push(packet(i), b"x", 100).unwrap();
            }
        }
        assert_eq!(w.ready().unwrap().bytes, vec![b'x'; 20]);
        assert_eq!(w.fec.striped_fixed, 1);
        assert_eq!((w.fec.fixed_before_nack, w.fec.units_without_nack), (0, 0));
    }
    #[test]
    fn burst_expiry_is_bounded_and_cancelled_by_partial_progress() {
        let mut w = Window::new(100_000).unwrap();
        let path = Some((5000, 1000));
        for part in 0..3 {
            w.push(h(1, part, true), b"x", 0).unwrap();
        }
        w.ready().unwrap();
        let part = |p: u16| Header {
            parts: 40,
            ..h(2, p, false)
        };
        w.push(part(0), b"x", 10).unwrap();
        w.observe_burst(2100, path);
        assert_eq!(w.next_deadline_us(), Some(100010));
        w.push(part(18), b"x", 2500).unwrap();
        w.observe_burst(3000, None);
        assert_eq!(w.next_deadline_us(), Some(100010));
        w.observe_burst(4000, path);
        w.observe_burst(14000, path);
        assert_eq!(w.next_deadline_us(), Some(36000));
        // A newly reported slow path cancels an outstanding early deadline.
        w.observe_burst(14500, Some((40000, 1000)));
        assert_eq!(w.next_deadline_us(), Some(100010));
        w.observe_burst(14600, path);
        assert_eq!(w.next_deadline_us(), Some(46600));
        w.push(part(10), b"x", 15000).unwrap();
        w.observe_burst(16000, path);
        assert!(!w.expire(36000));
        assert_eq!(w.next_deadline_us(), Some(100010));
        for p in 1..10 {
            w.push(part(p), b"x", 37000).unwrap();
        }
        for p in 11..18 {
            w.push(part(p), b"x", 38000).unwrap();
        }
        w.push(part(39), b"x", 39000).unwrap();
        w.observe_burst(40000, path);
        assert!(w.expire(72000));
        assert!(w.needs_keyframe());
    }
    #[test]
    fn parity_progress_inside_burst_restores_original_deadline() {
        let mut w = Window::new(100_000).unwrap();
        for p in 0..3 {
            w.push(h(1, p, true), b"x", 0).unwrap();
        }
        w.ready().unwrap();
        // Leave the last sixteen fragments before the final packet missing.
        // Recover just the last hole, without advancing the head cursor.
        let last_group = crate::fec::GROUP * 2;
        let part = |p| Header {
            parts: last_group + 2,
            ..h(2, p, false)
        };
        for p in 0..=last_group - BURST_PARTS {
            w.push(part(p), b"x", 1).unwrap();
        }
        w.push(part(last_group + 1), b"x", 100).unwrap();
        let path = Some((5000, 1000));
        w.observe_burst(3000, path);
        assert_eq!(w.next_deadline_us(), Some(35000));
        let parity = Header {
            channel: Channel::Parity,
            ..part(last_group)
        };
        let bytes = crate::fec::encode(2, 0, 1, |_| b"x").unwrap();
        w.push(parity, &bytes, 4000).unwrap();
        assert_eq!(w.take_recovered().next(), Some(parity.sequence));
        w.observe_burst(14000, path);
        assert_eq!(w.next_deadline_us(), Some(100001));
        assert!(!w.expire(35000));
        assert!(!w.needs_keyframe());
    }
    #[test]
    fn burst_requires_fresh_low_delay_and_preserves_keyframes() {
        assert_eq!(burst_budget(None), None);
        assert_eq!(burst_budget(Some((0, 0))), None);
        assert_eq!(burst_budget(Some((12001, 0))), None);
        assert_eq!(burst_budget(Some((1, 4001))), None);
        assert_eq!(burst_budget(Some((12000, 4000))), Some(64000));
        let mut w = Window::new(100_000).unwrap();
        w.push(
            Header {
                parts: 20,
                ..h(1, 19, true)
            },
            b"x",
            1,
        )
        .unwrap();
        w.observe_burst(3000, Some((1000, 0)));
        assert_eq!(w.next_deadline_us(), Some(100001));
    }
    #[test]
    fn reset_diagnostics_distinguish_partial_and_unobserved_dependencies() {
        let mut w = Window::new(10_000).unwrap();
        assert_eq!(w.blocked_head(), None);
        w.push(h(1, 0, true), b"a", 0).unwrap();
        w.push(h(1, 2, true), b"c", 1).unwrap();
        assert_eq!(w.blocked_head(), Some((true, 3, 1)));
        w.push(h(1, 1, true), b"b", 2).unwrap();
        assert_eq!(w.blocked_head(), Some((true, 3, 0)));
        assert!(w.ready().is_some());
        w.push(h(3, 0, false), b"d", 3).unwrap();
        assert_eq!(w.blocked_head(), None);
    }
    #[test]
    fn reordered_next_frames_wait_only_for_their_reference_then_drain_immediately() {
        let mut w = Window::new(10_000).unwrap();
        w.push(h(1, 0, true), b"a", 0).unwrap();
        for part in 0..3 {
            w.push(h(2, part, false), b"p", 100).unwrap();
        }
        assert!(w.ready().is_none());
        assert!(!w.needs_keyframe());
        w.push(h(1, 2, true), b"c", 200).unwrap();
        w.push(h(1, 1, true), b"b", 300).unwrap();
        let (key, started) = w.ready_timed().unwrap();
        assert_eq!(started, 0);
        assert_eq!((key.header.frame, key.bytes), (1, b"abc".to_vec()));
        let (p, started) = w.ready_timed().unwrap();
        assert_eq!(started, 100);
        assert_eq!(
            (p.header.frame, p.header.timestamp_us, p.bytes),
            (2, 2, b"ppp".to_vec())
        );
        assert!(w.ready().is_none());
        assert_eq!(w.storage(), 0);
        assert!(!w.needs_keyframe());
        w.push(h(1, 0, true), b"old", 400).unwrap();
        assert!(w.ready().is_none());
    }
    #[test]
    fn expiry_generation_window_overflow_and_metadata_keep_reference_safety() {
        assert!(Window::new(0).is_err());
        let mut w = Window::new(1000).unwrap();
        w.push(h(1, 0, false), b"p", 0).unwrap();
        assert!(w.needs_keyframe());
        w.push(h(1, 0, true), b"a", 1).unwrap();
        assert!(!w.expire(1000));
        assert!(w.expire(1001));
        assert!(w.needs_keyframe());
        w.push(h(1, 1, true), b"late", 1002).unwrap();
        assert!(w.needs_keyframe());
        let idr = Header {
            parts: 1,
            part: 0,
            ..h(2, 0, true)
        };
        w.push(idr, b"idr", 2000).unwrap();
        assert!(w.ready().is_some());
        w.push(
            Header {
                generation: 2,
                frame: 0,
                sequence: 0,
                keyframe: false,
                ..idr
            },
            b"new p",
            2001,
        )
        .unwrap();
        assert!(w.needs_keyframe());
        w.push(idr, b"old", 2002).unwrap();
        assert!(w.ready().is_none());
        w.push(
            Header {
                generation: 2,
                frame: 1,
                sequence: 3,
                ..idr
            },
            b"new",
            2003,
        )
        .unwrap();
        assert!(w.ready().is_some());
        w.push(
            Header {
                generation: 2,
                ..h(20, 0, false)
            },
            b"far",
            2004,
        )
        .unwrap();
        assert!(w.needs_keyframe());
        w.push(
            Header {
                generation: 2,
                ..h(21, 0, true)
            },
            b"a",
            2005,
        )
        .unwrap();
        assert!(w
            .push(
                Header {
                    generation: 2,
                    timestamp_us: 99,
                    ..h(21, 1, true)
                },
                b"bad",
                2006
            )
            .is_err());
    }
    #[test]
    fn fec_timing_distinguishes_open_and_retired_units() {
        let mut w = Window::new(100_000).unwrap();
        let p = Header {
            channel: Channel::Parity,
            ..h(1, 0, true)
        };
        let row = crate::fec::encode(3, 0, 1, |_| b"x").unwrap();
        w.push(h(1, 0, true), b"x", 10).unwrap();
        w.push(h(1, 2, true), b"x", 20).unwrap();
        w.push(p, &row, 710).unwrap();
        w.push(p, &row, 810).unwrap();
        assert_eq!(w.ready().unwrap().bytes, b"xxx");
        w.push(p, &row, 2010).unwrap();
        assert_eq!((w.fec.received, w.fec.past_unit), (3, 2));
        assert_eq!((w.fec.arrival_peak_us, w.fec.recovery_peak_us), (700, 700));
    }

    #[test]
    fn parity_before_data_repairs_two_losses_and_records_only_real_recovered_sequences() {
        let mut w = Window::new(10_000).unwrap();
        let key = h(1, 0, true);
        let data = [&b"aaa"[..], &b"b"[..], &b"cc"[..]];
        let parity = Header {
            channel: Channel::Parity,
            ..key
        };
        for row in 0..2 {
            let p = crate::fec::encode(3, row, 3, |i| data[i as usize]).unwrap();
            w.push(parity, &p, 0).unwrap();
        }
        assert!(w.ready().is_none());
        w.push(h(1, 1, true), data[1], 1).unwrap();
        assert_eq!(w.take_recovered().collect::<Vec<_>>(), vec![3, 5]);
        assert_eq!(w.ready().unwrap().bytes, b"aaabcc");
    }
    #[test]
    fn parity_can_close_a_late_gap_before_feedback_without_holding_output() {
        let mut w = Window::new(100_000).unwrap();
        for part in 0..3 {
            w.push(h(1, part, true), b"x", 0).unwrap();
        }
        assert!(w.ready().is_some());
        let parity = Header {
            channel: Channel::Parity,
            ..h(2, 0, false)
        };
        let row = |i| crate::fec::encode(3, i, 1, |_| b"x").unwrap();
        w.push(h(2, 0, false), b"x", 1000).unwrap();
        w.push_with_path(parity, &row(0), 5000, || Some((900, 200)))
            .unwrap();
        assert_eq!(w.next_repair_us(0), Some(6600));
        assert_eq!(w.missing(6000).1, 0);
        w.push(parity, &row(1), 6001).unwrap();
        assert_eq!(w.ready().unwrap().bytes, b"xxx");
        // Parity first already proves the gap. A late data packet cannot
        // postpone an outstanding request.
        let parity = Header {
            channel: Channel::Parity,
            ..h(3, 0, false)
        };
        w.push(parity, &row(0), 7000).unwrap();
        w.push_with_path(h(3, 2, false), b"x", 11000, || Some((900, 200)))
            .unwrap();
        assert_eq!(w.next_repair_us(0), Some(9000));
        w.push(parity, &row(1), 11001).unwrap();
        assert_eq!(w.ready().unwrap().bytes, b"xxx");
        assert_eq!(w.next_repair_us(0), None);
    }
    #[test]
    fn measured_single_hole_repairs_early_but_never_guesses_tail() {
        for (path, due) in [
            (Some((600, 100)), 750),
            (Some((1200, 100)), 1300),
            (None, 2000),
            (Some((8000, 200)), 2000),
        ] {
            let mut w = Window::new(100_000).unwrap();
            w.push(h(1, 0, true), b"a", 0).unwrap();
            assert!(w.next_repair_us(0).is_none());
            w.push_with_path(h(1, 2, true), b"c", 100, || path).unwrap();
            assert_eq!(w.next_repair_us(0), Some(due));
            assert_eq!(w.missing(due - 1).1, 0);
            assert_eq!(w.missing(due).1, 1);
            w.push(h(1, 1, true), b"b", due).unwrap();
            assert!(w.ready().is_some());
        }
    }
    #[test]
    fn late_gap_grace_applies_to_ack_and_timer_without_delaying_output() {
        let mut w = Window::new(100_000).unwrap();
        w.push(h(1, 0, true), b"a", 0).unwrap();
        w.push_with_path(h(1, 2, true), b"c", 5000, || Some((1500, 300)))
            .unwrap();
        w.push_with_path(h(1, 2, true), b"c", 5500, || panic!("duplicate"))
            .unwrap();
        assert_eq!(w.next_repair_us(0), Some(6000));
        assert_eq!(w.poll_repair(5999, Some(6000), &mut 0).1, 0);
        assert_eq!(w.missing(6000).1, 1);
        w.push(h(1, 1, true), b"b", 6000).unwrap();
        assert_eq!(w.ready().unwrap().bytes, b"abc");
        assert_eq!(w.next_repair_us(0), None);
    }
    #[test]
    fn observed_tail_cannot_preempt_a_new_interior_gap() {
        let mut w = Window::new(100_000).unwrap();
        w.push(h(1, 0, true), b"a", 0).unwrap();
        w.push(h(2, 0, false), b"d", 1000).unwrap();
        assert_eq!(w.next_repair_us(0), Some(3000));
        w.push_with_path(h(1, 2, true), b"c", 2600, || Some((1000, 0)))
            .unwrap();
        assert_eq!(w.next_repair_us(0), Some(3600));
        assert_eq!(w.missing(3000).1, 0);
        assert_eq!(w.missing(3600).1, 1);
    }
    #[test]
    fn reorder_grace_preserves_deadlines_and_unknown_paths() {
        for (path, due) in [
            (None, 2000),
            (Some((0, 0)), 2000),
            (Some((2001, 0)), 2000),
            (Some((500, 1001)), 2000),
            (Some((500, 0)), 6000),
        ] {
            let mut w = Window::new(10_000).unwrap();
            w.push(h(1, 0, true), b"a", 0).unwrap();
            w.push_with_path(h(1, 2, true), b"c", 5800, || path)
                .unwrap();
            assert_eq!(w.next_repair_us(0), Some(due));
            w.push(h(1, 1, true), b"b", 5900).unwrap();
            assert_eq!(w.ready().unwrap().bytes, b"abc");
        }
    }
    #[test]
    fn nacks_are_bounded_reorder_tolerant_and_wrap_safe() {
        let mut w = Window::new(10_000).unwrap();
        let header = Header {
            sequence: 0,
            frame: u32::MAX,
            part: 1,
            ..h(1, 1, true)
        };
        w.push(header, b"b", 0).unwrap();
        assert_eq!(w.missing(1999).1, 0);
        let (missing, len) = w.missing(2000);
        assert_eq!((missing[0], len), (u32::MAX, 1));
        assert!(w
            .push(
                Header {
                    sequence: 1,
                    timestamp_us: 42,
                    ..header
                },
                b"bad",
                2001
            )
            .is_err());
        w.require_keyframe();
        assert!(w.needs_keyframe());
        assert_eq!(w.storage(), 0);
    }
    #[test]
    fn burst_reports_cover_wrapping_holes_and_keep_the_head() {
        let mut w = Window::new(100_000).unwrap();
        let header = Header {
            sequence: 10,
            part: 18,
            parts: 20,
            ..h(1, 1, true)
        };
        w.push(header, b"x", 10).unwrap();
        let mut last = 0;
        let mut seen = std::collections::BTreeSet::new();
        for now in [2100, 6100, 10100] {
            let (page, n) = w.poll_repair(now, None, &mut last);
            assert_eq!(n, 8);
            assert_eq!(page[0], 10u32.wrapping_sub(18));
            assert_eq!(
                page.iter().collect::<std::collections::BTreeSet<_>>().len(),
                8
            );
            seen.extend(page);
        }
        assert_eq!(seen.len(), 18);
        assert!(!seen.contains(&11));
        assert_eq!(w.repair_wake(last, || Some((2000, 500))), Some(last + 4000));
        assert_eq!(
            w.repair_wake(last, || Some((30000, 500))),
            Some(last + 10000)
        );
        w.require_keyframe();
        assert_eq!(w.repair_cursor, None);
    }
    #[test]
    fn three_remaining_parts_advance_once_even_if_the_first_hole_is_stationary() {
        let mut w = Window::new(100_000).unwrap();
        let part = |i| Header {
            parts: 19,
            ..h(1, i, true)
        };
        w.push(part(18), b"x", 10).unwrap();
        let deadline = w.next_deadline_us();
        let mut last = 0;
        for now in [2100, 5100] {
            assert_eq!(w.poll_repair(now, None, &mut last).1, 8);
        }
        let path = || Some((5000, 500));
        for i in 1..15 {
            w.push(part(i), b"x", 6000).unwrap();
        }
        assert_eq!(w.repair_wake(last, path), Some(11100)); // Four left.
        w.push(part(15), b"x", 6100).unwrap();
        assert_eq!(w.repair_wake(last, || Some((5000, 2100))), Some(14300));
        assert_eq!(w.repair_wake(last, path), Some(8100));
        let (page, n) = w.poll_repair(8100, Some(8100), &mut last);
        assert_eq!(&page[..usize::from(n)], &[3, 19, 20]);
        assert_eq!(w.repair_wake(last, path), Some(14100));
        assert_eq!(w.next_deadline_us(), deadline);
    }

    #[test]
    fn final_hole_after_a_paged_burst_advances_once_without_extending_expiry() {
        let mut w = Window::new(100_000).unwrap();
        for i in 0..3 {
            w.push(h(1, i, true), b"x", 0).unwrap();
        }
        w.ready().unwrap();
        let part = |i| Header {
            parts: 19,
            sequence: 100 + u32::from(i),
            ..h(2, i, false)
        };
        w.push(part(18), b"x", 10).unwrap();
        let deadline = w.next_deadline_us();
        let mut last = 0;
        for now in [2100, 5100] {
            assert_eq!(w.poll_repair(now, None, &mut last).1, 8);
        }
        let path = || Some((5000, 500));
        assert_eq!(w.repair_wake(last, path), Some(11100));
        for i in 0..17 {
            w.push(part(i), b"x", 6200).unwrap();
        }
        assert_eq!(w.repair_wake(last, || None), Some(15100));
        assert_eq!(w.repair_wake(last, path), Some(8100));
        let (page, n) = w.poll_repair(8100, Some(8100), &mut last);
        assert_eq!((page[0], n), (117, 1));
        assert_eq!(w.repair_wake(last, path), Some(14100));
        assert_eq!(w.next_deadline_us(), deadline);
        w.push(part(17), b"x", 9000).unwrap();
        assert!(w.ready().is_some());
        assert_eq!(w.repair_wake(last, path), None);
    }

    #[test]
    fn jitter_bounded_continuation_advances_only_the_observed_head_once() {
        let mut w = Window::new(100_000).unwrap();
        for i in 0..3 {
            w.push(h(1, i, true), b"x", 0).unwrap();
        }
        w.ready().unwrap();
        w.push(
            Header {
                parts: 30,
                sequence: 118,
                ..h(2, 18, false)
            },
            b"x",
            10,
        )
        .unwrap();
        let mut last = 0;
        assert_eq!(w.poll_repair(2100, None, &mut last).1, 8);
        let deadline = w.next_deadline_us();
        assert_eq!(w.repair_wake(last, || Some((6001, 500))), Some(last + 7001));
        w.wifi = true;
        assert_eq!(
            w.repair_wake(last, || Some((7000, 1500))),
            Some(last + 5000)
        );
        assert_eq!(w.repair_wake(90_000, || Some((7000, 1500))), Some(100_000));
        assert_eq!(
            w.repair_wake(last, || Some((7000, 3001))),
            Some(last + 10_000)
        );
        w.wifi = false;
        assert_eq!(
            w.repair_wake(last, || Some((3800, 1001))),
            Some(last + 5802)
        );
        let path = || Some((3800, 600));
        assert_eq!(w.repair_wake(last, path), Some(4600));
        assert_eq!(
            w.poll_repair(4600, Some(4600), &mut last).0,
            [100, 108, 109, 110, 111, 112, 113, 114]
        );
        assert_eq!(w.repair_wake(last, path), Some(9600));
        assert_eq!(w.next_deadline_us(), deadline);
    }

    #[test]
    fn fast_continuation_is_once_per_head_and_requires_an_observed_ninth_hole() {
        let mut w = Window::new(100_000).unwrap();
        let packet = |part| Header {
            sequence: 100 + u32::from(part),
            parts: 30,
            ..h(1, part, true)
        };
        w.push(packet(18), b"x", 10).unwrap();
        let mut last = 0;
        assert_eq!(w.poll_repair(2100, None, &mut last).1, 8);
        let fast = || Some((500, 100));
        assert_eq!(w.repair_wake(last, fast), Some(3100));
        assert_eq!(w.repair_wake(last, || Some((1500, 500))), Some(4600));
        assert_eq!(w.repair_wake(last, || Some((500, 501))), Some(6100));
        assert_eq!(w.repair_wake(last, || None), Some(12100));
        let (page, n) = w.poll_repair(3100, Some(3100), &mut last);
        assert_eq!(n, 8);
        assert_eq!(page, [100, 108, 109, 110, 111, 112, 113, 114]);
        assert_eq!(w.repair_wake(last, fast), Some(7100));
        w.require_keyframe();
        w.push(packet(8), b"x", 4000).unwrap();
        assert_eq!(w.poll_repair(6100, None, &mut last).1, 8);
        assert_eq!(w.repair_wake(last, fast), Some(10100));
    }
    #[test]
    fn empty_repair_wake_advances_timer_but_plain_ack_does_not() {
        let mut w = Window::new(100_000).unwrap();
        let mut last = 0;
        w.push(h(1, 1, true), b"b", 100).unwrap();
        let due = w.next_repair_us(last);
        assert_eq!(due, Some(2100));
        assert_eq!(w.poll_repair(1000, due, &mut last).1, 0);
        assert_eq!(last, 0);
        w.push(h(1, 0, true), b"a", 2000).unwrap();
        assert_eq!(w.poll_repair(2100, due, &mut last).1, 0);
        assert_eq!(last, 2100);
        w.push(h(2, 0, false), b"d", 3000).unwrap();
        assert_eq!(w.next_repair_us(last), Some(12_100));
        assert_eq!(w.poll_repair(6000, None, &mut last).1, 1);
        assert_eq!(w.next_repair_us(last), Some(16_000));
    }

    #[test]
    fn scan_missing_successor_expires_only_a_stranded_delta_prefix() {
        let mut w = Window::new(100_000).unwrap();
        w.push(
            Header {
                parts: 1,
                ..h(0, 0, true)
            },
            b"k",
            0,
        )
        .unwrap();
        w.ready().unwrap();
        w.push(h(1, 0, false), b"a", 1_000).unwrap();
        w.push(h(3, 0, false), b"g", 10_000).unwrap();
        assert_eq!(w.next_deadline_us(), Some(101_000));
        w.scan_watch = true;
        w.key_continuation = true;
        assert_eq!(w.next_deadline_us(), Some(101_000));
        w.key_continuation = false;
        assert_eq!(w.next_deadline_us(), Some(35_000));
        assert_eq!(w.missing(34_999).1, 0);
        assert!(!w.expire(34_999));
        assert!(w.expire(35_000));
        assert!(w.needs_keyframe());
    }

    #[test]
    fn scan_across_units_needs_a_whole_gap_and_never_extends_it() {
        let mut w = Window::new(100_000).unwrap();
        w.scan_watch = true;
        w.push(
            Header {
                parts: 1,
                ..h(0, 0, true)
            },
            b"k",
            0,
        )
        .unwrap();
        w.ready().unwrap();
        w.push(h(1, 0, false), b"a", 500).unwrap();
        assert_eq!(w.next_deadline_us(), Some(100_500));
        w.push(h(4, 0, false), b"j", 4_000).unwrap();
        w.push(h(3, 0, false), b"g", 20_000).unwrap();
        assert_eq!(w.next_deadline_us(), Some(29_000));
        assert_eq!(w.missing(21_000).1, 0);
        w.push(h(2, 0, false), b"d", 22_000).unwrap();
        assert_eq!(w.next_deadline_us(), Some(100_500));
        assert_eq!(w.missing(23_999).0[0], 10);
        assert_eq!(w.missing(24_000).0[0], 4);
    }

    #[test]
    fn scan_reordering_restores_normal_deadline_and_requires_sequence_proof() {
        for seq in [6, 42] {
            let mut w = Window::new(100_000).unwrap();
            w.scan_stall = true;
            w.push(
                Header {
                    parts: 1,
                    ..h(0, 0, true)
                },
                b"k",
                0,
            )
            .unwrap();
            w.ready().unwrap();
            w.push(h(1, 0, false), b"a", 1_000).unwrap();
            w.push(h(3, 0, false), b"g", 10_000).unwrap();
            assert_eq!(w.next_deadline_us(), Some(35_000));
            w.push(
                Header {
                    sequence: seq,
                    ..h(2, 0, false)
                },
                b"d",
                14_000,
            )
            .unwrap();
            assert_eq!(w.next_deadline_us(), Some(101_000));
            assert_eq!(w.missing(14_999).1, 0);
            assert_eq!(w.missing(15_000).1, if seq == 6 { 4 } else { 0 });
        }
    }

    #[test]
    fn scan_key_first_repair_keeps_grace_and_normal_repeat_limit() {
        for continuation in [false, true] {
            let mut w = Window::new(100_000).unwrap();
            if continuation {
                w.push(
                    Header {
                        parts: 1,
                        ..h(0, 0, true)
                    },
                    b"k",
                    0,
                )
                .unwrap();
                w.ready().unwrap();
            }
            w.scan_stall = true;
            w.key_continuation = continuation;
            w.push(h(1, 0, !continuation), b"a", 100).unwrap();
            w.push(h(3, 0, false), b"g", 200).unwrap();
            assert_eq!(w.next_deadline_us(), Some(100_100));
            assert_eq!(w.next_repair_us(500), None);
            w.push(h(1, 2, !continuation), b"c", 1_100).unwrap();
            assert_eq!(w.next_repair_us(1_000), Some(2_100));
            assert_eq!(w.missing(2_099).1, 0);
            assert_eq!(w.missing(2_100).0[0], 4);
            w.note_nack(&[4]);
            assert_eq!(w.next_repair_us(2_100), Some(12_100));
        }
    }

    #[test]
    fn scan_grace_requires_wifi_and_a_confirmed_tail() {
        for (wifi, scan, grace) in [(true, true, 1000), (true, false, 2000), (false, true, 2000)] {
            let mut w = Window::new(100_000).unwrap();
            w.wifi = wifi;
            w.scan_watch = scan;
            w.push(h(1, 0, true), b"a", 0).unwrap();
            w.push(h(1, 1, true), b"b", 200).unwrap();
            assert_eq!(w.next_repair_us(0), None);
            w.push(h(2, 0, false), b"d", 5000).unwrap();
            assert_eq!(w.next_repair_us(0), Some(5000 + grace));
            assert_eq!(w.missing(4999 + grace).1, 0);
            assert_eq!(w.missing(5000 + grace).1, 1);
        }
    }

    #[test]
    fn wan_tail_requires_contiguous_successor_and_reorder_grace() {
        let mut w = Window::new(100_000).unwrap();
        let first = h(u32::MAX, 0, true);
        w.push(first, b"a", 0).unwrap();
        w.push(h(u32::MAX, 1, true), b"b", 500).unwrap();
        assert_eq!(w.next_repair_us(0), None);
        w.push(h(0, 0, false), b"d", 16_000).unwrap();
        assert_eq!(w.next_repair_us(0), Some(18_000));
        assert_eq!(w.missing(17_999).1, 0);
        let (seq, len) = w.missing(18_000);
        assert_eq!((seq[0], len), (u32::MAX, 1));
        assert_eq!(w.next_repair_us(18_000), Some(28_000));
        w.push(h(u32::MAX, 2, true), b"c", 62_000).unwrap();
        assert_eq!(w.next_repair_us(18_000), None);
        assert_eq!(w.ready().unwrap().bytes, b"abc");
        assert!(!w.needs_keyframe());
    }

    #[test]
    fn wan_tail_never_guesses_across_discontinuities() {
        for next in [
            h(3, 0, false),
            Header {
                sequence: 42,
                ..h(2, 0, false)
            },
            Header {
                generation: 2,
                ..h(2, 0, false)
            },
        ] {
            let mut w = Window::new(100_000).unwrap();
            w.push(h(1, 0, true), b"a", 0).unwrap();
            w.push(next, b"b", 10_000).unwrap();
            assert_eq!(w.next_repair_us(0), None);
            assert_eq!(w.missing(20_000).1, 0);
        }
        let mut w = Window::new(100_000).unwrap();
        w.push(h(1, 0, true), b"a", 0).unwrap();
        w.push(h(3, 0, false), b"g", 1_000).unwrap();
        w.push(h(2, 0, false), b"d", 1_500).unwrap();
        assert_eq!(&w.missing(3_500).0[..4], &[4, 5, 7, 8]);
        w.require_keyframe();
        assert_eq!(w.next_repair_us(0), None);
    }

    #[test]
    fn aggregate_capacity_is_bounded_even_for_large_advertised_frames() {
        let mut w = Window::new(100_000).unwrap();
        for frame in 0..4 {
            let header = Header {
                parts: crate::protocol::MAX_PARTS as u16,
                sequence: frame * crate::protocol::MAX_PARTS as u32,
                ..h(frame, 0, frame == 0)
            };
            w.push(header, &[1; crate::protocol::MAX_PAYLOAD], 0)
                .unwrap();
            assert!(w.storage() <= ENCODED_BYTES);
        }
        assert!(w.slots.len() <= FRAMES);
    }
    #[test]
    fn changing_packet_ttl_can_only_shorten_the_original_receiver_deadline() {
        let mut w = Window::new(100_000).unwrap();
        w.push(
            Header {
                budget_10ms: 10,
                ..h(1, 0, true)
            },
            b"a",
            0,
        )
        .unwrap();
        w.push(
            Header {
                budget_10ms: 2,
                ..h(1, 1, true)
            },
            b"b",
            10_000,
        )
        .unwrap();
        assert_eq!(w.next_deadline_us(), Some(30_000));
        w.push(
            Header {
                budget_10ms: 100,
                ..h(1, 0, true)
            },
            b"a",
            20_000,
        )
        .unwrap();
        assert_eq!(w.next_deadline_us(), Some(30_000));
        assert!(w.expire(30_000));
    }
    #[test]
    fn frame_wrap_preserves_decoding_order_without_waiting_for_a_new_keyframe() {
        let mut w = Window::new(10_000).unwrap();
        for part in 0..3 {
            w.push(h(u32::MAX, part, true), b"i", 0).unwrap();
        }
        assert_eq!(w.ready().unwrap().header.frame, u32::MAX);
        for part in [2, 0, 1] {
            w.push(h(0, part, false), b"p", 1).unwrap();
        }
        assert_eq!(w.ready().unwrap().header.frame, 0);
        assert!(!w.needs_keyframe());
    }
    #[test]
    fn decoder_rejection_does_not_skip_the_immediately_following_idr() {
        let mut w = Window::new(10_000).unwrap();
        let first = Header {
            parts: 1,
            ..h(5, 0, true)
        };
        w.push(first, b"first", 0).unwrap();
        assert_eq!(w.ready().unwrap().header.frame, 5);
        w.require_keyframe();
        assert!(w.needs_keyframe());
        w.push(
            Header {
                parts: 1,
                ..h(6, 0, true)
            },
            b"recover",
            1,
        )
        .unwrap();
        assert_eq!(w.ready().unwrap().bytes, b"recover");
        assert!(!w.needs_keyframe());
    }
    #[test]
    fn high_refresh_wan_reordering_uses_frame_slots_without_preallocating_frame_surfaces() {
        let mut w = Window::new(200_000).unwrap();
        w.push(h(0, 0, true), b"i", 0).unwrap();
        for frame in 1..13 {
            for part in 0..3 {
                w.push(h(frame, part, false), b"p", u64::from(frame) * 1000)
                    .unwrap();
            }
        }
        assert!(w.ready().is_none());
        assert!(!w.needs_keyframe());
        assert!(w.storage() < 1000);
        w.push(h(0, 1, true), b"d", 100_000).unwrap();
        w.push(h(0, 2, true), b"r", 100_001).unwrap();
        for frame in 0..13 {
            assert_eq!(w.ready().unwrap().header.frame, frame);
        }
        assert_eq!(w.storage(), 0);
    }
    #[test]
    fn an_entirely_unobserved_reference_has_a_short_bounded_gap_grace() {
        let mut w = Window::new(200_000).unwrap();
        w.push(
            Header {
                parts: 1,
                ..h(0, 0, true)
            },
            b"i",
            0,
        )
        .unwrap();
        assert!(w.ready().is_some());
        w.push(
            Header {
                parts: 1,
                ..h(2, 0, false)
            },
            b"p",
            1000,
        )
        .unwrap();
        assert_eq!(w.next_deadline_us(), Some(51_000));
        assert!(!w.expire(50_999));
        assert!(w.expire(51_000));
        assert!(w.needs_keyframe());
    }
}
