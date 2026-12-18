//! Apply only the session-owned VDD's advertised mode, then verify readback.
use anyhow::{ensure, Context, Result};
use windows::Win32::Graphics::Gdi::*;
// The driver can publish a single preferred rate at arrival. Only broaden
// the list when the requested timing is one of its documented lower rates.
pub(super) fn arrival_hz((w, h, hz): (u32, u32, u32)) -> u32 {
    if w <= 2560 && h <= 1440 && matches!(hz, 60 | 120) {
        crate::config::Video::MAXIMUM.fps
    } else {
        hz
    }
}

#[derive(Debug)]
pub(super) struct ModeUnavailable;
impl std::fmt::Display for ModeUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Windows did not activate the advertised virtual display mode")
    }
}
impl std::error::Error for ModeUnavailable {}

#[derive(Default)]
pub(super) struct ModePoll {
    misses: u8,
    submitted: bool,
}
impl ModePoll {
    fn observe(
        &mut self,
        result: Result<bool>,
        mut publish: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        match result {
            Ok(true) => {
                // A color change can restore the arrival timing after Windows
                // has already confirmed this mode. Allow another submission
                // while keeping the original bounded retry budget.
                self.submitted = false;
                return Ok(true);
            }
            Err(error) if !error.is::<ModeUnavailable>() => return Err(error),
            Err(_) | Ok(false) => {}
        }
        self.misses += 1;
        if self.misses >= 6 {
            return Err(ModeUnavailable.into());
        }
        if self.misses == 1 && !self.submitted {
            publish()?;
        }
        Ok(false)
    }
}
fn values(mode: &DEVMODEW) -> (u32, u32, u32) {
    (mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency)
}
fn select_apply(
    current: (u32, u32, u32),
    requested: (u32, u32, u32),
    mut enumerate: impl FnMut(u32) -> Option<DEVMODEW>,
    mut apply: impl FnMut(&DEVMODEW, CDS_TYPE) -> DISP_CHANGE,
) -> Result<bool> {
    if current == requested {
        return Ok(true);
    }
    for index in 0..4096 {
        let Some(mut mode) = enumerate(index) else {
            break;
        };
        if values(&mode) != requested {
            continue;
        }
        // Preserve the driver's enumerated timing; never change desktop position,
        // primary display, registry persistence, color depth or another output.
        mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        for flags in [CDS_TEST, CDS_FULLSCREEN] {
            let result = apply(&mode, flags);
            log::info!(target:crate::diagnostics::TARGET,"vdd_mode_change width={} height={} hz={} test={} result={}",requested.0,requested.1,requested.2,flags==CDS_TEST,result.0);
            if result == DISP_CHANGE_BADMODE {
                return Err(ModeUnavailable.into());
            }
            ensure!(
                result == DISP_CHANGE_SUCCESSFUL,
                "virtual display mode change rejected ({})",
                result.0
            );
        }
        return Ok(false); // Require current-mode readback on the next bounded retry.
    }
    Ok(false) // Driver reconnect/mode advertisement may still be in flight.
}
fn read(name: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        EnumDisplaySettingsW(windows::core::PCWSTR(name.as_ptr()), index, &mut mode)
            .as_bool()
            .then_some(mode)
    }
}
pub(super) type Timing = (u32, u32, u32);
pub(super) fn saved_physical(device: &str) -> Option<Timing> {
    let _desktop = crate::desktop_access::Binding::attach().ok()?;
    let name: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    let mode = values(&read(&name, ENUM_CURRENT_SETTINGS)?);
    let saved = values(&read(&name, ENUM_REGISTRY_SETTINGS)?);
    (mode == saved && mode.0 > 640 && mode.1 > 480).then_some(mode)
}
fn fallback_changed(before: Timing, current: Timing, saved: Timing) -> bool {
    before == saved && current.0 == 640 && current.1 == 480 && before.0 > 640 && before.1 > 480
}
#[test]
fn only_restore_confirmed_vga_fallback() {
    let normal = (2560, 1440, 165);
    let vga = (640, 480, 60);
    assert!(fallback_changed(normal, vga, normal));
    assert!(!fallback_changed(normal, vga, vga));
    assert!(!fallback_changed(normal, (1920, 1080, 60), normal));
    assert!(!fallback_changed(vga, vga, vga));
}
pub(super) fn repair_physical(device: &str, before: Timing) {
    let Ok(_desktop) = crate::desktop_access::Binding::attach() else {
        return;
    };
    let name: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    let Some(current) = read(&name, ENUM_CURRENT_SETTINGS) else {
        return;
    };
    let Some(saved) = read(&name, ENUM_REGISTRY_SETTINGS) else {
        return;
    };
    let actual = values(&current);
    if !fallback_changed(before, actual, values(&saved)) {
        return;
    }
    let result = select_apply(
        actual,
        before,
        |i| read(&name, ENUM_DISPLAY_SETTINGS_MODE(i)),
        |mode, flags| {
            // SAFETY: the source name and enumerated timing live through this call.
            unsafe {
                ChangeDisplaySettingsExW(
                    windows::core::PCWSTR(name.as_ptr()),
                    Some(mode as *const DEVMODEW),
                    None,
                    flags,
                    None,
                )
            }
        },
    );
    let restored =
        result.is_ok() && read(&name, ENUM_CURRENT_SETTINGS).is_some_and(|m| values(&m) == before);
    log::info!(target:crate::diagnostics::TARGET,"physical_mode_fallback current={actual:?} expected={before:?} restored={restored}");
}

