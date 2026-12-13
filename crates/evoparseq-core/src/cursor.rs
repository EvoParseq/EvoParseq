//! Standard host cursor identities. Unknown/custom shapes stay unknown.
pub const RESOURCES: [u16; 14] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
    32651,
];
pub fn resource(shape: Option<u8>) -> Option<u16> {
    match shape {
        Some(0) => None,
        Some(n) => RESOURCES.get(usize::from(n - 1)).copied().or(Some(32512)),
        None => Some(32512),
    }
}
#[derive(Default)]
pub struct Poll {
    next: u64,
    latest: Option<u8>,
}
impl Poll {
    pub fn read(&mut self, now: u64, sample: impl FnOnce() -> Option<u8>) -> Option<u8> {
        if now >= self.next {
            self.next = now.saturating_add(50_000);
            self.latest = sample();
        }
        self.latest
    }
}
#[cfg(windows)]
pub fn sample() -> Option<u8> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        GetCursorInfo(&mut info).ok()?;
        if info.flags != CURSOR_SHOWING {
            return Some(0);
        }
        for (i, id) in RESOURCES.iter().enumerate() {
            if LoadCursorW(None, windows::core::PCWSTR(usize::from(*id) as *const u16)).ok()
                == Some(info.hCursor)
            {
                return Some(i as u8 + 1);
            }
        }
        None
    }
}
#[cfg(not(windows))]
pub fn sample() -> Option<u8> {
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packet_bursts_sample_once_per_interval_and_preserve_unknown() {
        let mut poll = Poll::default();
        assert_eq!(poll.read(0, || Some(8)), Some(8));
        for now in [0, 1, 100, 49_999] {
            assert_eq!(poll.read(now, || panic!("polled during throttle")), Some(8));
        }
        assert_eq!(poll.read(50_000, || Some(9)), Some(9));
        assert_eq!(poll.read(100_000, || None), None);
        assert_eq!(
            poll.read(100_001, || panic!("unknown must be cached")),
            None
        );
        assert_eq!(poll.read(150_000, || Some(0)), Some(0));
    }
    #[test]
    fn cursor_identities_preserve_visibility_resize_and_unknown_fallback() {
        assert_eq!(resource(Some(0)), None);
        for (i, id) in RESOURCES.iter().enumerate() {
            assert_eq!(resource(Some(i as u8 + 1)), Some(*id));
        }
        assert_eq!(resource(None), Some(32512));
        assert_eq!(resource(Some(255)), Some(32512));
        assert_eq!(resource(Some(8)), Some(32644));
    }
}
