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
pub const RELEASE_HINT: &str = "Release captured input · Ctrl+Shift+G";
pub fn relative(input: u8) -> bool {
    input == evoparseq_core::control::RELATIVE
}
pub fn confine(controls: Controls, input: u8, focused: bool) -> bool {
    focused && input != 0 && (controls.capture.mouse() || relative(input))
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

/// Follow the same host-hidden cursor policy used by the dev desktop adapters.
pub fn host_input_mode(input: u8, cursor: Option<u8>, allowed: bool, follow: bool) -> Option<u8> {
    use evoparseq_core::control::{ABSOLUTE, RELATIVE};
    if !allowed || !follow || !matches!(input, ABSOLUTE | RELATIVE) {
        return None;
    }
    let mode = if cursor? == 0 { RELATIVE } else { ABSOLUTE };
    (mode != input).then_some(mode)
}
#[cfg(test)]
mod follow_tests {
    #[test]
    fn hidden_host_cursor_drives_camera_without_enabling_off_or_overriding_manual() {
        use super::host_input_mode as mode;
        assert_eq!(mode(3, Some(0), true, true), Some(4));
        assert_eq!(mode(4, Some(1), true, true), Some(3));
        assert_eq!(mode(4, Some(15), true, true), Some(3));
        assert_eq!(mode(3, Some(1), true, true), None);
        assert_eq!(mode(0, Some(0), true, true), None);
        assert_eq!(mode(3, None, true, true), None);
        assert_eq!(mode(3, Some(0), false, true), None);
        assert_eq!(mode(4, Some(1), true, false), None);
    }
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
