//! Bounded, deadline-aware selective recovery. Parity and retries retain
//! the original video sequence; neither invents an RTT sample.
pub use crate::fec::{GROUP, OVERHEAD};
use crate::{
    protocol::{Channel, Header, MAX_DATAGRAM, MAX_FRAME, MAX_PAYLOAD},
    recovery::Ack,
};
use anyhow::{ensure, Result};
use std::collections::VecDeque;
pub struct Sending {
    pub queued_at_us: u64,
    pub bytes: Vec<u8>,
    pub header: Header,
    pub offset: usize,
    pub ends: Vec<usize>,
    pub retry_bits: Vec<u64>,
    pub parity_rows: u8,
}
impl Sending {
    pub fn expires(&self) -> u64 {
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
    fn mark_retry(&mut self, i: u16) {
        if self.retry_bits.is_empty() {
            self.retry_bits
                .resize(usize::from(self.header.parts).div_ceil(64), 0);
        }
        self.retry_bits[usize::from(i) / 64] |= 1u64 << (i % 64);
    }
    fn sequence(&self, i: u16) -> u32 {
        self.header
            .sequence
            .wrapping_sub(u32::from(self.header.part - 1 - i))
    }

    // An untruncated report about a completed unit, with ACK evidence
    // through its end. These are the last *reported* holes, not proof
    // that every other original arrived. Never infer a missing suffix.
    fn closing(&self, request: &Request<'_>) -> bool {
        let Some((&first, rest)) = request.missing.split_first() else {
            return false;
        };
        let start = self.sequence(0);
        let within = |id: u32| id.wrapping_sub(start) < u32::from(self.header.parts);
        rest.len() < 7
            && within(first)
            && request.ack.newest.is_some_and(|id| {
                id == self.header.sequence || crate::protocol::newer(id, self.header.sequence)
            })
            && rest.iter().filter(|&&id| within(id)).count()
                < usize::from(crate::reassembly::CLOSING_PARTS)
    }
}
pub struct Request<'a> {
    pub ack: Ack,
    pub missing: &'a [u32],
    pub now: u64,
    pub rtt: u64,
}
#[derive(Default)]
pub struct Repair {
    // Frozen at admission for the only active unit. History retransmits
    // original fragments only, never parity.
    pub(crate) striped: bool,
    pub(crate) early_q: bool,
    history: VecDeque<Sending>,
    until: u64,
    rows: u8,
    planned_deadline: u64,
    awaiting_key: bool,
    pub(crate) frame_period_us: u64,
    // Keep the last 32 first-send timestamps independently of sequence
    // spacing. Eviction only forfeits a repeat, never an initial repair.
    attempts: [Option<(u32, u64, RetryOrigin)>; 32],
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    next_attempt: usize,
    pub repeat_plans: u64,
    pub(crate) policy: RetryPolicyCounts,
    pub retired: u64,
    pub parity: u64,
    pub retries: u64,
}
#[derive(Default)]
pub(crate) struct RetryPolicyCounts {
    pub late: u64,
    pub waiting: u64,
    pub exhausted: u64,
    pub head_protected: u64,
    pub repeat_limited: u64,
    pub closing_limited: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub nack_unavailable: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub nack_pending: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub nack_full_reports: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub repeated: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub explicit_nack_sent: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub inferred_ack_sent: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub explicit_confirmed: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub inferred_confirmed: u64,
}
impl Repair {
    // Sample once per explicit feedback report, before this report can
    // reserve any entries itself. No additional walk on ordinary ACKs.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn note_nacks(
        &mut self,
        ids: &[u32],
        now: u64,
        current: Option<&Sending>,
        queue: &Outbox,
    ) {
        let mut blocked = false;
        for &id in ids {
            if queue.reserved(id) {
                self.policy.nack_pending += 1;
            } else if !self.history.iter().chain(current).any(|s| {
                s.header.part > 0
                    && s.expires() > now
                    && id.wrapping_sub(s.sequence(0)) < u32::from(s.header.part)
            }) {
                self.policy.nack_unavailable += 1;
            } else if queue.is_full() {
                blocked = true;
            }
        }
        self.policy.nack_full_reports += u64::from(blocked);
    }

    // A later ACK proves delivery, not which copy arrived. Reuse the
    // existing retry history; eviction or bitmap rollover leaves it unknown.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn observe_delivery(&mut self, ack: Ack) {
        for entry in &mut self.attempts {
            if let Some((id, _, origin)) = *entry {
                if ack.contains(id) {
                    if origin == RetryOrigin::Inferred {
                        self.policy.inferred_confirmed += 1;
                    } else {
                        self.policy.explicit_confirmed += 1;
                    }
                    *entry = None;
                }
            }
        }
    }

    pub fn protect(&mut self, now: u64) {
        self.rows = self.rows.max(1);
        self.until = now.saturating_add(2_000_000);
    }
    pub fn level(&mut self, rows: u8, now: u64) {
        self.rows = rows.min(2);
        self.until = if self.rows == 0 {
            0
        } else {
            now.saturating_add(2_000_000)
        };
    }
    pub fn rows(&self, now: u64) -> u8 {
        if now >= self.until {
            0
        } else {
            self.rows
        }
    }
    pub fn clear(&mut self) {
        self.history.clear();
        self.attempts.fill(None);
        self.awaiting_key = false;
    }

    // Only retire on an abandoned picture or an accepted receiver reset.
    // Delta packets already in the worker pipeline cannot repair this chain.
    pub fn retire(&mut self, outbox: &mut Outbox) {
        self.retired += self.history.len() as u64;
        self.history.clear();
        self.attempts.fill(None);
        outbox.clear();
        self.awaiting_key = true;
    }

    pub fn begin_picture(&mut self, key: bool) {
        if key {
            self.awaiting_key = false;
        }
    }
    // Each slice has a distinct transport frame number, including at wrap.
    // Keep repair history and parity for every slice of the completed IDR.
    pub fn retain_picture(&mut self, outbox: &mut Outbox, last: u32, index: u8) {
        let current = |frame| last.wrapping_sub(frame) <= u32::from(index);
        self.history.retain(|p| current(p.header.frame));
        outbox.queue.retain(|p| current(p.frame));
    }

    pub fn finish(&mut self, frame: Sending) {
        if self.awaiting_key {
            return;
        }
        let now = frame.queued_at_us;
        self.history.retain(|f| f.expires() > now);
        while self.history.len() >= crate::reassembly::FRAMES
            || self
                .history
                .iter()
                .map(|f| f.bytes.capacity())
                .sum::<usize>()
                + frame.bytes.capacity()
                > 2 * MAX_FRAME
        {
            if self.history.pop_front().is_none() {
                break;
            }
        }
        self.history.push_back(frame);
    }
    pub fn parity_packet(
        &self,
        s: &Sending,
        limit: usize,
        now: u64,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        self.parity_row(s, limit, now, 0, out)
    }
    pub fn parity_row(
        &self,
        s: &Sending,
        limit: usize,
        now: u64,
        row: u8,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        self.scheduled_parity(s, limit, now, row, false, out)
    }

    // Keep P immediate. In pairs of full groups, put the first Q just
    // after the next group's P, leaving room for its own Q and the tail.
    // No original changes order, and no wait crosses a slice boundary.
    fn q_end(&self, sent: u16, parts: u16) -> Option<u16> {
        const SHORT: u16 = 3;
        const CROSS: u16 = GROUP + 1;
        let paired = |end: u16| {
            !self.early_q && end % (GROUP * 2) == GROUP && parts.saturating_sub(end) > GROUP + SHORT
        };
        if sent.is_multiple_of(GROUP) || sent == parts {
            return (parts.saturating_sub(sent) <= SHORT).then_some(sent);
        }
        if sent > CROSS && sent % GROUP == 1 && paired(sent - CROSS) {
            return Some(sent - CROSS);
        }
        if sent > GROUP && sent % GROUP == SHORT && !paired(sent - SHORT) {
            return Some(sent - SHORT);
        }
        None
    }

    pub(crate) fn scheduled_parity(
        &self,
        s: &Sending,
        limit: usize,
        now: u64,
        row: u8,
        spread: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let sent = s.header.part;
        if self.awaiting_key
            || row >= self.rows(now).min(s.parity_rows)
            || now >= s.expires()
            || sent == 0
        {
            return Ok(false);
        }
        if self.striped {
            let Some(lane) = crate::fec::Stripe::finishing(sent, s.header.parts) else {
                return Ok(false);
            };
            return Self::write_row(s, limit, row, lane, true, out);
        }
        let mut end = sent;
        if row == 1 && spread && !s.header.keyframe {
            let Some(group_end) = self.q_end(sent, s.header.parts) else {
                return Ok(false);
            };
            end = group_end;
        }
        if !end.is_multiple_of(GROUP) && end != s.header.parts {
            return Ok(false);
        }
        let start = (end - 1) / GROUP * GROUP;
        let count = end - start;
        if count < 2 {
            return Ok(false);
        }
        Self::write_row(
            s,
            limit,
            row,
            crate::fec::Stripe {
                start,
                stride: 1,
                count,
            },
            false,
            out,
        )
    }

    fn write_row(
        s: &Sending,
        limit: usize,
        row: u8,
        lane: crate::fec::Stripe,
        striped: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let crate::fec::Stripe {
            start,
            stride,
            count,
        } = lane;
        let source = |i| s.part(start + i * stride, limit);
        let width = (0..count).map(|i| source(i).len()).max().unwrap();
        let mut payload = [0; MAX_PAYLOAD];
        crate::fec::encode_into(count, row, width, source, &mut payload[..width + OVERHEAD])?;
        if striped {
            payload[1] |= crate::fec::STRIPED;
        }
        Header {
            channel: Channel::Parity,
            part: start,
            sequence: s.sequence(start),
            ..s.header
        }
        .encode(&payload[..width + OVERHEAD], out)?;
        Ok(true)
    }
    pub fn deadline(&self) -> u64 {
        self.planned_deadline
    }
    pub fn retry(
        &mut self,
        current: Option<&mut Sending>,
        ack: Ack,
        limit: usize,
        now: u64,
        rtt: u64,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        self.retry_requested(
            current,
            Request {
                ack,
                missing: &[],
                now,
                rtt,
            },
            limit,
            out,
        )
    }
    pub fn retry_requested(
        &mut self,
        current: Option<&mut Sending>,
        request: Request<'_>,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        // Immediate callers have no outbox. Preserve their one-shot bitmap.
        self.plan_retry(current, request, limit, out, None)
    }

    // Only successful writes consume an attempt. A dropped reservation
    // disappears with its outbox entry, even if the frame has since moved
    // from the active sender into the history.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn retry_sent(&mut self, current: Option<&mut Sending>, queued: &Queued, now: u64) {
        // A successful write can outlive the history entry. Commit its
        // timestamp independently, even after eviction under memory pressure.
        self.retries += 1;
        match queued.origin {
            RetryOrigin::Inferred => self.policy.inferred_ack_sent += 1,
            RetryOrigin::Explicit | RetryOrigin::Repeat => self.policy.explicit_nack_sent += 1,
        }
        if queued.origin == RetryOrigin::Repeat {
            self.policy.repeated += 1;
            for entry in &mut self.attempts {
                if entry.is_some_and(|(id, _, _)| id == queued.sequence) {
                    *entry = None;
                    break;
                }
            }
            return;
        }
        // After a large loss, reuse a confirmed slot before evicting an
        // outstanding first write. Evict the oldest when all 32 are live.
        let index = if self.attempts[self.next_attempt].is_none() {
            self.next_attempt
        } else {
            self.attempts
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.map(|(_, sent, _)| sent))
                .map_or(self.next_attempt, |(i, _)| i)
        };
        self.attempts[index] = Some((queued.sequence, now, queued.origin));
        self.next_attempt = (index + 1) % self.attempts.len();
        if let Some(s) = current
            .filter(|s| s.header.frame == queued.frame)
            .or_else(|| {
                self.history
                    .iter_mut()
                    .find(|s| s.header.frame == queued.frame)
            })
        {
            s.mark_retry(queued.part);
        }
    }

    pub(crate) fn plan_retry(
        &mut self,
        current: Option<&mut Sending>,
        request: Request<'_>,
        limit: usize,
        out: &mut Vec<u8>,
        mut queue: Option<&mut Outbox>,
    ) -> Result<bool> {
        self.history.retain(|s| s.expires() > request.now);
        let Some((pos, i, origin)) =
            self.candidate(current.as_deref(), &request, queue.as_deref(), limit)?
        else {
            return Ok(false);
        };
        let repeated = origin == RetryOrigin::Repeat;
        let completed = pos < self.history.len();
        let s = self.history.get_mut(pos).or(current).unwrap();
        let seq = s.sequence(i);
        let data = s.part(i, limit);
        let closing = completed
            && queue.as_ref().is_some_and(|q| q.can_finish(&request))
            && s.closing(&request);
        if queue.as_mut().is_some_and(|q| {
            !q.admit_repair(
                (crate::protocol::HEADER + data.len()) as u16,
                &request,
                origin,
                completed
                    && request.missing.first() == Some(&seq)
                    && request.now.saturating_sub(s.queued_at_us) >= request.rtt,
                closing,
            )
        }) {
            self.policy.repeat_limited += u64::from(repeated);
            self.policy.closing_limited += u64::from(closing);
            return Ok(false);
        }
        Header {
            part: i,
            sequence: seq,
            budget_10ms: crate::deadline::budget(request.now, s.expires()).unwrap(),
            ..s.header
        }
        .encode(data, out)?;
        if let Some(q) = queue {
            if !q.enqueue(out, s.expires(), Kind::Retry, origin, closing)? {
                return Ok(false);
            }
            q.closing_plans += u64::from(closing);
            if closing && !repeated {
                // Give a fresh explicit follow-up priority over bitmap guesses
                // for at most one short flight. No additional credit is minted.
                q.reserve_until = q
                    .reserve_until
                    .max(request.now.saturating_add(request.rtt.clamp(2_000, 10_000)));
            }
            self.repeat_plans += u64::from(repeated);
        } else {
            s.mark_retry(i);
        }
        self.planned_deadline = s.expires();
        self.rows = self.rows.max(1);
        self.until = request.now.saturating_add(2_000_000);
        Ok(true)
    }

    fn candidate(
        &mut self,
        current: Option<&Sending>,
        request: &Request<'_>,
        queue: Option<&Outbox>,
        limit: usize,
    ) -> Result<Option<(usize, u16, RetryOrigin)>> {
        let Request {
            ack,
            missing,
            now,
            rtt,
        } = *request;
        ensure!(
            missing.len() <= 8,
            "too many selective retransmission requests"
        );
        if self.awaiting_key {
            return Ok(None);
        }
        let Some(latest) = ack.newest else {
            return Ok(None);
        };
        // Repair the earliest missing dependency before spending the bounded
        // burst on newer pictures which cannot yet be decoded.
        // Use the short-LAN interval only when a full repair datagram
        // still fits. Otherwise preserve credit for first attempts.
        let retry_interval = rtt.max(if queue.is_some_and(|q| q.allowance >= MAX_DATAGRAM + 64) {
            if missing.len() == 1 && (1..=2000).contains(&rtt) && self.frame_period_us != 0 {
                (self.frame_period_us / 6).clamp(2000, 4000)
            } else {
                4_000
            }
        } else {
            10_000
        });
        let mut repeat = None;
        // Applies only within this explicit report. A later report which
        // drops the old holes immediately frees the entire ordinary allowance.
        let mut protected = 0;
        for (pos, s) in self.history.iter().chain(current).enumerate() {
            if s.header.part == 0 {
                continue;
            }
            if now.saturating_add(rtt.div_ceil(2)).saturating_add(3_000) >= s.expires() {
                if missing
                    .iter()
                    .any(|seq| seq.wrapping_sub(s.sequence(0)) < u32::from(s.header.part))
                {
                    self.policy.late += 1;
                }
                continue;
            }
            let base = s.sequence(0);
            let sent_parts = s.header.part;
            let explicit = missing.iter().filter_map(|seq| {
                let i = seq.wrapping_sub(base);
                (i < u32::from(sent_parts)).then_some(i as u16)
            });
            let skip = s.sequence(s.header.part - 1).wrapping_sub(latest);
            let stop = if skip < 32768 {
                s.header.part.saturating_sub(skip as u16)
            } else {
                s.header.part
            };
            // Short measured paths can require stronger evidence, but never
            // hold back a key frame or a repair close to its deadline.
            let guard = self.frame_period_us != 0
                && !s.header.keyframe
                && (1..=4_000).contains(&rtt)
                && s.expires().saturating_sub(now) > rtt + 13_000;
            // In addition to newest, require five successors on a 1ms
            // path. Relax by one per ms as the retry flight grows.
            let evidence = match rtt {
                0..=1000 => 5,
                1001..=2000 => 4,
                2001..=3000 => 3,
                _ => 2,
            };
            let bitmap = (stop.saturating_sub(65)..stop).rev().filter(|i| {
                let seq = base.wrapping_add(u32::from(*i));
                let distance = latest.wrapping_sub(seq);
                // Count only real successors, even across wrap.
                (2..=64).contains(&distance)
                    && !ack.contains(seq)
                    && (!guard
                        || (ack.previous & ((1u64 << (distance - 1)) - 1)).count_ones() >= evidence)
            });
            // Explicit assembly requests take precedence across all frames.
            // Avoid spending their budget on inferred gaps of a newer frame.
            let inferred = bitmap.take(if missing.is_empty() { 65 } else { 0 });
            let mut in_flight = 0;
            for (i, origin) in explicit
                .map(|i| (i, RetryOrigin::Explicit))
                .chain(inferred.map(|i| (i, RetryOrigin::Inferred)))
            {
                let seq = s.sequence(i);
                if ack.contains(seq) || queue.is_some_and(|q| q.reserved(seq)) {
                    continue;
                }
                let index = usize::from(i) / 64;
                let bit = 1u64 << (i % 64);
                if s.retry_bits.get(index).is_none_or(|bits| bits & bit == 0) {
                    if protected != 0
                        && queue.is_some_and(|q| {
                            q.closing_funds(now)
                                < protected + crate::protocol::HEADER + 64 + s.part(i, limit).len()
                        })
                    {
                        self.policy.head_protected += 1;
                        continue;
                    }
                    return Ok(Some((pos, i, origin)));
                }
                // Bitmap holes can be reordered packets. Repeat only on
                // explicit feedback and after a successful first write.
                if queue.is_none() || origin == RetryOrigin::Inferred || repeat.is_some() {
                    continue;
                }
                // The actual fragment may fit even when a maximum datagram
                // would not. Respect a full measured flight including jitter.
                let closing = pos < self.history.len()
                    && (1..=25_000).contains(&rtt)
                    && queue.is_some_and(|q| q.can_finish(request))
                    && s.closing(request);
                let wire = crate::protocol::HEADER + 64 + s.part(i, limit).len();
                let interval = if closing && queue.is_some_and(|q| q.closing_funds(now) >= wire) {
                    rtt.max(2_000)
                } else {
                    retry_interval
                };
                match self
                    .attempts
                    .iter()
                    .flatten()
                    .find(|&&(id, _, _)| id == seq)
                {
                    None => self.policy.exhausted += 1,
                    Some(&(_, sent, _)) if now.saturating_sub(sent) < interval => {
                        self.policy.waiting += 1;
                        if closing
                            && sent.saturating_add(rtt.max(2_000) + rtt.div_ceil(2) + 3_000)
                                < s.expires()
                        {
                            in_flight += wire;
                        }
                    }
                    Some(_) if protected == 0 => repeat = Some((pos, i, RetryOrigin::Repeat)),
                    Some(_) => self.policy.head_protected += 1,
                }
            }
            // New holes in this dependency have priority over its repeats.
            // A newer unit cannot unblock the chain while this one is missing.
            if repeat.is_some() {
                break;
            }
            protected += in_flight;
        }
        Ok(repeat)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Parity,
    Retry,
}
pub struct Queued {
    data: [u8; MAX_DATAGRAM],
    len: usize,
    pub expires: u64,
    pub kind: Kind,
    pub sequence: u32,
    frame: u32,
    closing: bool,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    part: u16,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    origin: RetryOrigin,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryOrigin {
    Explicit,
    Inferred,
    Repeat,
}
impl Queued {
    // The parity sequence identifies its first original. Never retire a
    // whole lane just because the ACK bitmap covers that one packet.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    fn lane_delivered(&self, ack: Ack) -> bool {
        if !ack.contains(self.sequence) {
            return false;
        }
        let Ok((h, payload)) = Header::decode(self.bytes()) else {
            return false;
        };
        let Ok((lane, _)) = crate::fec::Stripe::parse(payload, h.part, h.parts, true) else {
            return false;
        };
        (1..lane.count)
            .all(|i| ack.contains(self.sequence.wrapping_add(u32::from(i * lane.stride))))
    }

