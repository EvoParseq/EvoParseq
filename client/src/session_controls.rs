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
#[cfg(test)]
mod tests {
    use super::*;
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