pub(super) fn confirmed(device: &str, requested: (u32, u32, u32)) -> Result<bool> {
    let _desktop =
        crate::desktop_access::Binding::attach().context(crate::windows::DesktopUnavailable)?;
    let name: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    Ok(read(&name, ENUM_CURRENT_SETTINGS).is_some_and(|mode| values(&mode) == requested))
}

pub(crate) fn apply(
    device: &str,
    requested: (u32, u32, u32),
    poll: &mut ModePoll,
    publish: impl FnMut() -> Result<()>,
) -> Result<bool> {
    let _desktop =
        crate::desktop_access::Binding::attach().context(crate::windows::DesktopUnavailable)?;
    let name: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    let read = |index| read(&name, index);
    let Some(current) = read(ENUM_CURRENT_SETTINGS) else {
        return Ok(false);
    };
    let actual = values(&current);
    log::info!(target:crate::diagnostics::TARGET,"vdd_mode_readback requested={requested:?} actual={actual:?} attempt={}",poll.misses+1);
    if poll.submitted {
        return poll.observe(Ok(actual == requested), publish);
    }
    let mut advertised = false;
    let result = select_apply(
        actual,
        requested,
        |index| read(ENUM_DISPLAY_SETTINGS_MODE(index)),
        |mode, flags| unsafe {
            advertised = true;
            ChangeDisplaySettingsExW(
                windows::core::PCWSTR(name.as_ptr()),
                Some(mode as *const DEVMODEW),
                None,
                flags,
                None,
            )
        },
    );
    poll.submitted = advertised && matches!(result, Ok(false));
    log::info!(target:crate::diagnostics::TARGET,"vdd_mode_check requested={requested:?} match_or_current={} submitted={}", advertised || actual==requested,poll.submitted);
    poll.observe(result, publish)
}
// WinGDI.h DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2. The pinned Windows
// crate exposes the original packets but not the newer HDR-specific pair.
use windows::Win32::Devices::Display as dc;
#[repr(C)]
#[derive(Default)]
struct ColorInfo2 {
    header: dc::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    flags: u32,
    encoding: i32,
    bits: u32,
    mode: i32,
}
const GET_COLOR_2: dc::DISPLAYCONFIG_DEVICE_INFO_TYPE = dc::DISPLAYCONFIG_DEVICE_INFO_TYPE(15);