    pub fn update_budget(&mut self, now: u64) {
        self.data[7] = crate::deadline::budget(now, self.expires).unwrap_or(0);
    }
    pub fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}
/// Four inline datagrams, no per-packet heap allocation, shared sender pacing.
pub struct Outbox {
    queue: VecDeque<Queued>,
    retry_credit: usize,
    allowance: usize,
    // Byte counters only. No additional queued packet or media storage.
    surplus: usize,
    surplus_until: u64,
    clustered: bool,
    pub(crate) wifi_report_at: Option<u64>,
    completion_credit: usize,
    pub(crate) completion_used: u64,
    pub(crate) closing_plans: u64,
    reserve_until: u64,
    pub(crate) inferred_deferred: u64,
    pub surplus_used: u64,
    pub limited: u64,
    pub retry_wire: u64,
    pub acknowledged: u64,
    pub stale: u64,
    pub yielded: u64,
    pub late_parity: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) redundant_parity: u64,
}
impl Default for Outbox {
    fn default() -> Self {
        Self {
            queue: VecDeque::with_capacity(4),
            retry_credit: MAX_DATAGRAM + 64,
            allowance: Self::BURST,
            surplus: 0,
            surplus_until: 0,
            clustered: false,
            wifi_report_at: None,
            completion_credit: 0,
            completion_used: 0,
            closing_plans: 0,
            reserve_until: 0,
            inferred_deferred: 0,
            surplus_used: 0,
            limited: 0,
            retry_wire: 0,
            acknowledged: 0,
            stale: 0,
            yielded: 0,
            late_parity: 0,
            #[cfg(any(all(windows, feature = "host-capture"), test))]
            redundant_parity: 0,
        }
    }
}
impl Outbox {
    const BURST: usize = 4 * (MAX_DATAGRAM + 64);
    const EXTRA: usize = Self::BURST / 2;

