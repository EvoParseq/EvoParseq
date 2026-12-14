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