fn target_header(
    target: &crate::vdd::Target,
    kind: dc::DISPLAYCONFIG_DEVICE_INFO_TYPE,
    size: usize,
) -> dc::DISPLAYCONFIG_DEVICE_INFO_HEADER {
    dc::DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size as u32,
        id: target.target_id,
        adapterId: windows::Win32::Foundation::LUID {
            LowPart: target.adapter_luid as u32,
            HighPart: (target.adapter_luid >> 32) as i32,
        },
    }
}

const MAX_REQUESTS: u8 = 30;

#[derive(Default)]
pub(crate) struct HdrActivation {
    requested: bool,
    attempts: u8,
    accepted: Option<(i64, u32)>,
}

impl HdrActivation {
    pub(super) fn for_stream(requested: bool) -> Self {
        Self {
            requested,
            ..Self::default()
        }
    }
    // The caller refreshes the session-owned target and paces retries at 100 ms.
    // Empty capability flags are common during virtual monitor arrival.
    fn submit(
        &mut self,
        target: (i64, u32),
        flags: u32,
        active: bool,
        set: impl FnOnce(bool) -> i32,
    ) -> bool {
        if self.accepted != Some(target) {
            self.accepted = None;
        }
        if active == self.requested {
            self.accepted = None;
            return true;
        }
        if flags & 8 != 0 || self.accepted.is_some() || self.attempts >= MAX_REQUESTS {
            return false;
        }
        self.attempts += 1;
        let rc = set(self.requested);
        log::info!(target:crate::diagnostics::TARGET,
            "vdd_hdr requested={} attempt={} status={rc}",self.requested, self.attempts);
        if rc == 0 {
            self.accepted = Some(target);
        }
        false
    }

    pub(crate) fn request(&mut self, target: &crate::vdd::Target) -> Result<bool> {
        let _desktop =
            crate::desktop_access::Binding::attach().context(crate::windows::DesktopUnavailable)?;
        let Some((flags, active)) = read_color(target) else {
            // A missing Windows sample is unknown. Require DXGI confirmation.
            return Ok(true);
        };
        let set = |requested: bool| {
            let packet = dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
                header: target_header(
                    target,
                    dc::DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
                    std::mem::size_of::<dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>(),
                ),
                Anonymous: dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE_0 {
                    value: u32::from(requested),
                },
            };

            // SAFETY: packet starts with the SDK header and lives through this synchronous call.
            unsafe { dc::DisplayConfigSetDeviceInfo(std::ptr::from_ref(&packet).cast()) }
        };
        let key = (target.adapter_luid, target.target_id);
        let matched = self.submit(key, flags, active, set);
        // Windows acknowledging the request does not establish HDR. Capture::target
        // checks DXGI PQ/BT.2020 on each poll, including the final attempt.
        Ok(self.requested || matched)
    }
}

fn read_color(target: &crate::vdd::Target) -> Option<(u32, bool)> {
    let header = |kind, size| target_header(target, kind, size);
    let mut info = ColorInfo2 {
        header: header(GET_COLOR_2, std::mem::size_of::<ColorInfo2>()),
        ..Default::default()
    };
    // SAFETY: each packet starts with the SDK header, uses its own exact
    // size and stays live for the complete synchronous User32 call.
    let status = unsafe { dc::DisplayConfigGetDeviceInfo(std::ptr::from_mut(&mut info).cast()) };
    let (modern, flags, bits, active) = match status {
        0 => (true, info.flags, info.bits, info.mode == 2),
        50 | 87 | 120 => {
            let mut legacy = dc::DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: header(
                    dc::DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    std::mem::size_of::<dc::DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(),
                ),
                ..Default::default()
            };
            let rc =
                unsafe { dc::DisplayConfigGetDeviceInfo(std::ptr::from_mut(&mut legacy).cast()) };
            if rc != 0 {
                log::warn!(target:crate::diagnostics::TARGET,"vdd_hdr query=legacy status={rc}");
                return None;
            }
            let flags = unsafe { legacy.Anonymous.value };
            (false, flags, legacy.bitsPerColorChannel, flags & 2 != 0)
        }
        rc => {
            log::warn!(target:crate::diagnostics::TARGET,"vdd_hdr query=modern status={rc}");
            return None;
        }
    };
    log::info!(target:crate::diagnostics::TARGET,"vdd_hdr modern={modern} flags={flags:#x} bits={bits} active={active}");
    Some((flags, active))
}