    // Allow confirmed small Wi-Fi repairs to use otherwise expiring
    // surplus. Only a genuine cluster can earn extra completion credit.
    fn can_finish(&self, request: &Request<'_>) -> bool {
        self.clustered
            || (self.wifi_report_at == Some(request.now)
                && (1..=3).contains(&request.missing.len())
                && (1..=25_000).contains(&request.rtt))
    }

    fn closing_funds(&self, now: u64) -> usize {
        self.allowance
            + if now < self.surplus_until {
                self.surplus + self.completion_credit
            } else {
                0
            }
    }

    pub(crate) fn set_clustered(&mut self, enabled: bool) {
        self.clustered = enabled;
        if !enabled {
            self.completion_credit = 0;
        }
    }

    // Charge the actual candidate size before marking it attempted.
    // Recent overflow funds selective first attempts and at most one
    // explicitly requested repeat on a closing dependency.
    // Admission, pacing and arrival checks still
    // apply, including the primary-video priority and the four-entry limit.
    fn admit_repair(
        &mut self,
        datagram: u16,
        request: &Request<'_>,
        origin: RetryOrigin,
        head: bool,
        closing: bool,
    ) -> bool {
        let wire = usize::from(datagram) + 64;
        let needed = wire.saturating_sub(self.allowance);
        // After exhausting a selective burst, leave the next earned packet
        // for its continuation. No new credit and no delay to primary data.
        if origin == RetryOrigin::Inferred
            && request.now < self.reserve_until
            && self.allowance.saturating_sub(wire) < MAX_DATAGRAM + 64
        {
            self.inferred_deferred += 1;
            return false;
        }
        let short = (1..=25_000).contains(&request.rtt);
        let selective = origin == RetryOrigin::Explicit && short;
        // Keep one packet of the extension for a short final report.
        let completion = if closing {
            self.completion_credit
        } else if head && request.missing.len() >= 2 {
            self.completion_credit.saturating_sub(MAX_DATAGRAM + 64)
        } else {
            0
        };
        if needed > 0
            && !self.is_full()
            && (selective && (request.missing.len() >= 2 || head || closing)
                || (closing && origin == RetryOrigin::Repeat && short))
            && request.now < self.surplus_until
            && self.surplus + completion >= needed
        {
            let extra = needed.saturating_sub(self.surplus);
            self.allowance += needed;
            self.surplus -= needed - extra;
            self.completion_credit -= extra;
            self.completion_used += extra as u64;
            self.surplus_used += needed as u64;
        }
        let admitted = self.can_plan(datagram);
        if !admitted && selective && request.missing.len() >= 2 && !self.is_full() {
            self.reserve_until = request.now.saturating_add(request.rtt.clamp(4000, 10_000));
        }
        admitted
    }
    pub fn can_plan(&mut self, datagram: u16) -> bool {
        if self.is_full() {
            return false;
        }
        if self.allowance < usize::from(datagram) + 64 {
            self.limited += 1;
            return false;
        }
        true
    }

