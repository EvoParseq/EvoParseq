//! Session UI policy shared by presentation and native input adapters.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capture {
    #[default]
    None,
    Mouse,
    Keyboard,
    Both,
}
impl Capture {
    pub const ALL: [Self; 4] = [Self::None, Self::Mouse, Self::Keyboard, Self::Both];
    pub const fn mouse(self) -> bool {
        matches!(self, Self::Mouse | Self::Both)
    }
    pub const fn keyboard(self) -> bool {
        matches!(self, Self::Keyboard | Self::Both)
    }
}
impl std::fmt::Display for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            Self::Mouse => "Mouse",
            Self::Keyboard => "Keyboard",
            Self::Both => "Mouse and keyboard",
        })
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Controls {
    pub capture: Capture,
    pub overlay_hidden: bool,
}
pub const OVERLAY_HINT: &str = "Hide overlay completely · Ctrl+Shift+H";
pub const RELEASE_HINT: &str = "Toggle Absolute / Relative · Ctrl+Shift+G";
pub fn relative(input: u8) -> bool {
    input == evoparseq_core::control::RELATIVE
}
pub fn confine(controls: Controls, input: u8, focused: bool) -> bool {
    focused && input != 0 && (controls.capture.mouse() || relative(input))
}
/// Keep capture inside the stream client area. The native caption is outside
/// it; the inset excludes resize hit zones only while the camera cursor hides.
pub fn capture_rect(client: (i32, i32), inset: i32) -> Option<[i32; 4]> {
    if client.0 <= 0 || client.1 <= 0 || inset < 0 {
        return None;
    }
    let rect = [
        inset,
        inset,
        client.0.checked_sub(inset)?,
        client.1.checked_sub(inset)?,
    ];
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}
/// Clear only pixels outside the client, including both monochrome mask planes.
pub fn mask_cursor(
    image: &evoparseq_core::cursor_image::Image,
    [l, t, r, b]: [i32; 4],
) -> evoparseq_core::cursor_image::Image {
    let mut out = image.clone();
    let w = usize::from(image.width);
    let h = usize::from(image.height);
    let stride = w.div_ceil(32) * 4;
    for y in 0..h {
        for x in 0..w {
            if (l..r).contains(&(x as i32)) && (t..b).contains(&(y as i32)) {
                continue;
            }
            let i = y * stride + x / 8;
            let bit = 0x80 >> (x % 8);
            out.mask[i] |= bit;
            if out.color.is_empty() {
                out.mask[i + h * stride] &= !bit;
            } else {
                let p = (y * w + x) * 4;
                out.color[p..p + 4].fill(0);
            }
        }
    }
    out
}
#[test]
fn clipping_preserves_hotspot_and_visible_pixels() {
    for mono in [false, true] {
        let image = evoparseq_core::cursor_image::Image {
            width: 3,
            height: 3,
            hotspot: (1, 1),
            color: if mono { vec![] } else { vec![255; 36] },
            mask: if mono {
                [vec![0; 12], vec![255; 12]].concat()
            } else {
                vec![0; 12]
            },
        };
        let m = mask_cursor(&image, [1, 1, 2, 2]);
        assert_eq!(m.hotspot, (1, 1));
        assert_eq!(m.mask[4], 0xa0);
        assert_eq!(m.mask[0], 0xe0);
        if mono {
            assert_eq!(m.mask[16], 0x5f);
        } else {
            assert_eq!(&m.color[16..20], &[255; 4]);
            assert_eq!(m.color[0], 0);
        }
    }
}
pub fn forward_escape(controls: Controls, input: u8) -> bool {
    input != 0 && controls.capture.keyboard()
}
/// Release local capture while preserving view-only sessions and resetting relative counters.
pub fn release_capture(controls: &mut Controls, state: &mut evoparseq_core::control::State) {
    controls.capture = Capture::None;
    state.release();
    if relative(state.input) {
        state.input = evoparseq_core::control::ABSOLUTE;
        state.x = 0;
        state.y = 0;
    }
}
#[cfg(any(windows, target_os = "linux"))]
pub fn apply_controls(
    panel: &evoparseq_core::control::Panel,
    controls: &std::sync::Mutex<Controls>,
    saved: &std::sync::Mutex<Option<Capture>>,
    value: Controls,
) {
    if value.capture != Capture::None {
        saved.lock().unwrap().take();
    }
    panel.release();
    *controls.lock().unwrap() = value;
}

#[cfg(any(windows, target_os = "linux"))]
pub fn release_relative(
    panel: &evoparseq_core::control::Panel,
    saved: &std::sync::Mutex<Option<Capture>>,
    controls: &mut Controls,
) {
    *saved.lock().unwrap() = Some(controls.capture);
    panel.change(|s| release_capture(controls, s));
}

