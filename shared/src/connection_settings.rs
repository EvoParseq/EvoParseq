//! Shared codec presentation and GPU identity policy, without connection protocols.
use serde::{Deserialize, Serialize};
/// Eligibility policy only; actual profile/output support still requires
/// the video worker's device capability checks.
pub fn full_chroma_vendor_allowed(vendor: u32) -> bool {
    matches!(vendor, 0x10de | 0x8086)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PresentationMode {
    #[default]
    Automatic,
    LowLatency,
    Vsync,
    Vrr,
}

impl PresentationMode {
    pub const ALL: [Self; 4] = [Self::Automatic, Self::LowLatency, Self::Vsync, Self::Vrr];
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic (existing behavior)",
            Self::LowLatency => "Low latency (one queued presentation)",
            Self::Vsync => "VSync (synchronize to display refresh)",
            #[cfg(target_os = "linux")]
            Self::Vrr => "VRR (experimental; compatible display required)",
            #[cfg(not(target_os = "linux"))]
            Self::Vrr => "VRR (compatible display required)",
        }
    }
    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }
    pub fn low_latency(self) -> bool {
        matches!(self, Self::LowLatency | Self::Vrr)
    }
    pub fn timing_status(self, queue_control: bool, tearing: bool) -> &'static str {
        match (self, queue_control, tearing) {
            (Self::Automatic, _, _) => "Automatic",
            (Self::LowLatency, true, _) => "Low latency; maximum queued presentations: 1",
            (Self::LowLatency, false, _) => "Low latency unavailable; automatic timing",
            (Self::Vsync, true, _) => "VSync; maximum queued presentations: 1",
            (Self::Vsync, false, _) => "VSync; queue control unavailable",
            (Self::Vrr, true, true) => {
                "VRR path enabled; queue limit: 1; panel activation unverified"
            }
            (Self::Vrr, false, true) => {
                "VRR path enabled; queue control unavailable; panel activation unverified"
            }
            (Self::Vrr, true, false) => "VRR unavailable; using low-latency timing",
            (Self::Vrr, false, false) => "VRR unavailable; using automatic timing",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuPreference {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsystem_id: u32,
    pub revision: u32,
    pub luid: u64,
}
impl GpuPreference {
    /// Native identity first, then a unique hardware match after driver/reboot
    /// changes. Enumeration order and driver display names are never identity.
    pub fn match_index(&self, adapters: &[Self]) -> Option<usize> {
        if let Some(index) = adapters
            .iter()
            .position(|p| p.luid == self.luid && p.same_hardware(self))
        {
            return Some(index);
        }
        let mut matches = adapters
            .iter()
            .enumerate()
            .filter(|(_, p)| p.same_hardware(self));
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }
    pub fn same_hardware(&self, other: &Self) -> bool {
        (
            self.vendor_id,
            self.device_id,
            self.subsystem_id,
            self.revision,
        ) == (
            other.vendor_id,
            other.device_id,
            other.subsystem_id,
            other.revision,
        )
    }
}
