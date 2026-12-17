//! Apply only the session-owned VDD's advertised mode, then verify readback.
use anyhow::{ensure, Context, Result};
use windows::Win32::Graphics::Gdi::*;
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
pub(crate) fn apply(device: &str, requested: (u32, u32, u32)) -> Result<bool> {
    let _desktop =
        crate::desktop_access::Binding::attach().context(crate::windows::DesktopUnavailable)?;
    let name: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    let read = |index| {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        unsafe {
            EnumDisplaySettingsW(windows::core::PCWSTR(name.as_ptr()), index, &mut mode)
                .as_bool()
                .then_some(mode)
        }
    };
    let Some(current) = read(ENUM_CURRENT_SETTINGS) else {
        return Ok(false);
    };
    select_apply(
        values(&current),
        requested,
        |index| read(ENUM_DISPLAY_SETTINGS_MODE(index)),
        |mode, flags| unsafe {
            ChangeDisplaySettingsExW(
                windows::core::PCWSTR(name.as_ptr()),
                Some(mode as *const DEVMODEW),
                None,
                flags,
                None,
            )
        },
    )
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
    target: &alluno_vdd::AddResult,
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
    attempts: u8,
    accepted: Option<(i64, u32)>,
}

impl HdrActivation {
    // The caller refreshes the session-owned target and paces retries at 100 ms.
    // Empty capability flags are common during virtual monitor arrival.
    fn submit(
        &mut self,
        target: (i64, u32),
        flags: u32,
        active: bool,
        enable: impl FnOnce() -> i32,
    ) {
        if self.accepted != Some(target) {
            self.accepted = None;
        }
        if active || flags & 8 != 0 || self.accepted.is_some() || self.attempts >= MAX_REQUESTS {
            return;
        }
        self.attempts += 1;
        let rc = enable();
        log::info!(target:crate::diagnostics::TARGET,
            "vdd_hdr enable=advanced_color attempt={} status={rc}", self.attempts);
        if rc == 0 {
            self.accepted = Some(target);
        }
    }

    pub(crate) fn request(&mut self, target: &alluno_vdd::AddResult) -> Result<()> {
        let _desktop =
            crate::desktop_access::Binding::attach().context(crate::windows::DesktopUnavailable)?;
        let Some((flags, active)) = read_color(target) else {
            return Ok(());
        };
        let packet = dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
            header: target_header(
                target,
                dc::DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
                std::mem::size_of::<dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>(),
            ),
            Anonymous: dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE_0 { value: 1 },
        };
        let enable = || {
            // SAFETY: packet starts with the SDK header and lives through this synchronous call.
            unsafe { dc::DisplayConfigSetDeviceInfo(std::ptr::from_ref(&packet).cast()) }
        };
        let key = (target.adapter_luid, target.target_id);
        self.submit(key, flags, active, enable);
        // Windows acknowledging the request does not establish HDR. Capture::target
        // checks DXGI PQ/BT.2020 on each poll, including the final attempt.
        Ok(())
    }
}

fn read_color(target: &alluno_vdd::AddResult) -> Option<(u32, bool)> {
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
fn empty_flags_retry_failures_but_stop_on_acceptance() {
    let mut hdr = HdrActivation::default();
    let target = (11, 2);
    hdr.submit(target, 0, false, || 87);
    hdr.submit(target, 0, false, || 0);
    hdr.submit(target, 0, false, || panic!("duplicate request"));
    assert_eq!(hdr.attempts, 2);
    assert_eq!(hdr.accepted, Some(target));
    hdr.submit((11, 3), 17, false, || 0);
    assert_eq!(hdr.accepted, Some((11, 3)));
    hdr.submit((12, 3), 1, false, || 0);
    assert_eq!(hdr.attempts, 4);
}

#[test]
fn delayed_activation_can_succeed_on_the_last_attempt() {
    let mut hdr = HdrActivation::default();
    let target = (11, 2);
    for _ in 1..30 {
        hdr.submit(target, 0, false, || 31);
    }
    hdr.submit(target, 8, false, || panic!("policy"));
    hdr.submit(target, 0, false, || 0);
    assert_eq!(hdr.accepted, Some(target));
    assert_eq!(hdr.attempts, 30);
}

#[test]
fn hdr_budget_survives_target_changes_and_respects_policy() {
    assert_eq!(std::mem::size_of::<ColorInfo2>(), 36);
    let mut hdr = HdrActivation::default();
    for flags in [8, 9, 17 | 8] {
        hdr.submit((1, 0), flags, false, || panic!("policy"));
    }
    hdr.submit((1, 0), 17, true, || panic!("active"));
    assert_eq!(hdr.attempts, 0);
    for id in 0..50 {
        hdr.submit((1, id), 0, false, || 50);
    }
    assert_eq!(hdr.attempts, 30);
    assert_eq!(hdr.accepted, None);
}
#[cfg(test)]
mod tests {
    use super::*;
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
