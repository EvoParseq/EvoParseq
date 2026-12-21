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
/// A VDD can hide its hardware plane while Windows still displays a
/// pointer on the captured desktop. Never import another monitor's cursor.
#[cfg(any(all(windows, feature = "devices"), test))]
pub(crate) fn desktop_override(
    driver: Sample,
    desktop: impl FnOnce() -> Sample,
    output: Option<[i32; 4]>,
) -> bool {
    driver.code == Some(0) && visible_on_output(desktop(), output)
}
#[cfg(any(all(windows, feature = "host-capture"), test))]
pub(crate) fn visible_on_output(desktop: Sample, output: Option<[i32; 4]>) -> bool {
    desktop.code.is_some_and(|id| id != 0) && normalized(desktop.position, output).is_some()
}

#[cfg(any(all(windows, feature = "host-capture"), test))]
pub(crate) fn cursorless_reason(
    composition: u8,
    hdr: bool,
    attempted: bool,
    conflict: impl FnOnce() -> bool,
) -> Option<&'static str> {
    if hdr || attempted {
        return None;
    }
    match composition {
        1 => Some("embedded_pointer"),
        0 if conflict() => Some("vdd_hidden_windows_visible"),
        _ => None,
    }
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
    windows_sample(true)
}
#[cfg(windows)]
pub(crate) fn windows_sample(with_shape: bool) -> Sample {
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
        // Composition only needs visibility and position. Avoid shape
        // lookup on the capture thread, especially with no DXGI mouse events.
        if !with_shape {
            return Sample {
                position,
                ..Sample::new(info.flags == CURSOR_SHOWING, None)
            };
        }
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
    /// Resolve capture and cursor suppression from the same desktop snapshot.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn capture_decision(
        &mut self,
        dxgi: Option<bool>,
        driver: Option<bool>,
        sample: impl FnOnce() -> Sample,
        output: [i32; 4],
        hdr: bool,
        attempted: bool,
    ) -> (u8, Option<&'static str>) {
        let mut desktop = Sample::default();
        let composition = self.update_plane(
            dxgi.is_some(),
            dxgi.unwrap_or_default(),
            driver,
            || {
                desktop = sample();
                desktop
            },
            output,
        );
        let reason = cursorless_reason(composition, hdr, attempted, || {
            driver == Some(false) && visible_on_output(desktop, Some(output))
        });
        (composition, reason)
    }

    pub fn update(
        &mut self,
        mouse_updated: bool,
        separate: bool,
        sample: impl FnOnce() -> Sample,
        output: [i32; 4],
    ) -> u8 {
        self.update_plane(mouse_updated, separate, None, sample, output)
    }
    pub(crate) fn update_plane(
        &mut self,
        mouse_updated: bool,
        separate: bool,
        driver: Option<bool>,
        sample: impl FnOnce() -> Sample,
        output: [i32; 4],
    ) -> u8 {
        if mouse_updated {
            self.separate = Some(separate);
        }
        if driver == Some(true) || self.separate == Some(true) {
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
    fn hidden_plane_on_desktop_then_camera_then_desktop() {
        let mut plane = Composition::default();
        let bounds = [0, 0, 1920, 1080];
        let decision = |plane: &mut Composition, sample: Sample, attempted| {
            plane.capture_decision(None, Some(false), || sample, bounds, false, attempted)
        };
        assert_eq!(
            decision(&mut plane, visible(), false),
            (0, Some("vdd_hidden_windows_visible"))
        );
        assert_eq!(
            decision(&mut plane, Sample::new(false, None), false),
            (2, None)
        );
        assert_eq!(decision(&mut plane, visible(), true), (0, None));
        assert_eq!(decision(&mut plane, Sample::default(), false), (0, None));
        assert_eq!(
            plane.capture_decision(None, Some(false), visible, bounds, true, false),
            (0, None)
        );
        assert_eq!(
            plane.capture_decision(Some(false), Some(false), visible, bounds, false, false),
            (1, Some("embedded_pointer"))
        );
        assert_eq!(
            plane.capture_decision(Some(true), Some(false), || panic!(), bounds, false, false),
            (2, None)
        );
        assert_eq!(decision(&mut plane, visible(), false), (2, None));
    }

    #[test]
    fn vdd_visibility_and_capture_composition_are_independent() {
        let mut plane = Composition::default();
        let bounds = [0, 0, 1920, 1080];
        assert_eq!(
            plane.update_plane(true, false, Some(true), || panic!(), bounds),
            2
        );
        assert_eq!(
            plane.update_plane(false, false, Some(false), visible, bounds),
            1
        );
        assert_eq!(
            plane.update_plane(true, true, Some(false), || panic!(), bounds),
            2
        );
        let hidden = Sample::new(false, None);
        let output = Some([0, 0, 1920, 1080]);
        assert!(desktop_override(hidden, visible, output));
        assert!(!desktop_override(hidden, || hidden, output));
        assert!(!desktop_override(visible(), || panic!(), output));
        assert!(!desktop_override(hidden, Sample::default, output));
        assert!(!desktop_override(
            hidden,
            || Sample::new(true, None),
            output
        ));
        assert!(!desktop_override(hidden, visible, None));
        assert!(!desktop_override(
            hidden,
            visible,
            Some([-1920, 0, 0, 1080])
        ));
        assert_eq!(
            cursorless_reason(0, false, false, || true),
            Some("vdd_hidden_windows_visible")
        );
        assert_eq!(cursorless_reason(0, false, false, || false), None);
        assert_eq!(
            cursorless_reason(1, false, false, || panic!()),
            Some("embedded_pointer")
        );
        assert_eq!(cursorless_reason(2, false, false, || panic!()), None);
        for state in [0, 1, 2] {
            assert_eq!(cursorless_reason(state, true, false, || panic!()), None);
            assert_eq!(cursorless_reason(state, false, true, || panic!()), None);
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