#[test]
fn sdr_requires_inactive_readback_and_never_enables_hdr() {
    let mut sdr = HdrActivation::for_stream(false);
    let id = (4, 9);
    assert!(!sdr.submit(id, 0x73, true, |enable| {
        assert!(!enable);
        87
    }));
    assert!(!sdr.submit(id, 0x73, true, |enable| {
        assert!(!enable);
        0
    }));
    assert!(!sdr.submit(id, 0x73, true, |_| panic!("duplicate")));
    assert!(sdr.submit(id, 0x51, false, |_| panic!("already SDR")));
    assert!(sdr.submit(id, 0, false, |_| panic!("SDR only")));
    assert!(!sdr.submit(id, 8, true, |_| panic!("policy")));
    assert_eq!(sdr.attempts, 2);
    assert!(!sdr.submit(id, 0x73, true, |_| 0));
    assert!(sdr.submit(id, 0x51, false, |_| panic!()));
    assert_eq!(sdr.attempts, 3);
    let mut hdr = HdrActivation::for_stream(true);
    assert!(!hdr.submit(id, 0x51, false, |enable| {
        assert!(enable);
        0
    }));
    assert!(hdr.submit(id, 0x73, true, |_| panic!()));
}

#[test]
fn empty_flags_retry_failures_but_stop_on_acceptance() {
    let mut hdr = HdrActivation::for_stream(true);
    let target = (11, 2);
    hdr.submit(target, 0, false, |_| 87);
    hdr.submit(target, 0, false, |_| 0);
    hdr.submit(target, 0, false, |_| panic!("duplicate request"));
    assert_eq!(hdr.attempts, 2);
    assert_eq!(hdr.accepted, Some(target));
    hdr.submit((11, 3), 17, false, |_| 0);
    assert_eq!(hdr.accepted, Some((11, 3)));
    hdr.submit((12, 3), 1, false, |_| 0);
    assert_eq!(hdr.attempts, 4);
}

#[test]
fn delayed_activation_can_succeed_on_the_last_attempt() {
    let mut hdr = HdrActivation::for_stream(true);
    let target = (11, 2);
    for _ in 1..30 {
        hdr.submit(target, 0, false, |_| 31);
    }
    hdr.submit(target, 8, false, |_| panic!("policy"));
    hdr.submit(target, 0, false, |_| 0);
    assert_eq!(hdr.accepted, Some(target));
    assert_eq!(hdr.attempts, 30);
}