    pub fn is_full(&self) -> bool {
        self.queue.len() == 4
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn clear(&mut self) {
        self.set_clustered(false);
        self.surplus = 0;
        self.reserve_until = 0;
        self.queue.clear();
    }
    // The queued datagram itself reserves the sequence until successful
    // send or removal. No stale pending bit remains after a drop.
    fn reserved(&self, sequence: u32) -> bool {
        self.queue
            .iter()
            .any(|p| p.kind == Kind::Retry && p.sequence == sequence)
    }
    pub fn push(&mut self, bytes: &[u8], expires: u64, kind: Kind) -> Result<bool> {
        self.enqueue(bytes, expires, kind, RetryOrigin::Explicit, false)
    }
    fn enqueue(
        &mut self,
        bytes: &[u8],
        expires: u64,
        kind: Kind,
        origin: RetryOrigin,
        closing: bool,
    ) -> Result<bool> {
        debug_assert!(origin == RetryOrigin::Explicit || kind == Kind::Retry);
        let (header, _) = Header::decode(bytes)?;
        if self.queue.len() == 4 {
            return Ok(false);
        }
        if kind == Kind::Retry {
            let Some(left) = self.allowance.checked_sub(bytes.len() + 64) else {
                self.limited += 1;
                return Ok(false);
            };
            self.allowance = left;
        }
        let mut data = [0; MAX_DATAGRAM];
        data[..bytes.len()].copy_from_slice(bytes);
        let at = self
            .queue
            .iter()
            .position(|p| {
                if (closing || p.closing) && p.frame != header.frame {
                    return crate::protocol::newer(p.frame, header.frame);
                }
                p.expires > expires
                    || (p.expires == expires && kind == Kind::Retry && p.kind == Kind::Parity)
            })
            .unwrap_or(self.queue.len());
        self.queue.insert(
            at,
            Queued {
                data,
                len: bytes.len(),
                expires,
                kind,
                sequence: header.sequence,
                frame: header.frame,
                closing,
                #[cfg(any(all(windows, feature = "host-capture"), test))]
                part: header.part,
                #[cfg(any(all(windows, feature = "host-capture"), test))]
                origin,
            },
        );
        Ok(true)
    }
    // The existing pacer charges all wire bytes. While primary data is
    // pending, allow one initial retry and earn one retry byte per four
    // original bytes. Don't delay the last repair of an idle desktop.
    pub fn original_sent(&mut self, wire: usize, now: u64) {
        // Across both busy and idle periods, at most one retry byte per
        // eight original wire bytes plus the bounded initial burst. A stale
        // reservation is not refunded, so churn cannot create new credit.
        // Keep only credit otherwise discarded at the bucket cap, for a
        // fixed 50 ms epoch. A new transmission cannot refresh old credit.
        let earned = self.allowance.saturating_add(wire / 8);
        self.allowance = earned.min(Self::BURST);
        if now >= self.surplus_until {
            self.surplus = 0;
            self.completion_credit = 0;
            self.surplus_until = now.saturating_add(50_000);
        }
        let overflow = self.surplus.saturating_add(earned - self.allowance);
        self.surplus = overflow.min(Self::EXTRA);
        // Only previously discarded 1/8 earnings. The ordinary surplus
        // fills first, and both accounts expire on the same fixed tick.
        if self.clustered {
            self.completion_credit = self
                .completion_credit
                .saturating_add(overflow - self.surplus)
                .min(Self::EXTRA);
        }
        self.retry_credit = self
            .retry_credit
            .saturating_add(wire / 4)
            .min(MAX_DATAGRAM + 64);
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn prune_parity(&mut self, ack: Ack) {
        let before = self.queue.len();
        self.queue
            .retain(|p| p.kind != Kind::Parity || !p.lane_delivered(ack));
        self.redundant_parity += (before - self.queue.len()) as u64;
    }

    pub fn acknowledge(&mut self, ack: Ack) {
        let before = self.queue.len();
        self.queue
            .retain(|p| p.kind != Kind::Retry || !ack.contains(p.sequence));
        self.acknowledged += (before - self.queue.len()) as u64;
    }

    pub fn ready(
        &mut self,
        now: u64,
        rtt: u64,
        pacer: &crate::recovery::Pacer,
        pending: Option<&Sending>,
    ) -> Option<(usize, &mut Queued)> {
        self.ready_for_picture(now, rtt, pacer, pending, false)
    }

    pub(crate) fn ready_for_picture(
        &mut self,
        now: u64,
        rtt: u64,
        pacer: &crate::recovery::Pacer,
        pending: Option<&Sending>,
        final_unit: bool,
    ) -> Option<(usize, &mut Queued)> {
        let mut index = 0;
        while let Some(p) = self.queue.get(index) {
            let wire = p.len + 64;
            let arrival = now
                .saturating_add(pacer.serialization_us(now, wire))
                .saturating_add(rtt.div_ceil(2))
                .saturating_add(3_000);
            // A parity packet arriving after its dependency expires is
            // just as unusable as a late retry. Leave its credit for video.
            if arrival >= p.expires {
                self.late_parity += u64::from(p.kind == Kind::Parity);
                self.stale += 1;
                self.queue.remove(index);
                continue;
            }
            if let Some(frame) = pending {
                let parts = usize::from(frame.header.parts.saturating_sub(frame.header.part));
                let remaining = frame.bytes.len().saturating_sub(frame.offset)
                    + parts * (crate::protocol::HEADER + 64);
                // Let at most two final originals precede their own parity
                // when both fit. Never jump a repair for an older dependency.
                if (final_unit
                    && (1..=2).contains(&parts)
                    && p.kind == Kind::Parity
                    && p.frame == frame.header.frame
                    // A striped band closes several lanes in sequence.
                    // Use the ordinary pacing slot if deferring this row
                    // would evict the last lane from the four-slot outbox.
                    && (p.data[crate::protocol::HEADER+1] & crate::fec::STRIPED == 0
                        || self.queue.len()+parts*usize::from(frame.parity_rows)<=4)
                    && arrival.saturating_add(pacer.serialization_us(now, remaining)) < p.expires)
                    || (p.kind == Kind::Retry && self.retry_credit < wire)
                    || now.saturating_add(pacer.serialization_us(now, remaining + wire))
                        >= frame.expires()
                {
                    self.yielded += 1;
                    index += 1;
                    continue;
                }
            }
            return self.queue.get_mut(index).map(|p| (index, p));
        }
        None
    }

    pub fn next(&mut self, now: u64) -> Option<&mut Queued> {
        self.queue.retain(|p| now < p.expires);
        self.queue.front_mut()
    }
    pub fn pop(&mut self) {
        self.pop_at(0);
    }
    pub fn pop_at(&mut self, index: usize) {
        if let Some(p) = self.queue.remove(index) {
            if p.kind == Kind::Retry {
                self.retry_credit = self.retry_credit.saturating_sub(p.len + 64);
            }
        }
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
        let mut s = Sending {
            queued_at_us: 0,
            bytes: b"abcdefg".to_vec(),
            header: h,
            offset: 7,
            ends: vec![3, 6, 7],
            retry_bits: Vec::new(),
            parity_rows: 2,
        };
        let mut r = Repair::default();
        let mut out = vec![];
        assert!(!r.parity_packet(&s, 3, 1, &mut out).unwrap());
        let ack = Ack {
            newest: Some(0),
            previous: 1,
        };
        assert!(r
            .retry(Some(&mut s), ack, 3, 1000, 10000, &mut out)
            .unwrap());
        let (header, p) = Header::decode(&out).unwrap();
        assert_eq!((header.sequence, p), (u32::MAX - 1, &b"abc"[..]));
        assert!(!r
            .retry(Some(&mut s), ack, 3, 2000, 10000, &mut out)
            .unwrap());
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
    fn sending(frame: u32, parts: u16) -> Sending {
        Sending {
            queued_at_us: 0,
            bytes: vec![7; usize::from(parts) * 3],
            offset: usize::from(parts) * 3,
            ends: Vec::new(),
            retry_bits: Vec::new(),
            parity_rows: 2,
            header: Header {
                channel: Channel::Video,
                keyframe: true,
                frame,
                sequence: frame * 100 + u32::from(parts) - 1,
                part: parts,
                parts,
                timestamp_us: 0,
                generation: 0,
                budget_10ms: 20,
            },
        }
    }
    #[test]
    fn adjacent_losses_are_recovered_in_place_with_the_same_wire_budget() {
        use crate::reassembly::Window;
        // Use the real packet writer and receiver, including wrap, a short
        // final fragment, and loss of either the first or the last original.
        for rows in 1..=2u8 {
            let length = u16::from(rows) * 4;
            for start in 0..=40 - length {
                for striped in [false, true] {
                    let mut r = Repair {
                        striped,
                        ..Default::default()
                    };
                    r.level(rows, 0);
                    let mut s = sending(1, 40);
                    s.bytes = (0..119).collect();
                    let base = u32::MAX - 19;
                    let mut w = Window::new(100_000).unwrap();
                    w.striped_fec = true;
                    let mut packet = Vec::new();
                    let mut wire = 0;
                    for part in 0..40 {
                        s.header.sequence = base.wrapping_add(u32::from(part));
                        s.header.part = part;
                        if !(start..start + length).contains(&part) {
                            w.push(s.header, s.part(part, 3), 100).unwrap();
                        }
                        s.header.part += 1;
                        for row in 0..rows {
                            if r.scheduled_parity(&s, 3, 100, row, false, &mut packet)
                                .unwrap()
                            {
                                wire += packet.len() + 64;
                                let (h, payload) = Header::decode(&packet).unwrap();
                                w.push(h, payload, 101).unwrap();
                            }
                        }
                    }
                    assert_eq!(
                        wire,
                        crate::fec::wire_cost(40, rows, |i| s.part(i, 3).len())
                    );
                    if striped {
                        assert_eq!(w.ready().unwrap().bytes, s.bytes);
                        assert_eq!(w.fec.striped_fixed, u64::from(length));
                        assert_eq!(w.fec.fixed_before_nack, u64::from(length));
                        assert_eq!(w.fec.units_without_nack, 1);
                        let mut parts = w
                            .take_recovered()
                            .map(|seq| seq.wrapping_sub(base) as u16)
                            .collect::<Vec<_>>();
                        parts.sort_unstable();
                        assert_eq!(parts, (start..start + length).collect::<Vec<_>>());
                        assert!(w.next_repair_us(0).is_none());
                    } else {
                        assert!(w.ready().is_none());
                        assert!(w.next_repair_us(0).is_some());
                    }
                }
            }
        }
    }
    #[test]
    fn only_fully_acknowledged_lanes_are_pruned_across_wrap() {
        for striped in [false, true] {
            let r = Repair {
                striped,
                rows: 2,
                until: 100_000,
                ..Default::default()
            };
            let mut s = sending(1, 40);
            let mut q = Outbox::default();
            let mut packet = Vec::new();
            s.header.part = if striped { 37 } else { 10 };
            s.header.sequence = 4;
            for row in 0..2 {
                assert!(r
                    .scheduled_parity(&s, 3, 100, row, false, &mut packet)
                    .unwrap());
                assert!(q.push(&packet, s.expires(), Kind::Parity).unwrap());
            }
            let mut ack = Ack::default();
            let stride = if striped { 4 } else { 1 };
            for i in 0..10 {
                if i != 3 {
                    ack.observe(4u32.wrapping_sub(i * stride));
                }
            }
            q.prune_parity(ack);
            assert_eq!(q.queue.len(), 2);
            ack.observe(4u32.wrapping_sub(3 * stride));
            q.acknowledge(ack);
            assert_eq!(q.queue.len(), 2);
            q.prune_parity(ack);
            assert!(q.is_empty());
            assert_eq!(q.redundant_parity, 2);
            assert_eq!(q.acknowledged, 0);
        }
    }

    #[test]
    fn four_outbox_entries_are_enough_for_dual_stripe_tail() {
        let r = Repair {
            striped: true,
            rows: 2,
            until: 100_000,
            ..Default::default()
        };
        let mut s = sending(1, 40);
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let pacer = crate::recovery::Pacer::new(50_000_000).unwrap();
        let mut emitted = 0;
        for sent in 1..=40 {
            s.header.part = sent;
            s.header.sequence = u32::from(sent) - 1;
            s.offset = usize::from(sent) * 3;
            for row in 0..2 {
                if r.scheduled_parity(&s, 3, 100, row, true, &mut packet)
                    .unwrap()
                {
                    assert!(q.push(&packet, s.expires(), Kind::Parity).unwrap());
                }
            }
            while let Some((index, _)) = q.ready_for_picture(100, 4000, &pacer, Some(&s), true) {
                emitted += 1;
                q.pop_at(index);
            }
        }
        assert_eq!(emitted, 8);
    }

    #[test]
    fn spaced_parity_keeps_groups_wire_bytes_and_tail_across_sequence_wrap() {
        let mut repair = Repair::default();
        repair.level(2, 0);
        for parts in 2..=64 {
            let mut s = sending(0, parts);
            s.bytes
                .iter_mut()
                .enumerate()
                .for_each(|(i, b)| *b = i as u8);
            let mut bytes = vec![];
            let mut collect = |spread, key, early| {
                repair.early_q = early;
                let mut packets = vec![];
                s.header.keyframe = key;
                for part in 1..=parts {
                    s.header.part = part;
                    s.header.sequence = (u32::MAX - 5).wrapping_add(u32::from(part - 1));
                    for row in 0..2 {
                        if repair
                            .scheduled_parity(&s, 3, 100, row, spread, &mut bytes)
                            .unwrap()
                        {
                            let (header, payload) = Header::decode(&bytes).unwrap();
                            let (count, index) =
                                crate::fec::validate(payload, header.part, parts).unwrap();
                            let end = header.part + count;
                            assert_eq!(index, usize::from(row));
                            let gap = if !spread || key || row == 0 || parts - end <= 3 {
                                0
                            } else if !early && (end / 10) % 2 == 1 && parts - end >= 14 {
                                11
                            } else {
                                3
                            };
                            assert_eq!(part, end + gap);
                            packets.push(bytes.clone());
                        }
                    }
                }
                // Transmission order may differ, every byte on the wire
                // including the wrapping group sequence must still match.
                packets.sort_unstable();
                packets
            };
            for key in [false, true] {
                let baseline = collect(false, key, false);
                assert_eq!(collect(true, key, false), baseline);
                assert_eq!(collect(true, key, true), baseline);
                assert_eq!(
                    baseline.iter().map(|b| b.len() + 64).sum::<usize>(),
                    crate::fec::wire_cost(parts, 2, |_| 3)
                );
            }
        }
    }

    #[test]
    fn interleaved_second_equation_repairs_two_holes_after_the_next_group() {
        let mut repair = Repair::default();
        repair.level(2, 0);
        let mut window = crate::reassembly::Window::new(100_000).unwrap();
        let mut s = sending(1, 24);
        let key = Header {
            frame: 0,
            part: 0,
            parts: 1,
            sequence: 99,
            ..s.header
        };
        window.push(key, b"k", 0).unwrap();
        window.ready().unwrap();
        s.header.keyframe = false;
        s.bytes
            .iter_mut()
            .enumerate()
            .for_each(|(i, b)| *b = i as u8);
        let mut packet = Vec::new();
        for i in 0..24 {
            let now = 100 * u64::from(i);
            s.header.sequence = 100 + u32::from(i);
            if !matches!(i, 2 | 7) {
                window
                    .push(
                        Header {
                            part: i,
                            ..s.header
                        },
                        s.part(i, 3),
                        now,
                    )
                    .unwrap();
            }
            s.header.part = i + 1;
            for row in 0..2 {
                if repair
                    .scheduled_parity(&s, 3, now, row, true, &mut packet)
                    .unwrap()
                {
                    let (h, payload) = Header::decode(&packet).unwrap();
                    window.push(h, payload, now).unwrap();
                }
            }
            if i == 19 {
                assert_eq!(window.take_recovered().count(), 0);
            }
            if i == 20 {
                assert_eq!(window.take_recovered().collect::<Vec<_>>(), [102, 107]);
            }
        }
        assert_eq!(window.ready().unwrap().bytes, s.bytes);
        assert_eq!((window.fec.crossed_q, window.fec.fixed_on_q), (1, 2));
        assert!(window.next_repair_us(0).is_none());
    }

    #[test]
    fn short_path_repeat_precedes_later_units_but_never_outlives_the_deadline() {
        let mut repair = Repair::default();
        repair.finish(sending(0, 4));
        repair.finish(sending(1, 4));
        let mut q = Outbox::default();
        let mut bytes = Vec::new();
        let mut plan = |repair: &mut Repair, q: &mut Outbox, now, missing: &[u32]| {
            repair
                .plan_retry(
                    None,
                    Request {
                        ack: Ack {
                            newest: Some(103),
                            previous: 0,
                        },
                        missing,
                        now,
                        rtt: 3500,
                    },
                    3,
                    &mut bytes,
                    Some(q),
                )
                .unwrap()
        };
        assert!(plan(&mut repair, &mut q, 10, &[0]));
        repair.retry_sent(None, q.next(10).unwrap(), 10);
        q.pop();
        assert!(!plan(&mut repair, &mut q, 4009, &[0]));
        assert_eq!(repair.policy.waiting, 1);
        assert!(plan(&mut repair, &mut q, 4010, &[0, 101]));
        let p = q.next(4010).unwrap();
        assert_eq!(p.sequence, 0);
        repair.retry_sent(None, p, 4010);
        q.pop();
        assert_eq!(repair.policy.repeated, 1);
        assert_eq!(repair.policy.explicit_nack_sent, 2);
        assert_eq!(repair.policy.inferred_ack_sent, 0);
        assert_eq!(repair.retries, 2);
        assert!(!plan(&mut repair, &mut q, 19000, &[0]));
        assert_eq!(repair.policy.exhausted, 1);
        assert!(!plan(&mut repair, &mut q, 199000, &[101]));
        assert_eq!(repair.policy.late, 1);
    }
    #[test]
    fn a_freed_history_slot_preserves_a_pending_final_retry() {
        let mut r = Repair::default();
        for (i, entry) in r.attempts.iter_mut().enumerate() {
            *entry = Some((i as u32, 100 + i as u64, RetryOrigin::Explicit));
        }
        r.observe_delivery(Ack {
            newest: Some(9),
            previous: 0,
        });
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let mut frame = sending(1, 2);
        frame.header.part = 0;
        frame.header.encode(b"abc", &mut packet).unwrap();
        assert!(q.push(&packet, 10_000, Kind::Retry).unwrap());
        r.retry_sent(None, q.next(200).unwrap(), 200);
        assert_eq!(r.attempts[0].unwrap().0, 0);
        assert_eq!(r.attempts[9].unwrap().0, 101);
    }

    #[test]
    fn nack_diagnostics_distinguish_queued_expired_and_full_without_reserving() {
        let mut r = Repair::default();
        let mut q = Outbox::default();
        let mut unit = sending(0, 5);
        r.finish(sending(1, 4));
        let mut packet = vec![];
        for i in 0..4 {
            unit.header.part = i;
            unit.header.sequence = u32::from(i);
            unit.header.encode(b"abc", &mut packet).unwrap();
            assert!(q.push(&packet, 100_000, Kind::Retry).unwrap());
        }
        unit.header.part = 4;
        r.note_nacks(&[0, 1, 100, 101, 4], 20, Some(&unit), &q);
        assert_eq!(
            (
                r.policy.nack_pending,
                r.policy.nack_unavailable,
                r.policy.nack_full_reports
            ),
            (2, 1, 1)
        );
        assert!(q.is_full());
        q.clear();
        r.note_nacks(&[100, 0], 200_000, Some(&unit), &q);
        assert_eq!(
            (
                r.policy.nack_pending,
                r.policy.nack_unavailable,
                r.policy.nack_full_reports
            ),
            (2, 3, 1)
        );
        assert!(q.is_empty());
    }

    #[test]
    fn clustered_finish_protects_the_pending_flight_then_retries_only_the_reported_hole() {
        let mut r = Repair::default();
        r.finish(sending(0, 4));
        r.finish(sending(1, 4));
        let mut q = Outbox::default();
        q.set_clustered(true);
        let wire = crate::protocol::HEADER + 64 + 3;
        q.allowance = 4 * wire;
        let mut bytes = vec![];
        let mut plan = |r: &mut Repair, q: &mut Outbox, now, missing: &[u32]| {
            r.plan_retry(
                None,
                Request {
                    ack: Ack {
                        newest: Some(103),
                        previous: 0,
                    },
                    missing,
                    now,
                    rtt: 3200,
                },
                3,
                &mut bytes,
                Some(q),
            )
            .unwrap()
        };
        for seq in 0..3 {
            assert!(plan(&mut r, &mut q, 100, &[0, 1, 2, 100]));
            let packet = q.next(110).unwrap();
            assert_eq!(packet.sequence, seq);
            r.retry_sent(None, packet, 110);
            q.pop();
        }
        assert_eq!((q.allowance, q.closing_plans), (wire, 3));
        assert!(!plan(&mut r, &mut q, 3309, &[1, 100]));
        assert_eq!(r.policy.head_protected, 1);
        assert_eq!(q.allowance, wire);
        assert!(plan(&mut r, &mut q, 3310, &[1, 100]));
        let packet = q.next(3311).unwrap();
        assert_eq!(packet.sequence, 1);
        r.retry_sent(None, packet, 3311);
        q.pop();
        assert_eq!((r.policy.repeated, q.allowance), (1, 0));
        q.original_sent(8 * wire, 3312);
        assert!(!plan(&mut r, &mut q, 15000, &[1]));
        assert!(plan(&mut r, &mut q, 15000, &[100]));
        assert_eq!(q.next(15001).unwrap().sequence, 100);
    }

    #[test]
    fn expired_credit_cannot_fund_a_repeat_and_unclustered_timing_is_unchanged() {
        let mut r = Repair::default();
        r.finish(sending(0, 4));
        let mut q = Outbox::default();
        let plan = |r: &mut Repair, q: &mut Outbox, now| {
            r.plan_retry(
                None,
                Request {
                    ack: Ack {
                        newest: Some(3),
                        previous: 0,
                    },
                    missing: &[0],
                    now,
                    rtt: 3000,
                },
                3,
                &mut vec![],
                Some(q),
            )
            .unwrap()
        };
        assert!(plan(&mut r, &mut q, 100));
        r.retry_sent(None, q.next(110).unwrap(), 110);
        q.pop();
        assert!(!plan(&mut r, &mut q, 3110));
        q.set_clustered(true);
        q.original_sent(100_000, 120);
        q.allowance = 0;
        assert!(!plan(&mut r, &mut q, 50_120));
        assert_eq!((r.policy.repeat_limited, r.policy.closing_limited), (1, 1));
        assert_eq!(q.allowance, 0);
    }

    #[test]
    fn wifi_surplus_only_closes_small_explicit_lists() {
        let q = Outbox {
            wifi_report_at: Some(50_000),
            ..Default::default()
        };
        for (n, rtt, ok) in [
            (0, 7000, false),
            (1, 7000, true),
            (3, 25000, true),
            (4, 7000, false),
            (1, 25001, false),
        ] {
            let r = Request {
                ack: Ack::default(),
                missing: &[1, 2, 3, 4][..n],
                now: 50000,
                rtt,
            };
            assert_eq!(q.can_finish(&r), ok);
            assert!(!Outbox::default().can_finish(&r));
            assert!(!q.can_finish(&Request { now: 50_001, ..r }));
        }
    }

    #[test]
    fn funded_final_repeat_waits_a_full_flight_and_cannot_repeat_again() {
        let mut r = Repair::default();
        r.finish(sending(0, 4));
        let mut q = Outbox::default();
        let mut bytes = vec![];
        let mut plan = |r: &mut Repair, q: &mut Outbox, now| {
            r.plan_retry(
                None,
                Request {
                    ack: Ack {
                        newest: Some(3),
                        previous: 0,
                    },
                    missing: &[1],
                    now,
                    rtt: 6300,
                },
                3,
                &mut bytes,
                Some(q),
            )
            .unwrap()
        };
        assert!(plan(&mut r, &mut q, 10));
        r.retry_sent(None, q.next(20).unwrap(), 20);
        q.pop();
        q.set_clustered(true);
        q.original_sent(100_000, 21);
        q.surplus = 0;
        q.completion_credit = crate::protocol::HEADER + 64 + 3;
        q.allowance = 0;
        assert!(!plan(&mut r, &mut q, 6319));
        assert!(plan(&mut r, &mut q, 6320));
        assert!(!plan(&mut r, &mut q, 6321));
        r.retry_sent(None, q.next(6322).unwrap(), 6322);
        q.pop();
        assert!(!plan(&mut r, &mut q, 20_000));
        assert_eq!((r.policy.repeated, r.policy.exhausted), (1, 1));
    }

    #[test]
    fn explicit_repeat_waits_for_send_and_rtt_and_yields_to_new_holes() {
        let mut repair = Repair::default();
        repair.finish(sending(0, 4));
        let mut packet = Vec::new();
        let mut q = Outbox::default();
        let mut plan = |repair: &mut Repair, q: &mut Outbox, now, missing: &[u32], previous| {
            let req = Request {
                ack: Ack {
                    newest: Some(3),
                    previous,
                },
                missing,
                now,
                rtt: 20_000,
            };
            repair
                .plan_retry(None, req, 3, &mut packet, Some(q))
                .unwrap()
        };
        assert!(plan(&mut repair, &mut q, 1000, &[0], 0));
        for _ in 0..4 {
            assert!(!plan(&mut repair, &mut q, 30_000, &[0], 0));
        }
        assert_eq!(q.queue.len(), 1);
        q.clear();
        // An unsent reservation must not suppress a new request.
        assert!(plan(&mut repair, &mut q, 31_000, &[0], 0));
        repair.retry_sent(None, q.next(32_000).unwrap(), 32_000);
        q.pop();
        assert!(!plan(&mut repair, &mut q, 51_999, &[0], 0));
        assert!(plan(&mut repair, &mut q, 52_000, &[0, 1], 0));
        assert_eq!(q.next(52_000).unwrap().sequence, 1);
        assert!(!plan(&mut repair, &mut q, 52_000, &[], 0));
        assert!(!plan(&mut repair, &mut q, 52_000, &[0], u64::MAX));
        assert!(plan(&mut repair, &mut q, 52_000, &[0], 0));
        q.pop();
        let p = q.next(52_000).unwrap();
        assert_eq!(p.sequence, 0);
        repair.retry_sent(None, p, 53_000);
        q.pop();
        assert!(!plan(&mut repair, &mut q, 80_000, &[0], 0));
        assert_eq!(repair.repeat_plans, 1);
    }

    #[test]
    fn only_a_viable_repair_can_consume_or_exhaust_credit() {
        let mut repair = Repair::default();
        let mut current = sending(0, 40);
        let mut packet = Vec::new();
        let mut q = Outbox {
            allowance: 0,
            ..Default::default()
        };
        let mut plan = |repair: &mut Repair, q: &mut Outbox, frame: &mut Sending, now, seq| {
            let req = Request {
                ack: Ack {
                    newest: Some(39),
                    previous: 0,
                },
                missing: &[seq],
                now,
                rtt: 2000,
            };
            repair
                .plan_retry(Some(frame), req, 3, &mut packet, Some(q))
                .unwrap()
        };
        assert!(!plan(&mut repair, &mut q, &mut current, 1000, 0));
        assert_eq!(q.limited, 1);
        q.allowance = crate::protocol::HEADER + 3 + 64;
        assert!(plan(&mut repair, &mut q, &mut current, 2000, 0));
        repair.retry_sent(Some(&mut current), q.next(2000).unwrap(), 2000);
        q.pop();
        assert!(!plan(&mut repair, &mut q, &mut current, 11_999, 0));
        assert_eq!(q.limited, 1);
        q.original_sent(1000, 1);
        assert!(plan(&mut repair, &mut q, &mut current, 12_001, 32));
        repair.retry_sent(Some(&mut current), q.next(12_001).unwrap(), 12_001);
        q.pop();
        q.original_sent(1000, 1);
        assert!(plan(&mut repair, &mut q, &mut current, 12_002, 0));
        repair.retry_sent(Some(&mut current), q.next(12_002).unwrap(), 12_002);
        q.pop();
        q.original_sent(1000, 1);
        assert!(!plan(&mut repair, &mut q, &mut current, 24_000, 0));
        assert!(plan(&mut repair, &mut q, &mut current, 24_000, 32));
        q.pop();
        assert!(!plan(&mut repair, &mut q, &mut current, 196_000, 32));
        assert_eq!(q.limited, 1);
    }

    #[test]
    fn inferred_video_repair_requires_received_successors_only_with_slack() {
        let check = |live, key, now, rtt, newest, previous, missing: &[u32]| {
            let mut r = Repair {
                frame_period_us: if live { 16_666 } else { 0 },
                ..Default::default()
            };
            let mut unit = sending(0, 1);
            unit.header.sequence = u32::MAX;
            unit.header.keyframe = key;
            r.finish(unit);
            let mut q = Outbox::default();
            let request = Request {
                ack: Ack {
                    newest: Some(newest),
                    previous,
                },
                missing,
                now,
                rtt,
            };
            r.plan_retry(None, request, 3, &mut Vec::new(), Some(&mut q))
                .unwrap()
        };
        for (rtt, bits) in [
            (1000, 5),
            (1001, 4),
            (2000, 4),
            (2001, 3),
            (3000, 3),
            (3001, 2),
            (4000, 2),
        ] {
            let previous = (1u64 << bits) - 1;
            assert!(check(true, false, 1, rtt, 5, previous, &[]));
            assert!(!check(true, false, 1, rtt, 5, previous - 1, &[]));
        }
        let plan = |live, key, now, rtt, previous, missing: &[u32]| {
            check(live, key, now, rtt, 3, previous, missing)
        };
        assert!(!plan(true, false, 1, 1000, 0b001, &[]));
        assert!(!plan(true, false, 1, 1000, 0b101, &[]));
        assert!(!plan(true, false, 1, 1000, 0b111, &[]));
        assert!(!plan(true, false, 1, 1001, 0b101, &[]));
        assert!(!plan(true, false, 1, 2001, 0b101, &[]));
        assert!(plan(true, false, 1, 4000, 0b111, &[]));
        assert!(!plan(true, false, 1, 1000, 0b1111, &[]));
        assert!(plan(true, false, 1, 1000, 0, &[u32::MAX]));
        assert!(plan(false, false, 1, 1000, 0, &[]));
        assert!(plan(true, true, 1, 1000, 0, &[]));
        assert!(plan(true, false, 1, 5000, 0, &[]));
        assert!(plan(true, false, 190_000, 1000, 0, &[]));
        assert!(!plan(true, false, 199_000, 1000, 0, &[]));
    }

    #[test]
    fn only_sent_repairs_count_and_keep_their_planning_origin() {
        let mut r = Repair::default();
        r.finish(sending(0, 4));
        let mut q = Outbox::default();
        let mut ack = Ack {
            newest: Some(3),
            previous: 0,
        };
        for missing in [&[][..], &[2][..]] {
            let request = Request {
                ack,
                missing,
                now: 1,
                rtt: 1000,
            };
            assert!(r
                .plan_retry(None, request, 3, &mut Vec::new(), Some(&mut q))
                .unwrap());
        }
        assert_eq!(r.retries, 0);
        assert!(q
            .queue
            .iter()
            .any(|p| p.sequence == 2 && p.origin == RetryOrigin::Explicit));
        assert!(q
            .queue
            .iter()
            .any(|p| p.sequence == 1 && p.origin == RetryOrigin::Inferred));
        ack.observe(2);
        q.acknowledge(ack);
        assert_eq!(q.acknowledged, 1);
        r.retry_sent(None, q.next(2).unwrap(), 2);
        assert_eq!(r.policy.inferred_ack_sent, 1);
        ack.observe(1);
        r.observe_delivery(ack);
        assert_eq!(r.policy.inferred_confirmed, 1);
        assert_eq!(r.policy.explicit_nack_sent, 0);
        assert_eq!(r.retries, 1);
    }

    #[test]
    fn successful_send_records_time_even_after_history_eviction() {
        let mut r = Repair::default();
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let header = Header {
            part: 0,
            sequence: 7,
            ..sending(0, 3).header
        };
        header.encode(&[7; 3], &mut packet).unwrap();
        q.push(&packet, 100_000, Kind::Retry).unwrap();
        r.retry_sent(None, q.next(10).unwrap(), 10);
        assert_eq!(r.attempts[0], Some((7, 10, RetryOrigin::Explicit)));
        let mut ack = Ack::default();
        ack.observe(7);
        r.observe_delivery(ack);
        r.observe_delivery(ack);
        assert_eq!(r.policy.explicit_confirmed, 1);
        assert_eq!(r.next_attempt, 1);
    }

    #[test]
    fn explicit_nack_repairs_beyond_ack_bitmap_and_expires_without_extending_lifetime() {
        let mut r = Repair::default();
        r.finish(sending(0, 100));
        let ack = Ack {
            newest: Some(99),
            previous: 0,
        };
        let mut out = Vec::new();
        assert!(r
            .retry_requested(
                None,
                Request {
                    ack,
                    missing: &[0],
                    now: 20_000,
                    rtt: 10_000
                },
                3,
                &mut out
            )
            .unwrap());
        let (h, bytes) = Header::decode(&out).unwrap();
        assert_eq!((h.sequence, h.part, bytes), (0, 0, &[7, 7, 7][..]));
        assert_eq!(h.budget_10ms, 18);
        assert_eq!(r.deadline(), 200_000);
        assert!(r
            .retry_requested(
                None,
                Request {
                    ack,
                    missing: &[0; 9],
                    now: 20_001,
                    rtt: 10_000
                },
                3,
                &mut out
            )
            .is_err());
        assert!(!r
            .retry_requested(
                None,
                Request {
                    ack,
                    missing: &[1],
                    now: 199_000,
                    rtt: 10_000
                },
                3,
                &mut out
            )
            .unwrap());
        for frame in 1..20 {
            r.finish(sending(frame, 3));
            assert!(r.history.len() <= crate::reassembly::FRAMES);
        }
        r.clear();
        assert!(r.history.is_empty());
    }
    #[test]
    fn completed_idr_keeps_earlier_slices_and_parity_across_wrap() {
        let mut repair = Repair::default();
        let mut q = Outbox::default();
        for number in [u32::MAX - 1, u32::MAX, 0] {
            let mut frame = sending(0, 2);
            frame.header.frame = number;
            let mut packet = Vec::new();
            Header {
                part: 0,
                ..frame.header
            }
            .encode(b"fec", &mut packet)
            .unwrap();
            q.push(&packet, 100_000, Kind::Parity).unwrap();
            repair.finish(frame);
        }
        repair.retain_picture(&mut q, 0, 1);
        assert_eq!(repair.history.len(), 2);
        assert_eq!(repair.history[0].header.frame, u32::MAX);
        assert_eq!(q.queue.len(), 2);
        assert_eq!(q.queue[0].frame, u32::MAX);
        assert_eq!(q.queue[1].frame, 0);
    }

    #[test]
    fn explicit_retry_wins_a_deadline_tie_and_late_parity_costs_no_credit() {
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let mut header = sending(0, 3).header;
        header.part = 0;
        header.encode(b"fec", &mut packet).unwrap();
        let pacer = crate::recovery::Pacer::new(8_000_000).unwrap();
        q.push(&packet, 20_000, Kind::Parity).unwrap();
        q.push(&packet, 20_000, Kind::Retry).unwrap();
        assert!(q.ready(0, 10_000, &pacer, None).unwrap().1.kind == Kind::Retry);
        q.pop();
        assert!(q.ready(12_000, 10_000, &pacer, None).is_none());
        assert_eq!((q.stale, q.late_parity), (1, 1));
        assert!(q.is_empty());
    }
    #[test]
    fn only_final_originals_precede_same_unit_parity_with_slack() {
        let mut q = Outbox::default();
        let mut frame = sending(1, 10);
        frame.header.part = 8;
        frame.offset = 24;
        let pacer = crate::recovery::Pacer::new(8_000_000).unwrap();
        let mut bytes = Vec::new();
        frame.header.encode(&[1; 50], &mut bytes).unwrap();
        q.push(&bytes, 100_000, Kind::Parity).unwrap();
        assert!(q
            .ready_for_picture(0, 1000, &pacer, Some(&frame), true)
            .is_none());
        assert!(q
            .ready_for_picture(0, 1000, &pacer, Some(&frame), false)
            .is_some());
        frame.header.frame += 1;
        assert!(q
            .ready_for_picture(0, 1000, &pacer, Some(&frame), true)
            .is_some());
        assert!(q.ready_for_picture(0, 1000, &pacer, None, true).is_some());
    }

    #[test]
    fn fast_single_repeat_tracks_frame_period_without_bypassing_credit() {
        let mut r = Repair {
            frame_period_us: 8333,
            ..Default::default()
        };
        r.finish(sending(0, 3));
        let mut q = Outbox::default();
        let mut bytes = Vec::new();
        let request = |now| Request {
            ack: Ack {
                newest: Some(2),
                previous: 0,
            },
            missing: &[0],
            now,
            rtt: 700,
        };
        assert!(r
            .plan_retry(None, request(0), 3, &mut bytes, Some(&mut q))
            .unwrap());
        r.retry_sent(None, q.next(1).unwrap(), 1);
        q.pop();
        assert!(!r
            .plan_retry(None, request(2000), 3, &mut bytes, Some(&mut q))
            .unwrap());
        assert!(r
            .plan_retry(None, request(2001), 3, &mut bytes, Some(&mut q))
            .unwrap());
    }

    #[test]
    fn recovery_shares_wire_credit_and_rechecks_delivery() {
        let mut q = Outbox::default();
        let mut frame = sending(0, 3);
        frame.header.part = 0;
        frame.offset = 0;
        let mut packet = Vec::new();
        frame.header.encode(&[1; 900], &mut packet).unwrap();
        let pacer = crate::recovery::Pacer::new(8_000_000).unwrap();
        let mut ack = Ack::default();
        ack.observe(frame.header.sequence);
        for kind in [Kind::Retry, Kind::Parity] {
            q.push(&packet, 100_000, kind).unwrap();
        }
        q.acknowledge(ack);
        assert_eq!(q.acknowledged, 1);
        assert!(q.ready(0, 5000, &pacer, Some(&frame)).unwrap().1.kind == Kind::Parity);
        q.pop();
        // Fund a new burst after the acknowledged reservation. This test
        // exercises the separate send-time pacing and deadline checks.
        for _ in 0..8 {
            q.original_sent(packet.len() + 64, 1);
        }
        for expiry in [1, 5500, 100_000, 100_000] {
            assert!(q.push(&packet, expiry, Kind::Retry).unwrap());
        }
        assert!(q.ready(2, 5000, &pacer, Some(&frame)).is_some());
        assert_eq!(q.stale, 2);
        q.pop();
        assert!(q.ready(3, 5000, &pacer, Some(&frame)).is_none());
        assert_eq!(q.yielded, 1);
        let mut parity = Vec::new();
        Header {
            frame: 1,
            ..frame.header
        }
        .encode(b"fec", &mut parity)
        .unwrap();
        q.push(&parity, 110_000, Kind::Parity).unwrap();
        let (index, packet) = q.ready(3, 5000, &pacer, Some(&frame)).unwrap();
        assert_eq!(index, 1);
        assert!(packet.kind == Kind::Parity);
        q.pop_at(index);
        assert!(q.ready(3, 5000, &pacer, Some(&frame)).is_none());
        q.push(&parity, 110_000, Kind::Parity).unwrap();
        Repair::default().retain_picture(&mut q, 0, 0);
        assert_eq!(q.queue.len(), 1);
        assert!(q.queue[0].kind == Kind::Retry);
        assert!(q.ready(3, 5000, &pacer, None).is_some());
        for _ in 0..4 {
            q.original_sent(1164, 1);
        }
        assert!(q.ready(4, 5000, &pacer, Some(&frame)).is_some());
        frame.queued_at_us = 0;
        frame.header.budget_10ms = 1;
        assert!(q.ready(10_000, 5000, &pacer, Some(&frame)).is_none());
        q.pop();
        assert!(q.ready(10_000, 5000, &pacer, None).is_none());
    }

    #[test]
    fn completion_budget_only_spends_overflow_for_the_oldest_observed_dependency() {
        let mut r = Repair::default();
        let mut unit = sending(0, 5);
        unit.header.sequence = 2; // The unit straddles sequence wrap.
        r.finish(unit);
        let mut q = Outbox::default();
        q.set_clustered(true);
        let mut packet = vec![];
        let wire = crate::protocol::HEADER + 3 + 64;
        // Fill both surplus accounts using only 1/8 earnings.
        q.original_sent(8 * (Outbox::EXTRA + wire), 10);
        assert_eq!((q.surplus, q.completion_credit), (Outbox::EXTRA, wire));
        q.allowance = 0;
        q.surplus = 0;
        let later = sending(1, 4);
        Header {
            part: 0,
            ..later.header
        }
        .encode(b"fec", &mut packet)
        .unwrap();
        assert!(q.push(&packet, 180_000, Kind::Parity).unwrap());
        let mut plan = |q: &mut Outbox, newest, missing: &[u32]| {
            r.plan_retry(
                None,
                Request {
                    ack: Ack {
                        newest: Some(newest),
                        previous: 0,
                    },
                    missing,
                    now: 10_000,
                    rtt: 5_000,
                },
                3,
                &mut packet,
                Some(q),
            )
            .unwrap()
        };
        assert!(!plan(&mut q, 1, &[u32::MAX]));
        assert!(!plan(&mut q, 2, &[u32::MAX - 1, u32::MAX, 0, 1]));
        assert!(!plan(
            &mut q,
            110,
            &[u32::MAX, 100, 101, 102, 103, 104, 105, 106]
        ));
        assert!(plan(&mut q, 110, &[u32::MAX, 0, 1, 100]));
        assert_eq!(q.queue[0].sequence, u32::MAX);
        assert!(q.queue[1].kind == Kind::Parity);
        assert_eq!(
            (q.allowance, q.completion_credit, q.closing_plans),
            (0, 0, 1)
        );
        assert_eq!(q.completion_used, wire as u64);
        assert!(!plan(&mut q, 110, &[0]));
    }

    #[test]
    fn overflow_cannot_renew_itself_or_escape_the_fixed_epoch() {
        let mut q = Outbox::default();
        q.set_clustered(true);
        q.original_sent(100_000, 1);
        assert_eq!(q.completion_credit, Outbox::EXTRA);
        q.allowance = 0;
        q.surplus = 0;
        let req = Request {
            ack: Ack::default(),
            missing: &[1, 2],
            now: 49_999,
            rtt: 5_000,
        };
        assert!(!q.admit_repair(1100, &req, RetryOrigin::Explicit, false, false));
        assert!(q.admit_repair(1100, &req, RetryOrigin::Explicit, true, false));
        q.allowance = 0;
        assert!(!q.admit_repair(1100, &req, RetryOrigin::Explicit, true, false));
        let expired = Request { now: 50_001, ..req };
        assert!(!q.admit_repair(1100, &expired, RetryOrigin::Explicit, true, true));
        q.original_sent(8, 50_001);
        assert_eq!((q.allowance, q.completion_credit), (1, 0));
        q.original_sent(100_000, 50_002);
        q.set_clustered(false);
        assert_eq!(q.completion_credit, 0);
    }

    #[test]
    fn depleted_cluster_protects_one_earned_repair_without_expanding_credit() {
        let mut q = Outbox {
            allowance: 0,
            ..Default::default()
        };
        let mut req = Request {
            ack: Ack::default(),
            missing: &[1, 2],
            rtt: 5000,
            now: 20,
        };
        assert!(!q.admit_repair(1000, &req, RetryOrigin::Explicit, true, false));
        assert_eq!(q.reserve_until, 5020);
        q.original_sent(8 * 1064, 21);
        req.missing = &[];
        req.now = 5019;
        assert!(!q.admit_repair(1000, &req, RetryOrigin::Inferred, false, false));
        assert_eq!((q.allowance, q.inferred_deferred), (1064, 1));
        req.now = 5020;
        assert!(q.admit_repair(1000, &req, RetryOrigin::Inferred, false, false));
        q.clear();
        assert_eq!(q.reserve_until, 0);
    }

    #[test]
    fn oldest_explicit_hole_can_use_earned_overflow_after_one_round_trip() {
        let mut repair = Repair::default();
        repair.finish(sending(0, 3));
        let mut q = Outbox::default();
        q.original_sent(1024, 1);
        q.allowance = 0;
        let mut bytes = vec![];
        for now in [4999, 5000] {
            let req = Request {
                ack: Ack {
                    newest: Some(2),
                    previous: 0,
                },
                missing: &[0],
                now,
                rtt: 5000,
            };
            assert_eq!(
                repair
                    .plan_retry(None, req, 3, &mut bytes, Some(&mut q))
                    .unwrap(),
                now == 5000
            );
        }
        assert_eq!(q.surplus_used as usize, crate::protocol::HEADER + 3 + 64);
        assert_eq!(q.allowance, 0);
        assert_eq!(q.queue.front().unwrap().sequence, 0);
    }

    #[test]
    fn burst_credit_is_earned_expires_and_cannot_fund_duplicates() {
        let mut q = Outbox::default();
        for _ in 0..64 {
            q.original_sent(1024, 10);
        }
        assert_eq!(q.surplus, 2 * (MAX_DATAGRAM + 64));
        q.allowance = 0;
        let mut req = Request {
            ack: Ack::default(),
            missing: &[1, 2],
            rtt: 4000,
            now: 20,
        };
        assert!(!q.admit_repair(1000, &req, RetryOrigin::Repeat, true, false));
        req.missing = &[1];
        assert!(!q.admit_repair(1000, &req, RetryOrigin::Explicit, false, false));
        req.missing = &[1, 2];
        req.rtt = 25_001;
        assert!(!q.admit_repair(1000, &req, RetryOrigin::Explicit, true, false));
        req.rtt = 8000;
        assert!(q.admit_repair(1000, &req, RetryOrigin::Explicit, false, false));
        assert_eq!((q.allowance, q.surplus_used), (1064, 1064));
        q.allowance = 0;
        req.now = 50010;
        assert!(!q.admit_repair(1000, &req, RetryOrigin::Explicit, true, false));
        q.original_sent(1024, 50010);
        assert_eq!((q.allowance, q.surplus), (128, 0));
        q.original_sent(100_000, 51000);
        q.clear();
        assert_eq!(q.surplus, 0);
    }
    #[test]
    fn idle_feedback_cannot_bypass_the_wire_allowance() {
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let h = sending(0, 3).header;
        Header { part: 0, ..h }
            .encode(&[7; 900], &mut packet)
            .unwrap();
        let cost = packet.len() + 64;
        for _ in 0..4 {
            assert!(q.can_plan(1100));
            assert!(q.push(&packet, 200_000, Kind::Retry).unwrap());
        }
        assert!(!q.can_plan(1100));
        q.clear();
        assert_eq!(q.allowance, Outbox::BURST - 4 * cost);
        assert!(!q.can_plan(1100));
        assert!(!q.push(&packet, 200_000, Kind::Retry).unwrap());
        assert_eq!(q.limited, 2);
        assert!(q.push(&packet, 200_000, Kind::Parity).unwrap());
        for _ in 0..8 {
            q.original_sent(cost, 1);
        }
        assert!(q.can_plan(1100));
        assert!(q.push(&packet, 200_000, Kind::Retry).unwrap());
        assert!(!q.can_plan(1100));
    }

    #[test]
    fn receiver_reset_drops_dead_chain_but_keeps_new_key_repairable() {
        let mut repair = Repair::default();
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let mut delta = sending(1, 3);
        delta.header.keyframe = false;
        repair.protect(0);
        assert!(repair.parity_packet(&delta, 3, 1, &mut packet).unwrap());
        q.push(&packet, 200_000, Kind::Parity).unwrap();
        repair.finish(sending(0, 3));
        repair.retire(&mut q);
        assert!(q.is_empty());
        assert_eq!(repair.retired, 1);
        repair.begin_picture(false);
        assert!(!repair.parity_packet(&delta, 3, 2, &mut packet).unwrap());
        let ack = Ack {
            newest: Some(102),
            previous: 0,
        };
        assert!(!repair
            .retry(Some(&mut delta), ack, 3, 3, 5000, &mut packet)
            .unwrap());
        repair.finish(delta);
        assert!(repair.history.is_empty());
        repair.begin_picture(true);
        repair.finish(sending(2, 3));
        assert!(repair
            .retry(
                None,
                Ack {
                    newest: Some(202),
                    previous: 0
                },
                3,
                4,
                5000,
                &mut packet
            )
            .unwrap());
        repair.retire(&mut q);
        repair.clear();
        assert!(!repair.awaiting_key);
    }

    #[test]
    fn explicit_requests_precede_inferred_gaps_in_newer_frames() {
        let mut repair = Repair::default();
        repair.finish(sending(0, 3));
        let mut latest = sending(1, 3);
        let mut packet = Vec::new();
        assert!(repair
            .retry_requested(
                Some(&mut latest),
                Request {
                    ack: Ack {
                        newest: Some(102),
                        previous: 0
                    },
                    missing: &[0],
                    now: 1000,
                    rtt: 1000,
                },
                3,
                &mut packet
            )
            .unwrap());
        assert_eq!(Header::decode(&packet).unwrap().0.sequence, 0);
        assert!(latest.retry_bits.is_empty());
    }

    #[test]
    fn wan_lost_tail_outside_ack_bitmap_drains_without_idr() {
        let mut rx = crate::reassembly::Window::new(100_000).unwrap();
        let mut tx = Repair::default();
        let mut ack = Ack::default();
        let first = sending(0, 100);
        let mut next = sending(1, 80);
        next.header.keyframe = false;
        for frame in [&first, &next] {
            for part in 0..frame.header.parts {
                let seq = frame.sequence(part);
                if seq == 99 {
                    continue;
                }
                let h = Header {
                    sequence: seq,
                    part,
                    ..frame.header
                };
                ack.observe(seq);
                rx.push(
                    h,
                    frame.part(part, 3),
                    if seq < 100 { 30_000 } else { 47_000 },
                )
                .unwrap();
            }
        }
        tx.finish(first);
        tx.finish(next);
        assert!(rx.ready().is_none());
        assert_eq!(ack.previous, u64::MAX);
        let (missing, count) = rx.missing(49_000);
        assert_eq!((missing[0], count), (99, 1));
        let mut packet = Vec::new();
        assert!(tx
            .retry_requested(
                None,
                Request {
                    ack,
                    missing: &missing[..1],
                    now: 79_000,
                    rtt: 60_000
                },
                3,
                &mut packet
            )
            .unwrap());
        let (header, payload) = Header::decode(&packet).unwrap();
        rx.push(header, payload, 109_000).unwrap();
        assert_eq!(rx.ready().unwrap().bytes, vec![7; 300]);
        assert_eq!(rx.ready().unwrap().bytes, vec![7; 240]);
        assert!(!rx.needs_keyframe());
        assert_eq!(rx.storage(), 0);
    }

    #[test]
    fn wan_repair_prioritizes_dependency_then_skips_expired_work() {
        let mut repair = Repair::default();
        repair.finish(sending(0, 3));
        let mut latest = sending(1, 3);
        latest.queued_at_us = 50_000;
        let mut packet = Vec::new();
        for (now, expected) in [(90_000, 0), (170_000, 100)] {
            assert!(repair
                .retry_requested(
                    Some(&mut latest),
                    Request {
                        ack: Ack {
                            newest: Some(102),
                            previous: 0
                        },
                        missing: &[100, 0, 1],
                        now,
                        rtt: 60_000
                    },
                    3,
                    &mut packet
                )
                .unwrap());
            assert_eq!(Header::decode(&packet).unwrap().0.sequence, expected);
        }
    }

    #[test]
    fn inline_outbox_is_bounded_and_expired_repairs_do_not_hold_up_fresh_packets() {
        let mut q = Outbox::default();
        let mut packet = Vec::new();
        let h = sending(0, 3).header;
        Header { part: 0, ..h }
            .encode(b"test", &mut packet)
            .unwrap();
        for expires in [1, 100_000, 2, 100_000] {
            assert!(q.push(&packet, expires, Kind::Parity).unwrap());
        }
        assert!(!q.push(&packet, 100_000, Kind::Retry).unwrap());
        assert!(q.is_full());
        let next = q.next(10).unwrap();
        next.update_budget(10);
        assert_eq!(Header::decode(next.bytes()).unwrap().0.budget_10ms, 10);
        q.pop();
        q.pop();
        assert!(q.next(100_000).is_none());
        q.clear();
        assert!(q.is_empty());
        assert!(q.push(b"bad", 1, Kind::Parity).is_err());
    }
    #[test]
    fn dual_parity_is_automatic_and_history_never_exceeds_encoded_capacity_budget() {
        let mut r = Repair::default();
        let s = sending(0, 10);
        let mut out = Vec::new();
        r.level(2, 0);
        assert!(r.parity_row(&s, 3, 1, 1, &mut out).unwrap());
        assert_eq!(Header::decode(&out).unwrap().1[1], 1);
        assert!(!r.parity_row(&s, 3, 200_000, 0, &mut out).unwrap());
        r.level(0, 200_001);
        assert_eq!(r.rows(200_002), 0);
        for frame in 0..4 {
            let mut f = sending(frame, 1);
            f.bytes = vec![0; MAX_FRAME];
            r.finish(f);
            assert!(r.history.iter().map(|f| f.bytes.capacity()).sum::<usize>() <= 2 * MAX_FRAME);
        }
    }
    #[test]
    fn retry_bitmap_retains_every_attempt_for_the_entire_bounded_frame_lifetime() {
        let mut r = Repair::default();
        r.finish(sending(0, 100));
        let ack = Ack {
            newest: Some(200),
            previous: 0,
        };
        let mut packet = Vec::new();
        for seq in 0..100u32 {
            assert!(r
                .retry_requested(
                    None,
                    Request {
                        ack,
                        missing: &[seq],
                        now: 20_000,
                        rtt: 10_000
                    },
                    3,
                    &mut packet
                )
                .unwrap());
            assert_eq!(Header::decode(&packet).unwrap().0.sequence, seq);
        }
        assert!(!r
            .retry_requested(
                None,
                Request {
                    ack,
                    missing: &[0],
                    now: 20_001,
                    rtt: 10_000
                },
                3,
                &mut packet
            )
            .unwrap());
        assert_eq!(r.history[0].retry_bits.len(), 2);
    }
}
