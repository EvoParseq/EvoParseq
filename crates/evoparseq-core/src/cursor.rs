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
/// Absolute desktop control retains a local pointer on headless hosts. Relative
/// capture still obeys explicit host hiding for games/camera control.
pub fn for_input(input: u8, code: Option<u8>, hint: Option<u8>) -> Option<u16> {
    match input {
        0 => Some(32512),
        crate::control::ABSOLUTE => resource(hint.filter(|n| *n != 0).or(code.filter(|n| *n != 0))),
        _ => resource(code),
    }
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub position: Option<(i32, i32)>,
    pub code: Option<u8>,
    pub shape: Option<u8>,
}
impl Sample {
    pub fn new(visible: bool, shape: Option<u8>) -> Self {
        Self {
            position: None,
            code: if visible {
                Some(shape.unwrap_or(15))
            } else {
                Some(0)
            },
            shape,
        }
    }
}
#[derive(Default)]
pub struct Poll {
    next: u64,
    latest: Sample,
}
impl Poll {
    pub fn read(&mut self, now: u64, sample: impl FnOnce() -> Sample) -> Sample {
        if now >= self.next {
            self.next = now.saturating_add(50_000);
            self.latest = sample();
        }
        self.latest
    }
}
/// Cursor visibility alone also changes on the desktop (typing, touch,
/// virtual display transitions). Require a sustained lock in the active app.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
pub(crate) struct CameraHint {
    next: u64,
    previous: Option<usize>,
    pub active: bool,
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
impl CameraHint {
    pub fn update(
        &mut self,
        now: u64,
        hidden: bool,
        probe: impl FnOnce() -> Option<usize>,
    ) -> bool {
        let old = self.active;
        if !hidden {
            *self = Self::default();
        } else if now >= self.next {
            let current = probe();
            self.active = current.is_some() && self.previous == current;
            self.previous = current;
            self.next = now.saturating_add(50_000);
        }
        old != self.active
    }
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
fn locked((x, y): (i32, i32), [l, t, r, b]: [i32; 4], [cl, ct, cr, cb]: [i32; 4]) -> bool {
    if x < l || x >= r || y < t || y >= b || r.saturating_sub(l) < 64 || b.saturating_sub(t) < 64 {
        return false;
    }
    let pinned = cl <= x
        && x < cr
        && ct <= y
        && y < cb
        && cr.saturating_sub(cl) <= 4
        && cb.saturating_sub(ct) <= 4;
    pinned || (x.abs_diff(l.midpoint(r)) <= 2 && y.abs_diff(t.midpoint(b)) <= 2)
}
#[cfg(all(windows, feature = "host-capture"))]
pub(crate) fn camera_window(output: Option<[i32; 4]>) -> Option<usize> {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::WindowsAndMessaging::*,
    };
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    let mut rect = RECT::default();
    let mut clip = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: all output buffers are initialized stack values. The borrowed
    // foreground HWND is only used for these queries, never dereferenced.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null()
            || hwnd == GetShellWindow()
            || GetCursorInfo(&mut info) == 0
            || info.flags != 0
            || GetClientRect(hwnd, &mut rect) == 0
            || ClientToScreen(hwnd, &mut origin) == 0
            || GetClipCursor(&mut clip) == 0
        {
            return None;
        }
        let pos = (info.ptScreenPos.x, info.ptScreenPos.y);
        normalized(Some(pos), output)?;
        locked(
            pos,
            [
                origin.x,
                origin.y,
                origin.x.checked_add(rect.right)?,
                origin.y.checked_add(rect.bottom)?,
            ],
            [clip.left, clip.top, clip.right, clip.bottom],
        )
        .then_some(hwnd as usize)
    }
}
#[cfg(test)]
#[test]
fn camera_requires_stable_app_and_hidden_lock_inside_client() {
    let area = [-1920, 0, 0, 1080];
    assert!(locked((-960, 540), area, area));
    assert!(locked((-500, 100), area, [-500, 100, -499, 101]));
    assert!(!locked((-501, 100), area, [-500, 100, -499, 101]));
    assert!(!locked((0, 540), area, area));
    assert!(!locked((1, 1), [0, 0, 2, 2], area));
    let mut hint = CameraHint::default();
    assert!(!hint.update(0, true, || Some(1)));
    assert!(!hint.update(49_999, true, || panic!()));
    assert!(!hint.update(50_000, true, || Some(2)));
    assert!(hint.update(100_000, true, || Some(2)));
    assert!(hint.active);
    assert!(hint.update(100_001, false, || panic!()));
    assert!(!hint.active);
    assert!(!hint.update(100_002, true, || None));
    assert!(!hint.update(150_002, true, || None));
}