#[test]
fn hdr_budget_survives_target_changes_and_respects_policy() {
    assert_eq!(std::mem::size_of::<ColorInfo2>(), 36);
    let mut hdr = HdrActivation::for_stream(true);
    for flags in [8, 9, 17 | 8] {
        hdr.submit((1, 0), flags, false, |_| panic!("policy"));
    }
    hdr.submit((1, 0), 17, true, |_| panic!("active"));
    assert_eq!(hdr.attempts, 0);
    for id in 0..50 {
        hdr.submit((1, id), 0, false, |_| 50);
    }
    assert_eq!(hdr.attempts, 30);
    assert_eq!(hdr.accepted, None);
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arrival_preserves_nonstandard_rates_and_exact_large_modes() {
        for hz in [60, 120] {
            assert_eq!(arrival_hz((1920, 1080, hz)), 240);
            assert_eq!(arrival_hz((2560, 1440, hz)), 240);
            assert_eq!(arrival_hz((3840, 2160, hz)), hz);
        }
        for hz in [24, 30, 90, 144, 165, 240] {
            assert_eq!(arrival_hz((1920, 1080, hz)), hz);
        }
    }

    #[test]
    fn live_mode_waits_for_windows_and_limits_republication() {
        let mut poll = ModePoll::default();
        let mut publishes = 0;
        for result in [Ok(false), Err(ModeUnavailable.into()), Ok(false)] {
            assert!(!poll
                .observe(result, || {
                    publishes += 1;
                    Ok(())
                })
                .unwrap());
        }
        assert_eq!(publishes, 1);
        assert!(poll.observe(Ok(true), || panic!()).unwrap());
        let mut submitted = ModePoll {
            submitted: true,
            ..Default::default()
        };
        assert!(!submitted.observe(Ok(false), || panic!()).unwrap());
        assert!(submitted.observe(Ok(true), || panic!()).unwrap());
        assert!(!submitted.submitted);
        assert_eq!(submitted.misses, 1);
        // HDR switched 60 Hz back to the preferred 240 Hz. A second
        // submission can now run and get its own readback.
        submitted.submitted = true;
        assert!(!submitted.observe(Ok(false), || panic!()).unwrap());
        assert_eq!(submitted.misses, 2);
        assert!(submitted.observe(Ok(true), || panic!()).unwrap());
        assert!(!submitted.submitted);
        let mut stuck = ModePoll::default();
        for _ in 0..5 {
            assert!(!stuck
                .observe(Err(ModeUnavailable.into()), || Ok(()))
                .unwrap());
        }
        assert!(stuck
            .observe(Ok(false), || panic!())
            .unwrap_err()
            .is::<ModeUnavailable>());
        assert_eq!(
            ModePoll::default()
                .observe(Err(anyhow::anyhow!("permission")), || panic!())
                .unwrap_err()
                .to_string(),
            "permission"
        );
        assert_eq!(
            ModePoll::default()
                .observe(Ok(false), || anyhow::bail!("driver"))
                .unwrap_err()
                .to_string(),
            "driver"
        );
    }
    fn mode(w: u32, h: u32, hz: u32) -> DEVMODEW {
        DEVMODEW {
            dmPelsWidth: w,
            dmPelsHeight: h,
            dmDisplayFrequency: hz,
            ..Default::default()
        }
    }
    #[test]
    fn mode_changes_require_advertisement_preflight_apply_and_current_readback() {
        let requested = (2560, 1440, 120);
        let modes = [
            mode(1920, 1080, 60),
            mode(2560, 1440, 60),
            mode(2560, 1440, 120),
        ];
        let mut calls = Vec::new();
        assert!(!select_apply(
            (1920, 1080, 60),
            requested,
            |i| modes.get(i as usize).copied(),
            |m, f| {
                calls.push(f);
                assert_eq!(values(m), requested);
                assert_eq!(
                    m.dmFields,
                    DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY
                );
                DISP_CHANGE_SUCCESSFUL
            }
        )
        .unwrap());
        assert_eq!(calls, [CDS_TEST, CDS_FULLSCREEN]);
        assert!(select_apply(
            requested,
            requested,
            |_| panic!("already applied"),
            |_, _| panic!("already applied")
        )
        .unwrap());
        assert!(!select_apply(
            (1920, 1080, 60),
            requested,
            |_| None,
            |_, _| panic!("not advertised")
        )
        .unwrap());
        assert!(select_apply(
            (1920, 1080, 60),
            requested,
            |_| Some(mode(2560, 1440, 120)),
            |_, _| DISP_CHANGE_BADMODE
        )
        .is_err());
        let mut applied = 0;
        assert!(select_apply(
            (1920, 1080, 60),
            requested,
            |_| Some(mode(2560, 1440, 120)),
            |_, _| {
                applied += 1;
                if applied == 1 {
                    DISP_CHANGE_SUCCESSFUL
                } else {
                    DISP_CHANGE_FAILED
                }
            }
        )
        .is_err());
        assert_eq!(applied, 2);
        let mut enumerated = 0;
        assert!(!select_apply(
            (1, 1, 1),
            requested,
            |_| {
                enumerated += 1;
                Some(mode(1, 1, 1))
            },
            |_, _| panic!("no match")
        )
        .unwrap());
        assert_eq!(enumerated, 4096);
    }
}