#[cfg(any(windows, target_os = "linux"))]
pub fn restore_relative(
    controls: &std::sync::Mutex<Controls>,
    saved: &std::sync::Mutex<Option<Capture>>,
    panel: &evoparseq_core::control::Panel,
    automatic: &std::sync::atomic::AtomicBool,
) -> bool {
    if !enter_relative(panel, automatic) {
        return false;
    }
    let restore = saved.lock().unwrap().take();
    if let Some(capture) = restore {
        controls.lock().unwrap().capture = capture;
    }
    true
}

#[cfg(any(windows, target_os = "linux"))]
pub fn enter_relative(
    panel: &evoparseq_core::control::Panel,
    automatic: &std::sync::atomic::AtomicBool,
) -> bool {
    use evoparseq_core::control::{ABSOLUTE, RELATIVE};
    if !panel
        .stats
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|s| s.permissions[0])
    {
        return false;
    }
    let mut switched = false;
    panel.change(|s| {
        if s.input == ABSOLUTE {
            automatic.store(false, std::sync::atomic::Ordering::Release);
            s.release();
            s.input = RELATIVE;
            s.x = 0;
            s.y = 0;
            switched = true;
        }
    });
    switched
}

#[cfg(any(windows, target_os = "linux"))]
pub fn follow_host_input(
    panel: &evoparseq_core::control::Panel,
    automatic_input: &std::sync::atomic::AtomicBool,
) -> bool {
    use std::sync::atomic::Ordering;
    if !automatic_input.load(Ordering::Acquire) {
        return false;
    }
    let report = panel
        .stats
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| !s.hidden_during_drag)
        .map(|s| (s.cursor, s.permissions[0]));
    let Some((cursor, allowed)) = report else {
        return false;
    };
    let state = panel.state();
    if let Some(mode) = crate::session_controls::host_input_mode(
        state.input,
        cursor,
        allowed,
        automatic_input.load(Ordering::Acquire),
        state.buttons,
    ) {
        let mut changed = false;
        panel.change(|s| {
            if s.input != state.input
                || s.buttons != state.buttons
                || !automatic_input.load(Ordering::Acquire)
            {
                return;
            }
            log::info!(target: evoparseq_core::diagnostics::TARGET,
                "input_toggle source=host_cursor mode={mode}");
            s.x = 0;
            s.y = 0;
            s.input = mode;
            changed = true;
        });

        return changed;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn shortcut_restores_only_authorized_capture_and_preserves_overlay() {
        use evoparseq_core::control::{Panel, Stats, ABSOLUTE, RELATIVE};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        };
        for capture in Capture::ALL {
            let panel = Panel::default();
            let automatic = AtomicBool::new(true);
            let saved = Mutex::new(None);
            let original = Controls {
                capture,
                overlay_hidden: true,
            };
            let controls = Mutex::new(original);
            panel.change(|s| s.input = RELATIVE);
            let mut value = original;
            release_relative(&panel, &saved, &mut value);
            apply_controls(&panel, &controls, &saved, value);
            assert_eq!(panel.state().input, ABSOLUTE);
            assert_eq!(controls.lock().unwrap().capture, Capture::None);
            assert!(!restore_relative(&controls, &saved, &panel, &automatic));
            assert_eq!(*saved.lock().unwrap(), Some(capture));
            *panel.stats.lock().unwrap() = Some(Stats {
                permissions: [true, false, false],
                ..Default::default()
            });
            assert!(restore_relative(&controls, &saved, &panel, &automatic));
            assert!(!automatic.load(Ordering::Acquire));
            assert_eq!(panel.state().input, RELATIVE);
            assert_eq!(*controls.lock().unwrap(), original);
            assert_eq!(*saved.lock().unwrap(), None);
            assert!(!restore_relative(&controls, &saved, &panel, &automatic));
            *saved.lock().unwrap() = Some(capture);
            apply_controls(
                &panel,
                &controls,
                &saved,
                Controls {
                    capture: Capture::Keyboard,
                    ..original
                },
            );
            assert_eq!(*saved.lock().unwrap(), None);
        }
    }
    #[test]
    fn camera_capture_excludes_caption_and_resize_edges_for_both_preferences() {
        let controls = Controls::default();
        for input in [3, 4] {
            let effective = host_input_mode(input, Some(0), true, true, 0).unwrap_or(input);
            assert!(confine(controls, effective, true));
            assert!(!confine(controls, effective, false));
            let mut released = evoparseq_core::control::State {
                input: effective,
                ..Default::default()
            };
            let mut prefs = controls;
            release_capture(&mut prefs, &mut released);
            assert!(!confine(prefs, released.input, true));
        }
        assert_eq!(capture_rect((1024, 768), 7), Some([7, 7, 1017, 761]));
        assert_eq!(capture_rect((1920, 1080), 14), Some([14, 14, 1906, 1066]));
        assert_eq!(capture_rect((640, 480), 11), Some([11, 11, 629, 469]));
        assert_eq!(capture_rect((640, 480), 0), Some([0, 0, 640, 480]));
        for (size, inset) in [((0, 10), 0), ((10, 0), 0), ((10, 10), -1), ((10, 10), 5)] {
            assert_eq!(capture_rect(size, inset), None);
        }
    }
    #[test]
    fn release_shortcut_preserves_off_and_resets_only_relative_coordinates() {
        for mode in [
            0,
            2,
            evoparseq_core::control::ABSOLUTE,
            evoparseq_core::control::RELATIVE,
        ] {
            for capture in Capture::ALL {
                let mut controls = Controls {
                    capture,
                    overlay_hidden: true,
                };
                let mut state = evoparseq_core::control::State {
                    input: mode,
                    x: 500,
                    y: 600,
                    buttons: 3,
                    ..Default::default()
                };
                state.key(29, true);
                release_capture(&mut controls, &mut state);
                assert_eq!(controls.capture, Capture::None);
                assert!(controls.overlay_hidden);
                assert_eq!(
                    state.input,
                    if relative(mode) {
                        evoparseq_core::control::ABSOLUTE
                    } else {
                        mode
                    }
                );
                assert_eq!(state.buttons, 0);
                assert!(!state.pressed(29));
                if relative(mode) {
                    assert_eq!((state.x, state.y), (0, 0));
                }
            }
        }
    }
    #[test]
    fn capture_modes_are_independent_and_roundtrip_without_platform_handles() {
        for (i, capture) in Capture::ALL.into_iter().enumerate() {
            assert_eq!(capture.mouse(), i == 1 || i == 3);
            assert_eq!(capture.keyboard(), i >= 2);
            let controls = Controls {
                capture,
                overlay_hidden: true,
            };
            assert_eq!(
                serde_json::from_str::<Controls>(&serde_json::to_string(&controls).unwrap())
                    .unwrap(),
                controls
            );
            assert_eq!(confine(controls, 3, true), capture.mouse());
            assert!(!confine(controls, 3, false));
            assert!(!confine(controls, 0, true));
            assert_eq!(forward_escape(controls, 3), capture.keyboard());
            assert!(!forward_escape(controls, 0));
            assert!(!capture.to_string().is_empty());
        }
        assert!(confine(Controls::default(), 4, true));
        assert!(!confine(Controls::default(), 4, false));
        assert!(!relative(3));
        assert_eq!(
            serde_json::from_str::<Controls>("{}").unwrap(),
            Controls::default()
        );
        assert!(serde_json::from_str::<Controls>(r#"{"capture":"invalid"}"#).is_err());
        assert!(serde_json::from_str::<Controls>(r#"{"unknown":true}"#).is_err());
    }
}

/// Missing visibility remains unknown; only a known visible native cursor
/// supplies an absolute desktop target alongside relative camera counters.
pub fn relative_desktop_pointer(input: u8, cursor: Option<u8>) -> bool {
    input == evoparseq_core::control::RELATIVE && cursor.is_some_and(|cursor| cursor != 0)
}
/// Follow the same host-hidden cursor policy used by the dev desktop adapters.
pub fn host_input_mode(
    input: u8,
    cursor: Option<u8>,
    allowed: bool,
    follow: bool,
    buttons: u8,
) -> Option<u8> {
    use evoparseq_core::control::{ABSOLUTE, RELATIVE};
    if !allowed || !follow || !matches!(input, ABSOLUTE | RELATIVE) {
        return None;
    }
    let mode = if cursor? == 0 { RELATIVE } else { ABSOLUTE };
    // Locking a Wayland pointer freezes its absolute position until unlock.
    // Keep the initiating coordinates and release in the same coordinate system.
    if (input == ABSOLUTE && buttons & 1 != 0) || (input == RELATIVE && buttons != 0) {
        return None;
    }
    (mode != input).then_some(mode)
}
#[cfg(test)]
mod follow_tests {
    use super::CursorAnchor;
    #[test]
    fn only_a_known_visible_relative_cursor_uses_desktop_coordinates() {
        for input in [0, 3, 4] {
            for cursor in [None, Some(0), Some(1), Some(15)] {
                assert_eq!(
                    super::relative_desktop_pointer(input, cursor),
                    input == 4 && matches!(cursor, Some(1 | 15))
                );
            }
        }
    }
    #[test]
    fn relative_cursor_anchors_once_without_rewinding_on_position_or_shape_reports() {
        let mut anchor = CursorAnchor::default();
        assert!(!anchor.observe(3, Some(1), 0));
        assert!(anchor.observe(4, Some(1), 0));
        anchor.aligned();
        for shape in [1, 2, 8, 15, 1] {
            assert!(!anchor.observe(4, Some(shape), 0));
        }
        assert!(!anchor.observe(4, Some(0), 0));
        assert!(!anchor.observe(4, None, 0));
        assert!(anchor.observe(4, Some(15), 0));
        anchor.aligned();
        assert!(!anchor.observe(4, Some(15), 0));
        assert!(anchor.observe(3, Some(1), 0));
        anchor.aligned();
        assert!(!anchor.observe(3, Some(1), 0));
    }
    #[test]
    fn anchors_wait_for_valid_reports_and_button_release_and_reset_on_focus_loss() {
        let mut anchor = CursorAnchor::default();
        assert!(!anchor.observe(4, None, 0));
        assert!(!anchor.observe(4, Some(1), 1));
        assert!(!anchor.allows_desktop(1, false));
        assert!(anchor.allows_desktop(1, true));
        assert!(anchor.allows_desktop(0, false));
        assert!(anchor.observe(4, Some(1), 0));
        // Missing geometry/position does not acknowledge the pending alignment.
        assert!(anchor.observe(4, Some(1), 0));
        anchor.aligned();
        assert!(anchor.allows_desktop(1, false));
        anchor.reset();
        assert!(anchor.observe(4, Some(1), 0));
        assert!(!anchor.observe(0, Some(1), 0));
        assert!(!anchor.observe(2, Some(1), 0));
        assert!(!anchor.observe(3, Some(1), 0));
    }
    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn absolute_drag_keeps_release_point_until_fresh_camera_feedback() {
        use evoparseq_core::control::{Panel, Stats, ABSOLUTE, RELATIVE};
        let panel = Panel::default();
        let follow = std::sync::atomic::AtomicBool::new(true);
        let feedback = |cursor, drag| {
            *panel.stats.lock().unwrap() = Some(Stats {
                cursor: Some(cursor),
                hidden_during_drag: drag,
                permissions: [true, false, false],
                ..Default::default()
            });
        };
        panel.change(|s| {
            s.input = ABSOLUTE;
            s.buttons = 1;
            s.x = 100;
            s.y = 200;
        });
        feedback(0, false);
        assert!(!super::follow_host_input(&panel, &follow));
        feedback(0, true);
        panel.change(|s| {
            s.x = 52000;
            s.y = 60000;
            s.buttons = 0;
        });
        assert!(!super::follow_host_input(&panel, &follow));
        feedback(15, false);
        assert!(!super::follow_host_input(&panel, &follow));
        let end = panel.state();
        assert_eq!(
            (end.input, end.x, end.y, end.buttons),
            (ABSOLUTE, 52000, 60000, 0)
        );
        feedback(0, false);
        assert!(super::follow_host_input(&panel, &follow));
        assert_eq!(panel.state().input, RELATIVE);
    }
    #[test]
    fn hidden_host_cursor_drives_camera_without_enabling_off_or_overriding_manual() {
        use super::host_input_mode as mode;
        assert_eq!(mode(4, Some(1), true, true, 1), None);
        assert_eq!(mode(4, Some(1), true, true, 0), Some(3));
        assert_eq!(mode(3, Some(0), true, true, 1), None);
        assert_eq!(mode(3, Some(0), true, true, 3), None);
        assert_eq!(mode(3, Some(0), true, true, 2), Some(4));
        assert_eq!(mode(3, Some(0), true, true, 0), Some(4));
        assert_eq!(mode(4, Some(1), true, true, 0), Some(3));
        assert_eq!(mode(4, Some(15), true, true, 0), Some(3));
        assert_eq!(mode(3, Some(1), true, true, 0), None);
        assert_eq!(mode(0, Some(0), true, true, 0), None);
        assert_eq!(mode(3, None, true, true, 0), None);
        assert_eq!(mode(3, Some(0), false, true, 0), None);
        assert_eq!(mode(4, Some(1), true, false, 0), None);
    }
}

/// Host coordinates anchor a cursor once at a mode/visibility transition.
/// Delayed position reports must never continuously warp a moving local cursor.
#[derive(Default)]
pub struct CursorAnchor {
    input: u8,
    hidden: Option<bool>,
    pending: bool,
}
impl CursorAnchor {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn observe(&mut self, input: u8, cursor: Option<u8>, buttons: u8) -> bool {
        use evoparseq_core::control::{ABSOLUTE, RELATIVE};
        if !matches!(input, ABSOLUTE | RELATIVE) {
            self.reset();
            return false;
        }
        if input != self.input {
            self.pending = input == RELATIVE || self.input == RELATIVE;
            self.input = input;
        }
        let Some(cursor) = cursor else {
            return false;
        };
        if cursor != 0 && self.hidden == Some(true) && input == RELATIVE {
            self.pending = true;
        }
        self.hidden = Some(cursor == 0);
        self.pending && cursor != 0 && buttons == 0
    }
    /// A camera-to-desktop handover cannot synthesize a button release while
    /// alignment is deferred. Released input may still wake an unready desktop.
    pub fn allows_desktop(&self, buttons: u8, mapped_target: bool) -> bool {
        mapped_target || buttons == 0 || !self.pending
    }
    pub fn aligned(&mut self) {
        self.pending = false;
    }
}

/// A single VDD can withdraw its cursor plane while Windows draws a window
/// drag in the desktop. Respect that hide request only for the live gesture.
/// This is local display policy, not proof of how a video frame was composed.
pub fn suppress_local_cursor(
    state: &evoparseq_core::control::State,
    stats: &evoparseq_core::control::Stats,
) -> bool {
    use evoparseq_core::control::{display_count, ABSOLUTE};
    stats.cursor_embedded == Some(true)
        || (state.input == ABSOLUTE
            && state.buttons & 1 != 0
            && stats.hidden_during_drag
            && stats.cursor == Some(0)
            && stats.display == 2
            && display_count(state.display) == 1)
}

#[test]
fn single_vdd_hide_request_ends_with_the_drag_even_before_new_feedback() {
    use evoparseq_core::control::{Panel, Stats, ABSOLUTE, RELATIVE};
    let mut state = Panel::default().state();
    state.input = ABSOLUTE;
    state.display = 2;
    state.buttons = 1;
    let mut stats = Stats {
        display: 2,
        cursor: Some(0),
        cursor_embedded: Some(false),
        hidden_during_drag: true,
        ..Default::default()
    };
    assert!(suppress_local_cursor(&state, &stats));
    for buttons in [0, 2, 4] {
        state.buttons = buttons;
        assert!(!suppress_local_cursor(&state, &stats));
    }
    state.buttons = 1;
    for input in [0, RELATIVE] {
        state.input = input;
        assert!(!suppress_local_cursor(&state, &stats));
    }
    state.input = ABSOLUTE;
    for display in [4, 5] {
        state.display = display;
        assert!(!suppress_local_cursor(&state, &stats));
    }
    state.display = 2;
    stats.display = 0;
    assert!(!suppress_local_cursor(&state, &stats));
    stats.display = 2;
    stats.hidden_during_drag = false;
    assert!(!suppress_local_cursor(&state, &stats));
    stats.hidden_during_drag = true;
    for cursor in [None, Some(1), Some(15)] {
        stats.cursor = cursor;
        assert!(!suppress_local_cursor(&state, &stats));
    }
    stats.cursor_embedded = Some(true);
    state.buttons = 0;
    assert!(suppress_local_cursor(&state, &stats));
}

pub type CursorSignature = (
    Option<u8>,
    Option<u8>,
    Option<u32>,
    Option<[u16; 2]>,
    Option<bool>,
    u32,
);
pub fn cursor_signature(stats: &evoparseq_core::control::Stats, ack: u32) -> CursorSignature {
    (
        stats.cursor,
        stats.cursor_shape,
        stats.cursor_revision,
        stats.cursor_position,
        stats.cursor_embedded,
        ack,
    )
}
#[cfg(test)]
mod signature_tests {
    #[test]
    fn host_position_and_capture_composition_refresh_even_when_shape_is_unchanged() {
        use super::cursor_signature as signature;
        let mut stats = evoparseq_core::control::Stats::default();
        let old = signature(&stats, 0);
        stats.cursor_position = Some([100, 200]);
        let moved = signature(&stats, 0);
        assert_ne!(old, moved);
        stats.cursor_embedded = Some(true);
        let baked = signature(&stats, 0);
        assert_ne!(moved, baked);
        assert_ne!(baked, signature(&stats, 1));
        assert_eq!(signature(&stats, 1), signature(&stats, 1));
    }
}
