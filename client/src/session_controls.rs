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
pub fn switched(input: u8, allowed: bool) -> Option<u8> {
    use evoparseq_core::control::{ABSOLUTE, RELATIVE};
    match (allowed, input) {
        (true, ABSOLUTE) => Some(RELATIVE),
        (true, RELATIVE) => Some(ABSOLUTE),
        _ => None,
    }
}
#[test]
fn switch_requires_active_permitted_input() {
    assert_eq!(switched(3, true), Some(4));
    assert_eq!(switched(4, true), Some(3));
    assert_eq!(switched(0, true), None);
    assert_eq!(switched(3, false), None);
}
pub fn relative(input: u8) -> bool {
    input == evoparseq_core::control::RELATIVE
}
pub fn confine(controls: Controls, input: u8, focused: bool, camera: bool) -> bool {
    focused && input != 0 && ((camera && controls.capture.mouse()) || relative(input))
}
/// During an absolute drag the local hotspot must stop at exactly the
/// same pixels as the remote pointer. Relative desktop pointing still
/// needs vertical access to the session controls outside the image.
pub fn pointer_bounds(client: [i32; 4], video: Option<[i32; 4]>, absolute_drag: bool) -> [i32; 4] {
    match video {
        Some(rect) if absolute_drag => rect,
        Some([l, _, r, _]) => [l, client[1], r, client[3]],
        None => client,
    }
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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drag_matches_video_on_both_axes_and_preserves_relative_overlay_access() {
        let client = [0, 0, 800, 600];
        for source in [(1920, 1080), (600, 900), (800, 600)] {
            let rect = crate::viewport::Viewport {
                source,
                client: (800, 600),
            }
            .rect()
            .unwrap();
            assert_eq!(pointer_bounds(client, Some(rect), true), rect);
            assert_eq!(
                pointer_bounds(client, Some(rect), false),
                [rect[0], 0, rect[2], 600]
            );
        }
        assert_eq!(pointer_bounds(client, None, true), client);
    }
    #[test]
    fn camera_capture_excludes_caption_and_resize_edges_for_both_preferences() {
        let controls = Controls::default();
        for input in [3, 4] {
            let effective = host_input_mode(input, Some(0), true, true, 0, true).unwrap_or(input);
            assert!(confine(controls, effective, true, true));
            assert!(!confine(controls, effective, false, true));
            let mut released = evoparseq_core::control::State {
                input: effective,
                ..Default::default()
            };
            let mut prefs = controls;
            release_capture(&mut prefs, &mut released);
            assert!(!confine(prefs, released.input, true, true));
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
    fn release_keeps_absolute_free_until_explicit_switch() {
        for capture in Capture::ALL {
            let mut prefs = Controls {
                capture,
                ..Default::default()
            };
            let mut state = evoparseq_core::control::State {
                input: 4,
                ..Default::default()
            };
            release_capture(&mut prefs, &mut state);
            assert!(!confine(prefs, state.input, true, true));
            assert_eq!(switched(state.input, true), Some(4));
            assert_eq!(switched(state.input, false), None);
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
            assert_eq!(confine(controls, 3, true, true), capture.mouse());
            assert!(!confine(controls, 3, true, false));
            assert!(confine(controls, 4, true, false));
            assert!(!confine(controls, 3, false, true));
            assert!(!confine(controls, 0, true, true));
            assert_eq!(forward_escape(controls, 3), capture.keyboard());
            assert!(!forward_escape(controls, 0));
            assert!(!capture.to_string().is_empty());
        }
        assert!(confine(Controls::default(), 4, true, true));
        assert!(!confine(Controls::default(), 4, false, true));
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
/// A hidden cursor alone is not evidence of camera input.
pub fn host_input_mode(
    input: u8,
    cursor: Option<u8>,
    allowed: bool,
    follow: bool,
    buttons: u8,
    camera: bool,
) -> Option<u8> {
    use evoparseq_core::control::{ABSOLUTE, RELATIVE};
    if !allowed || !follow || !matches!(input, ABSOLUTE | RELATIVE) {
        return None;
    }
    let mode = if cursor? == 0 && camera {
        RELATIVE
    } else {
        ABSOLUTE
    };
    if input == RELATIVE && mode == ABSOLUTE && buttons != 0 {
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
    fn only_a_confirmed_camera_can_override_desktop_input() {
        for hidden in [None, Some(0), Some(1)] {
            assert_eq!(
                super::host_input_mode(3, hidden, true, true, 0, false),
                None
            );
        }
        let mode = |input, cursor, allowed, follow, buttons| {
            super::host_input_mode(input, cursor, allowed, follow, buttons, true)
        };
        assert_eq!(mode(3, Some(0), true, true, 0), Some(4));
        assert_eq!(mode(3, Some(0), true, false, 0), None);
        assert_eq!(mode(4, Some(1), true, true, 1), None);
        assert_eq!(mode(4, Some(1), true, true, 0), Some(3));
        assert_eq!(mode(4, Some(1), true, false, 0), None);
        assert_eq!(mode(0, Some(0), true, true, 0), None);
        assert_eq!(mode(3, None, true, true, 0), None);
        assert_eq!(mode(3, Some(0), false, true, 0), None);
        assert_eq!(
            super::host_input_mode(4, Some(0), true, true, 0, false),
            Some(3)
        );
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

pub type CursorSignature = (
    Option<u8>,
    Option<u8>,
    Option<u32>,
    Option<[u16; 2]>,
    Option<bool>,
    bool,
    u32,
);
pub fn cursor_signature(stats: &evoparseq_core::control::Stats, ack: u32) -> CursorSignature {
    (
        stats.cursor,
        stats.cursor_shape,
        stats.cursor_revision,
        stats.cursor_position,
        stats.cursor_embedded,
        stats.camera_hint == Some(true),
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
        stats.camera_hint = Some(true);
        assert_ne!(baked, signature(&stats, 0));
        assert_ne!(baked, signature(&stats, 1));
        assert_eq!(signature(&stats, 1), signature(&stats, 1));
    }
}