/// Cursor/composition transitions bypass only the generic telemetry throttle.
/// A report has its own sequence even if no new input command arrived.
#[derive(Default)]
pub struct Feedback {
    next: u64,
    cursor: Sample,
    composition: u8,
    sequence: u32,
}
impl Feedback {
    pub fn invalidate(&mut self) {
        self.next = 0;
    }
    pub fn report(&mut self, now: u64, cursor: Sample, composition: u8) -> Option<u32> {
        if now < self.next && cursor == self.cursor && composition == self.composition {
            return None;
        }
        self.next = now.saturating_add(500_000);
        self.cursor = cursor;
        self.composition = composition;
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        Some(sequence)
    }
}
#[cfg(windows)]
pub fn sample() -> Sample {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut info).is_err() {
            return Sample::default();
        }
        let mut physical = windows::Win32::Foundation::POINT::default();
        let position = GetPhysicalCursorPos(&mut physical)
            .ok()
            .map(|()| (physical.x, physical.y));
        for (i, id) in RESOURCES.iter().enumerate() {
            if LoadCursorW(None, windows::core::PCWSTR(usize::from(*id) as *const u16)).ok()
                == Some(info.hCursor)
            {
                return Sample {
                    position,
                    ..Sample::new(info.flags == CURSOR_SHOWING, Some(i as u8 + 1))
                };
            }
        }
        Sample {
            position,
            ..Sample::new(info.flags == CURSOR_SHOWING, None)
        }
    }
}
#[cfg(not(windows))]
pub fn sample() -> Sample {
    Sample::default()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn composition_transitions_bypass_telemetry_throttle_with_independent_sequences() {
        let mut feedback = Feedback::default();
        let cursor = Sample::new(true, Some(1));
        assert_eq!(feedback.report(0, cursor, 1), Some(0));
        assert_eq!(feedback.report(49_999, cursor, 1), None);
        assert_eq!(feedback.report(50_000, cursor, 2), Some(1));
        assert_eq!(feedback.report(50_001, cursor, 2), None);
        assert_eq!(feedback.report(100_000, cursor, 0), Some(2));
        assert_eq!(feedback.report(599_999, cursor, 0), None);
        assert_eq!(feedback.report(600_000, cursor, 0), Some(3));
        feedback.invalidate();
        assert_eq!(feedback.report(600_001, cursor, 0), Some(4));
        let changed = Sample {
            position: Some((123, 456)),
            ..cursor
        };
        assert_eq!(feedback.report(600_002, changed, 0), Some(5));
        feedback.sequence = u32::MAX;
        feedback.invalidate();
        assert_eq!(feedback.report(600_003, changed, 0), Some(u32::MAX));
        feedback.invalidate();
        assert_eq!(feedback.report(600_004, changed, 0), Some(0));
        assert!(crate::protocol::newer(0, u32::MAX));
    }
    #[test]
    fn packet_bursts_sample_once_per_interval_and_preserve_unknown() {
        let mut poll = Poll::default();
        let shape = |id| Sample::new(true, Some(id));
        assert_eq!(poll.read(0, || shape(8)), shape(8));
        for now in [0, 1, 100, 49_999] {
            assert_eq!(
                poll.read(now, || panic!("polled during throttle")),
                shape(8)
            );
        }
        assert_eq!(poll.read(50_000, || shape(9)), shape(9));
        assert_eq!(poll.read(100_000, Sample::default), Sample::default());
        assert_eq!(
            poll.read(100_001, || panic!("unknown must be cached")),
            Sample::default()
        );
        let hidden = Sample::new(false, Some(8));
        assert_eq!(poll.read(150_000, || hidden), hidden);
        let resized = Sample::new(false, Some(9));
        assert_eq!(resized.code, hidden.code);
        assert_ne!(resized, hidden);
        assert_eq!(poll.read(200_000, || resized), resized);
    }
    #[test]
    fn cursor_identities_preserve_visibility_resize_and_unknown_fallback() {
        let custom = Sample::new(true, None);
        assert_eq!(custom.code, Some(15));
        assert_eq!(custom.shape, None);
        assert_eq!(for_input(4, custom.code, custom.shape), Some(32512));
        let hidden = Sample::new(false, Some(8));
        assert_eq!(hidden.code, Some(0));
        assert_eq!(for_input(3, hidden.code, hidden.shape), Some(32644));
        assert_eq!(
            for_input(crate::control::RELATIVE, hidden.code, hidden.shape),
            None
        );
        assert_eq!(for_input(3, Some(0), None), Some(32512));
        assert_eq!(for_input(3, None, None), Some(32512));
        assert_eq!(for_input(3, Some(0), Some(255)), Some(32512));
        assert_eq!(for_input(0, Some(0), Some(8)), Some(32512));
        assert_eq!(
            for_input(crate::control::RELATIVE, Some(8), None),
            Some(32644)
        );
        assert_eq!(resource(Some(0)), None);
        for (i, id) in RESOURCES.iter().enumerate() {
            assert_eq!(resource(Some(i as u8 + 1)), Some(*id));
        }
        assert_eq!(resource(None), Some(32512));
        assert_eq!(resource(Some(255)), Some(32512));
        assert_eq!(resource(Some(8)), Some(32644));
    }
}

