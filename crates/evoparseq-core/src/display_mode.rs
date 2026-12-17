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
const SET_HDR: dc::DISPLAYCONFIG_DEVICE_INFO_TYPE = dc::DISPLAYCONFIG_DEVICE_INFO_TYPE(16);

fn hdr_action(
    modern: bool,
    flags: u32,
    active: bool,
) -> Option<dc::DISPLAYCONFIG_DEVICE_INFO_TYPE> {
    let (supported, enabled, request) = if modern {
        (1 << 4, 1 << 5, SET_HDR)
    } else {
        (1, 2, dc::DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE)
    };
    (!active && flags & supported != 0 && flags & (enabled | 8) == 0).then_some(request)
}

pub(crate) fn target_header(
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HdrStatus {
    Pending,
    Unsupported,
    Policy,
    Submitted,
    Active,
}
fn hdr_status(modern: bool, flags: u32, active: bool) -> HdrStatus {
    if active {
        HdrStatus::Active
    } else if flags & 8 != 0 {
        HdrStatus::Policy
    } else if flags & (if modern { 16 } else { 1 }) == 0 {
        HdrStatus::Unsupported
    } else if flags & (if modern { 32 } else { 2 }) != 0 {
        HdrStatus::Submitted
    } else {
        HdrStatus::Pending
    }
}
#[test]
fn hdr_state_separates_policy_user_request_and_active_mode() {
    use HdrStatus::*;
    for (modern, mask, enabled) in [(true, 16, 32), (false, 1, 2)] {
        assert_eq!(hdr_status(modern, 0, false), Unsupported);
        assert_eq!(hdr_status(modern, mask | 8, false), Policy);
        assert_eq!(hdr_status(modern, mask | enabled, false), Submitted);
        assert_eq!(hdr_status(modern, mask, false), Pending);
        assert_eq!(hdr_status(modern, mask | enabled, true), Active);
    }
    assert_eq!(hdr_status(true, 65, false), Unsupported);
}
pub(crate) fn request_hdr(target: &alluno_vdd::AddResult, sent: bool) -> Result<HdrStatus> {
    let _desktop =
        crate::desktop_access::Binding::attach().context(crate::windows::DesktopUnavailable)?;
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
                return Ok(HdrStatus::Pending);
            }
            (
                false,
                unsafe { legacy.Anonymous.value },
                legacy.bitsPerColorChannel,
                false,
            )
        }
        rc => {
            log::warn!(target:crate::diagnostics::TARGET,"vdd_hdr query=modern status={rc}");
            return Ok(HdrStatus::Pending);
        }
    };
    log::info!(target:crate::diagnostics::TARGET,"vdd_hdr modern={modern} flags={flags:#x} bits={bits} active={active}");
    let state = hdr_status(modern, flags, active);
    if sent {
        return Ok(state);
    }
    let Some(kind) = hdr_action(modern, flags, active) else {
        return Ok(state);
    };
    // SET_HDR_STATE and SET_ADVANCED_COLOR_STATE have identical layouts
    // (target header followed by one DWORD with bit 0 set).
    let packet = dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
        header: header(
            kind,
            std::mem::size_of::<dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>(),
        ),
        Anonymous: dc::DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE_0 { value: 1 },
    };
    let rc = unsafe { dc::DisplayConfigSetDeviceInfo(std::ptr::from_ref(&packet).cast()) };
    log::info!(target:crate::diagnostics::TARGET,"vdd_hdr enable=true modern={modern} status={rc}");
    // Success only acknowledges the request. DXGI must still report PQ.
    Ok(if rc == 0 {
        HdrStatus::Submitted
    } else {
        HdrStatus::Pending
    })
}

#[test]
fn hdr_is_not_wide_color_and_policy_is_respected() {
    assert_eq!(std::mem::size_of::<ColorInfo2>(), 36);
    assert_eq!(hdr_action(true, 17, false), Some(SET_HDR));
    assert_eq!(
        hdr_action(false, 1, false),
        Some(dc::DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE)
    );
    for flags in [0, 1, 65, 17 | 8, 17 | 32] {
        assert_eq!(hdr_action(true, flags, false), None);
    }
    assert_eq!(hdr_action(true, 17, true), None);
    for flags in [0, 3, 9] {
        assert_eq!(hdr_action(false, flags, false), None);
    }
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
