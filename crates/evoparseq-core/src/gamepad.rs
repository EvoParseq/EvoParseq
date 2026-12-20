//! Fixed, authenticated full-state updates. Slot order matches XInput user indices.
use std::time::{Duration, Instant};
pub const SLOTS: usize = 4;
pub type Pads = [Option<Pad>; SLOTS];
pub type Motors = [u16; SLOTS];
pub const IDLE: Duration = Duration::from_millis(750);
pub const TAG: &[u8; 4] = b"EGP1";
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pad {
    pub buttons: u16,
    pub triggers: [u8; 2],
    pub axes: [i16; 4],
}
pub fn encode(pads: Pads) -> [u8; 53] {
    let mut out = [0; 53];
    out[..4].copy_from_slice(TAG);
    for (i, pad) in pads.into_iter().enumerate() {
        if let Some(pad) = pad {
            out[4] |= 1 << i;
            let row = &mut out[5 + i * 12..][..12];
            row[..2].copy_from_slice(&(pad.buttons & 0xf3ff).to_le_bytes());
            row[2..4].copy_from_slice(&pad.triggers);
            for (pair, v) in row[4..].as_chunks_mut::<2>().0.iter_mut().zip(pad.axes) {
                pair.copy_from_slice(&v.to_le_bytes());
            }
        }
    }
    out
}
pub fn decode(bytes: &[u8]) -> Option<Pads> {
    if bytes.len() != 53 || !bytes.starts_with(TAG) || bytes[4] > 15 {
        return None;
    }
    Some(std::array::from_fn(|i| {
        let row = &bytes[5 + i * 12..][..12];
        (bytes[4] & (1 << i) != 0).then(|| Pad {
            buttons: u16::from_le_bytes([row[0], row[1]]) & 0xf3ff,
            triggers: [row[2], row[3]],
            axes: std::array::from_fn(|j| i16::from_le_bytes([row[4 + j * 2], row[5 + j * 2]])),
        })
    }))
}
/// One snapshot for permission, protocol negotiation and optional motor state.
/// Missing capability fails closed. Missing or expired vibration never disables input.
#[derive(Clone, Copy)]
pub struct Status {
    at: Instant,
    motors: Motors,
}
impl Status {
    pub fn from_report(report: &crate::control::Stats, at: Instant) -> Option<Self> {
        (report.permissions[0] && report.pad_protocol == Some(true)).then_some(Self {
            at,
            motors: report.motors.unwrap_or_default(),
        })
    }
    pub fn feedback(self, now: Instant) -> Motors {
        if now.saturating_duration_since(self.at) < IDLE {
            self.motors
        } else {
            [0; 4]
        }
    }
}
#[test]
fn capability_is_independent_of_rumble() {
    let now = Instant::now();
    let mut report = crate::control::Stats {
        permissions: [true, false, false],
        ..Default::default()
    };
    assert!(Status::from_report(&report, now).is_none());
    report.pad_protocol = Some(true);
    assert_eq!(
        Status::from_report(&report, now).unwrap().feedback(now),
        [0; 4]
    );
    report.motors = Some([315; 4]);
    let status = Status::from_report(&report, now).unwrap();
    assert_eq!(status.feedback(now), [315; 4]);
    assert_eq!(status.feedback(now + IDLE), [0; 4]);
    report.permissions[0] = false;
    assert!(Status::from_report(&report, now).is_none());
}
#[derive(Default)]
pub struct Updates {
    last: Pads,
    sent: Option<Instant>,
    neutral_until: Option<Instant>,
}
impl Updates {
    pub fn due(&mut self, now: Instant, pads: Pads) -> bool {
        let changed = pads != self.last;
        if changed && pads == [None; 4] {
            self.neutral_until = Some(now + IDLE);
        }
        if !changed
            && (self
                .sent
                .is_some_and(|s| now.duration_since(s) < Duration::from_millis(150))
                || (pads == [None; 4] && self.neutral_until.is_none_or(|t| t <= now)))
        {
            return false;
        }
        self.last = pads;
        self.sent = Some(now);
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_snapshot_round_trip() {
        let mut pads = [None; 4];
        for i in 0..4 {
            pads[i] = Some(Pad {
                buttons: 0xf301,
                triggers: [i as u8, 255],
                axes: [i16::MIN, -3, 44, i16::MAX],
            });
            let mut bytes = encode(pads);
            assert_eq!(decode(&bytes), Some(pads));
            assert!(decode(&bytes[..52]).is_none());
            bytes[4] = 16;
            assert!(decode(&bytes).is_none());
            bytes[4] = 0;
            bytes[0] = 0;
            assert!(decode(&bytes).is_none());
        }
    }
    #[test]
    fn refreshes_held_buttons_and_repeats_disconnect_but_sleeps_when_idle() {
        let mut u = Updates::default();
        let at = Instant::now();
        let pads = [Some(Pad::default()); 4];
        assert!(!u.due(at, [None; 4]));
        assert!(u.due(at, pads));
        assert!(!u.due(at, pads));
        assert!(u.due(at + Duration::from_millis(150), pads));
        assert!(u.due(at + Duration::from_millis(151), [None; 4]));
        assert!(u.due(at + Duration::from_millis(310), [None; 4]));
        assert!(!u.due(at + Duration::from_secs(2), [None; 4]));
    }
}