/// Normalize the host cursor within the selected capture output, including negative origins.
pub fn normalized(position: Option<(i32, i32)>, output: Option<[i32; 4]>) -> Option<[u16; 2]> {
    let (x, y) = position?;
    let [l, t, r, b] = output?;
    if r <= l || b <= t || x < l || y < t || x >= r || y >= b {
        return None;
    }
    Some([
        ((i64::from(x) - i64::from(l)) * 65535 / (i64::from(r) - i64::from(l) - 1).max(1)) as u16,
        ((i64::from(y) - i64::from(t)) * 65535 / (i64::from(b) - i64::from(t) - 1).max(1)) as u16,
    ])
}
#[cfg(test)]
mod position_tests {
    #[test]
    fn selected_monitor_origin_edges_and_unknown_are_preserved() {
        use super::normalized as n;
        assert_eq!(n(Some((-1920, 0)), Some([-1920, 0, 0, 1080])), Some([0, 0]));
        assert_eq!(
            n(Some((-1, 1079)), Some([-1920, 0, 0, 1080])),
            Some([65535, 65535])
        );
        assert_eq!(n(Some((0, 0)), Some([-1920, 0, 0, 1080])), None);
        assert_eq!(n(None, Some([0, 0, 1, 1])), None);
        assert_eq!(n(Some((0, 0)), None), None);
        assert_eq!(n(Some((0, 0)), Some([0, 0, 0, 0])), None);
        assert_eq!(n(Some((0, 0)), Some([0, 0, 1, 1])), Some([0, 0]));
    }
}

/// DXGI pointer metadata is valid only on a nonzero LastMouseUpdateTime.
/// Preserve the last valid plane across desktop-only frames; absence is unknown.
#[derive(Default)]
pub struct Composition {
    separate: Option<bool>,
}
impl Composition {
    pub fn update(
        &mut self,
        mouse_updated: bool,
        separate: bool,
        sample: impl FnOnce() -> Sample,
        output: [i32; 4],
    ) -> u8 {
        if mouse_updated {
            self.separate = Some(separate);
        }
        if self.separate == Some(true) {
            return 2;
        }
        let cursor = sample();
        if cursor.code == Some(0) {
            return 2;
        }
        let Some(position) = cursor.position else {
            return 0;
        };
        if normalized(Some(position), Some(output)).is_none() {
            return 2;
        }
        if self.separate == Some(false) && cursor.code.is_some() {
            1
        } else {
            0
        }
    }
}
#[cfg(test)]
mod composition_tests {
    use super::*;
    fn visible() -> Sample {
        Sample {
            position: Some((10, 20)),
            ..Sample::new(true, Some(1))
        }
    }
    #[test]
    fn desktop_only_frames_cannot_hide_a_separate_cursor() {
        let mut plane = Composition::default();
        let output = [0, 0, 1920, 1080];
        assert_eq!(plane.update(false, false, visible, output), 0);
        // A pointer-only event establishes the separate plane before any
        // desktop content needs encoding. Later zeroed metadata is ignored.
        assert_eq!(
            plane.update(
                true,
                true,
                || panic!("separate plane needs no cursor query"),
                output
            ),
            2
        );
        for _ in 0..120 {
            assert_eq!(plane.update(false, false, visible, output), 2);
        }
        assert_eq!(plane.update(true, false, visible, output), 1);
        assert_eq!(plane.update(false, true, visible, output), 1);
        assert_eq!(plane.update(true, true, visible, output), 2);
    }
    #[test]
    fn hidden_outside_and_unknown_samples_preserve_uncertainty() {
        let output = [0, 0, 1920, 1080];
        let mut plane = Composition::default();
        assert_eq!(plane.update(false, false, Sample::default, output), 0);
        assert_eq!(
            plane.update(false, false, || Sample::new(false, Some(1)), output),
            2
        );
        assert_eq!(plane.update(true, false, visible, [-1920, 0, 0, 1080]), 2);
        assert_eq!(plane.update(false, false, Sample::default, output), 0);
        assert_eq!(
            plane.update(
                false,
                false,
                || Sample {
                    code: None,
                    ..visible()
                },
                output
            ),
            0
        );
        assert_eq!(plane.update(false, false, visible, output), 1);
        assert_eq!(plane.update(true, true, Sample::default, output), 2);
        // Recreated duplication starts without a cached plane.
        assert_eq!(
            Composition::default().update(false, false, visible, output),
            0
        );
    }
}
