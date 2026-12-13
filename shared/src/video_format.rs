//! Protocol-independent decoded sample layout and negotiated HEVC preferences.
//! Native image formats and graphics operations belong to the target adapter.
use anyhow::{ensure, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub full_chroma: bool,
    pub ten_bit: bool,
}
impl Format {
    pub const NV12: Self = Self {
        full_chroma: false,
        ten_bit: false,
    };
    pub fn hevc(profile: u8, chroma: u8, luma: u8, color: u8, separate: bool) -> Result<Self> {
        ensure!(
            matches!(chroma, 1 | 3) && !separate,
            "HEVC requires interleaved-color 4:2:0 or 4:4:4 pictures"
        );
        ensure!(
            matches!(luma, 0 | 2) && luma == color,
            "HEVC requires matching 8/10-bit samples"
        );
        ensure!(
            matches!(
                (profile, chroma, luma),
                (1, 1, 0) | (2, 1, 0 | 2) | (4, 3, 0 | 2)
            ),
            "Unsupported HEVC profile/chroma/depth combination"
        );
        Ok(Self {
            full_chroma: chroma == 3,
            ten_bit: luma == 2,
        })
    }
    pub fn chroma(self) -> &'static str {
        if self.full_chroma {
            "4:4:4"
        } else {
            "4:2:0"
        }
    }
    pub fn depth(self) -> u8 {
        if self.ten_bit {
            10
        } else {
            8
        }
    }
    pub fn hevc_profile(self) -> u32 {
        if self.full_chroma {
            4
        } else if self.ten_bit {
            2
        } else {
            1
        }
    }
    pub fn crop_unit(self) -> u32 {
        if self.full_chroma {
            1
        } else {
            2
        }
    }
    pub fn renderer(self) -> &'static str {
        match (self.full_chroma, self.ten_bit) {
            (false, false) => "Vulkan / NV12 conversion",
            (false, true) => "Vulkan / P010 conversion",
            (true, false) => "Vulkan / YUV444 conversion",
            (true, true) => "Vulkan / YUV444 10-bit conversion",
        }
    }
    pub fn surface(self) -> &'static str {
        match (self.full_chroma, self.ten_bit) {
            (false, false) => "Original Vulkan NV12 decoder image",
            (false, true) => "Original Vulkan P010 decoder image",
            (true, false) => "Original Vulkan YUV444 decoder image",
            (true, true) => "Original Vulkan YUV444 10-bit decoder image",
        }
    }
}

/// Measured profile AND original-surface presentation support, never GPU-brand guesses.
#[derive(Clone, Copy, Debug, Default)]
pub struct Capabilities {
    pub hevc8: bool,
    pub hevc10: bool,
    pub full8: bool,
    pub full10: bool,
}
impl Capabilities {
    /// Ask for full-chroma layouts only after basic HEVC/depth support exists.
    /// The adapter must check decode AND presentation for the supplied format.
    pub fn query(hevc8: bool, hevc10: bool, mut available: impl FnMut(Format) -> bool) -> Self {
        Self {
            hevc8,
            hevc10,
            full8: hevc8
                && available(Format {
                    full_chroma: true,
                    ten_bit: false,
                }),
            full10: hevc10
                && available(Format {
                    full_chroma: true,
                    ten_bit: true,
                }),
        }
    }
    pub fn full_chroma(self, ten_bit: bool) -> bool {
        if ten_bit {
            self.hevc10 && self.full10
        } else {
            self.hevc8 && self.full8
        }
    }
    pub fn select(self, hevc: bool, ten_bit: bool, full_chroma: bool) -> Selection {
        let hevc = hevc && self.hevc8;
        let ten_bit = hevc && ten_bit && self.hevc10;
        Selection {
            hevc,
            format: Format {
                ten_bit,
                full_chroma: hevc && full_chroma && self.full_chroma(ten_bit),
            },
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub hevc: bool,
    pub format: Format,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsupported_depths_never_reach_the_native_full_chroma_query() {
        for hevc8 in [false, true] {
            for hevc10 in [false, true] {
                for accepted in [false, true] {
                    let mut queried = Vec::new();
                    let caps = Capabilities::query(hevc8, hevc10, |format| {
                        queried.push(format);
                        accepted
                    });
                    assert_eq!(queried.len(), usize::from(hevc8) + usize::from(hevc10));
                    assert_eq!(queried.iter().any(|f| f.ten_bit), hevc10);
                    assert_eq!(queried.iter().any(|f| !f.ten_bit), hevc8);
                    assert!(queried.iter().all(|f| f.full_chroma));
                    assert_eq!(caps.full8, hevc8 && accepted);
                    assert_eq!(caps.full10, hevc10 && accepted);
                }
            }
        }
    }
    #[test]
    fn hevc_layout_rejects_mismatched_profiles_depths_and_separate_planes() {
        for profile in 0..=5 {
            for chroma in 0..=3 {
                for luma in 0..=4 {
                    for color in 0..=4 {
                        for separate in [false, true] {
                            let expected = !separate
                                && matches!(
                                    (profile, chroma, luma),
                                    (1, 1, 0) | (2, 1, 0 | 2) | (4, 3, 0 | 2)
                                )
                                && color == luma;
                            let actual = Format::hevc(profile, chroma, luma, color, separate);
                            assert_eq!(actual.is_ok(), expected);
                            if let Ok(format) = actual {
                                assert_eq!(format.full_chroma, chroma == 3);
                                assert_eq!(format.depth(), luma + 8);
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn color_layout_keeps_crop_units_and_accurate_processing_names() {
        assert_eq!(Format::NV12, Format::hevc(1, 1, 0, 0, false).unwrap());
        for full_chroma in [false, true] {
            for ten_bit in [false, true] {
                let f = Format {
                    full_chroma,
                    ten_bit,
                };
                assert_eq!(f.chroma(), if full_chroma { "4:4:4" } else { "4:2:0" });
                assert_eq!(f.depth(), if ten_bit { 10 } else { 8 });
                assert_eq!(f.crop_unit(), if full_chroma { 1 } else { 2 });
                assert_eq!(
                    f.hevc_profile(),
                    if full_chroma {
                        4
                    } else if ten_bit {
                        2
                    } else {
                        1
                    }
                );
                assert!(f.renderer().ends_with("conversion"));
                assert!(f.surface().starts_with("Original Vulkan "));
                assert_eq!(f.renderer().contains("444"), full_chroma);
                assert_eq!(f.surface().contains("444"), full_chroma);
                assert_eq!(
                    f.surface().contains("10-bit") || f.surface().contains("P010"),
                    ten_bit
                );
            }
        }
    }
    #[test]
    fn both_protocols_only_request_profiles_with_measured_decode_and_render_support() {
        for mask in 0..16 {
            for hevc in [false, true] {
                for ten in [false, true] {
                    for full in [false, true] {
                        let caps = Capabilities {
                            hevc8: mask & 1 != 0,
                            hevc10: mask & 2 != 0,
                            full8: mask & 4 != 0,
                            full10: mask & 8 != 0,
                        };
                        let s = caps.select(hevc, ten, full);
                        assert_eq!(s.hevc, hevc && caps.hevc8);
                        assert_eq!(s.format.ten_bit, s.hevc && ten && caps.hevc10);
                        assert_eq!(
                            s.format.full_chroma,
                            s.hevc
                                && full
                                && if s.format.ten_bit {
                                    caps.full10
                                } else {
                                    caps.full8
                                }
                        );
                    }
                }
            }
        }
    }
}
