//! Control only. Video remains on the existing DXGI capture path.
mod pointer;
use crate::{device_io::Device, media::Meters};
use anyhow::{ensure, Result};
pub(crate) use pointer::Pointer;
use rubylight_vdisplay_proto::{control::*, INTERFACE_GUID_U128};
use std::sync::Arc;
use windows::Win32::Devices::Display as dc;

pub struct Target {
    pub adapter_luid: i64,
    pub target_id: u32,
}
pub struct Driver {
    device: Device,
    session: Option<u64>,
    cursor: bool,
    meters: Arc<Meters>,
}
fn check_caps(bytes: &[u8], hdr: bool) -> Result<bool> {
    let info = InfoReply::decode(bytes)
        .map_err(|_| anyhow::anyhow!("malformed display driver information"))?;
    ensure!(
        info.compatible() && info.caps & CAP_UPDATE_MODES != 0,
        "incompatible Rubylight display driver"
    );
    ensure!(
        !hdr || info.caps & CAP_HDR != 0,
        crate::config::EncoderIssue::HdrDisplay
    );
    Ok(info.caps & CAP_HARDWARE_CURSOR != 0)
}
fn mode(id: u64, width: u32, height: u32, hz: u32) -> Result<UpdateModesRequest> {
    let refresh_mhz = hz
        .checked_mul(1000)
        .ok_or_else(|| anyhow::anyhow!("invalid refresh rate"))?;
    ensure!(
        id != 0 && rubylight_vdisplay_proto::modes::valid_mode(width, height, refresh_mhz),
        "invalid virtual mode"
    );
    Ok(UpdateModesRequest {
        session_id: id,
        width,
        height,
        refresh_mhz,
    })
}
fn add_packet(m: UpdateModesRequest) -> AddRequest {
    AddRequest {
        session_id: m.session_id,
        width: m.width,
        height: m.height,
        refresh_mhz: m.refresh_mhz,
        preferred_monitor_id: 0,
        flags: 0,
        max_luminance_nits: 0,
        max_frame_avg_nits: 0,
        min_luminance_millinits: 0,
    }
}
fn adapter(luid: u64) -> RenderAdapterRequest {
    RenderAdapterRequest {
        luid_low: luid as u32,
        luid_high: (luid >> 32) as i32,
    }
}
impl Driver {
    pub fn open(hdr: bool, meters: Arc<Meters>) -> Result<Self> {
        let device = Device::open(INTERFACE_GUID_U128)?;
        let info = device.call::<{ InfoReply::SIZE }>(IOCTL_GET_INFO, &[])?;
        let cursor = check_caps(&info, hdr)?;
        Ok(Self {
            device,
            session: None,
            cursor,
            meters,
        })
    }
    pub fn add(&mut self, luid: u64, w: u32, h: u32, hz: u32) -> Result<Target> {
        let id = getrandom::u64()
            .map_err(|_| anyhow::anyhow!("missing display session entropy"))?
            .max(1);
        let request = add_packet(mode(id, w, h, hz)?);
        self.device
            .send(IOCTL_SET_RENDER_ADAPTER, &adapter(luid).encode())?;
        let bytes = self
            .device
            .call::<{ AddReply::SIZE }>(IOCTL_ADD, &request.encode())?;
        self.session = Some(id);
        log::info!(target:crate::diagnostics::TARGET,"vdd_state=added width={w} height={h} hz={hz}");
        let reply = AddReply::decode(&bytes)
            .map_err(|_| anyhow::anyhow!("malformed display creation reply"))?;
        if self.cursor {
            match Pointer::attach(&self.device, id, reply.wudf_pid) {
                Ok(pointer) => {
                    *self.meters.driver_pointer.lock().unwrap() = Some(pointer);
                    log::info!(target:crate::diagnostics::TARGET,"vdd_cursor=attached");
                }
                Err(_) => {
                    log::warn!(target:crate::diagnostics::TARGET,"vdd_cursor=unavailable fallback=system")
                }
            }
        }
        Ok(Target {
            adapter_luid: (i64::from(reply.adapter_luid_high) << 32)
                | i64::from(reply.adapter_luid_low),
            target_id: reply.target_id,
        })
    }
    fn id(&self) -> u64 {
        self.session.expect("live virtual monitor")
    }
    fn key(&self) -> SessionRequest {
        SessionRequest {
            session_id: self.id(),
        }
    }
    pub fn ping(&self) -> Result<()> {
        self.device
            .send(IOCTL_HEARTBEAT, &self.key().encode())
            .inspect_err(|_| {
                log::warn!(target:crate::diagnostics::TARGET,"vdd_state=heartbeat_failed");
            })
    }
    pub fn update(&self, w: u32, h: u32, hz: u32) -> Result<()> {
        self.device
            .send(IOCTL_UPDATE_MODES, &mode(self.id(), w, h, hz)?.encode())
    }
    pub fn output(&self, target: &mut Target) -> Result<Option<String>> {
        let reply = self
            .device
            .call::<{ MonitorStatus::SIZE }>(IOCTL_QUERY_MONITOR, &self.key().encode())?;
        let status =
            MonitorStatus::decode(&reply).map_err(|_| anyhow::anyhow!("invalid monitor status"))?;
        if status.flags & MONITOR_ARRIVED == 0 {
            return Ok(None);
        }
        target.target_id = status.target_id;
        active_output(target)
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(session_id) = self.session {
            let ptr = self.meters.driver_pointer.lock().unwrap().take();
            if let Some(pointer) = ptr {
                pointer.detach(&self.device, session_id);
            }
            if self
                .device
                .send(IOCTL_REMOVE, &self.key().encode())
                .is_err()
            {
                log::warn!(target:crate::diagnostics::TARGET,"vdd_remove=failed");
            } else {
                log::info!(target:crate::diagnostics::TARGET,"vdd_state=removed");
            }
        }
    }
}
fn matches_target(path: &dc::DISPLAYCONFIG_PATH_INFO, target: &Target) -> bool {
    let t = &path.targetInfo;
    let luid = (i64::from(t.adapterId.HighPart) << 32) | i64::from(t.adapterId.LowPart);
    luid == target.adapter_luid && t.id == target.target_id
}
pub(super) fn exclusive_source(
    paths: &[dc::DISPLAYCONFIG_PATH_INFO],
    path: &dc::DISPLAYCONFIG_PATH_INFO,
) -> bool {
    let source = &path.sourceInfo;
    paths
        .iter()
        .filter(|other| {
            let candidate = &other.sourceInfo;
            source.id == candidate.id
                && source.adapterId.LowPart == candidate.adapterId.LowPart
                && source.adapterId.HighPart == candidate.adapterId.HighPart
        })
        .count()
        == 1
}
#[test]
fn cloned_sources_are_not_safe_mode_targets() {
    let first = dc::DISPLAYCONFIG_PATH_INFO::default();
    let mut other = first;
    other.targetInfo.id = 1;
    assert!(!exclusive_source(&[first, other], &first));
    other.sourceInfo.adapterId.LowPart = 1;
    assert!(exclusive_source(&[first, other], &first));
    other.sourceInfo.adapterId.LowPart = 0;
    other.sourceInfo.id = 1;
    assert!(exclusive_source(&[first, other], &first));
}
fn active_output(target: &Target) -> Result<Option<String>> {
    let _desktop = crate::desktop_access::Binding::attach()
        .map_err(|e| e.context(crate::windows::DesktopUnavailable))?;
    let (mut count, mut modes) = (0, 0);
    // SAFETY: bound both arrays by the returned topology sizes. A topology
    // change is retried by the capture startup loop before any mode write.
    unsafe {
        dc::GetDisplayConfigBufferSizes(dc::QDC_ONLY_ACTIVE_PATHS, &mut count, &mut modes).ok()?;
        ensure!(count <= 1024 && modes <= 4096, "invalid display topology");
        if count == 0 {
            return Ok(None);
        }
        let mut paths = vec![dc::DISPLAYCONFIG_PATH_INFO::default(); count as usize];
        let mut data = vec![dc::DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
        let rc = dc::QueryDisplayConfig(
            dc::QDC_ONLY_ACTIVE_PATHS,
            &mut count,
            paths.as_mut_ptr(),
            &mut modes,
            data.as_mut_ptr(),
            None,
        );
        if rc == windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER {
            return Ok(None);
        }
        rc.ok()?;
        let Some(path) = paths[..count as usize]
            .iter()
            .find(|p| matches_target(p, target))
        else {
            return Ok(None);
        };
        // GDI changes the entire source, including every cloned target.
        if !exclusive_source(&paths[..count as usize], path) {
            log::warn!(target:crate::diagnostics::TARGET,"vdd_mode_blocked=shared_source");
            return Ok(None);
        }
        let mut name = dc::DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        name.header = dc::DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: dc::DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of_val(&name) as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        };
        if dc::DisplayConfigGetDeviceInfo(&mut name.header) != 0 {
            return Ok(None);
        }
        let output = String::from_utf16_lossy(&name.viewGdiDeviceName)
            .trim_end_matches('\0')
            .to_owned();
        Ok((!output.is_empty()).then_some(output))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_capabilities_and_invalid_targets() {
        let mut info = InfoReply {
            magic: INFO_MAGIC,
            protocol_version: rubylight_vdisplay_proto::PROTOCOL_VERSION,
            watchdog_timeout_ms: 10000,
            max_monitors: 16,
            max_ring_slots: 4,
            caps: CAP_UPDATE_MODES,
            driver_version: 1,
        };
        assert!(check_caps(&[], false).is_err());
        assert!(!check_caps(&info.encode(), false).unwrap());
        assert!(check_caps(&info.encode(), true)
            .unwrap_err()
            .is::<crate::config::EncoderIssue>());
        info.caps |= CAP_HDR | CAP_HARDWARE_CURSOR;
        assert!(check_caps(&info.encode(), true).unwrap());
        info.protocol_version += 1;
        assert!(check_caps(&info.encode(), false).is_err());
        let mut path = dc::DISPLAYCONFIG_PATH_INFO::default();
        let t = Target {
            adapter_luid: -2,
            target_id: 4,
        };
        path.targetInfo.id = 4;
        assert!(!matches_target(&path, &t));
        let a = adapter(t.adapter_luid as u64);
        path.targetInfo.adapterId.HighPart = a.luid_high;
        path.targetInfo.adapterId.LowPart = a.luid_low;
        assert!(matches_target(&path, &t));
        path.targetInfo.id = 5;
        assert!(!matches_target(&path, &t));
    }
    #[test]
    fn session_modes_use_millihertz_and_no_copy_ring() {
        for hz in [60, 120, 144, 240] {
            let m = mode(42, 1920, 1080, hz).unwrap();
            let add = add_packet(m);
            assert_eq!(add.refresh_mhz, hz * 1000);
            assert_eq!(add.flags, 0);
            assert_eq!(add.session_id, 42);
            assert!(add.validate().is_ok());
            assert_eq!(UpdateModesRequest::decode(&m.encode()).unwrap(), m);
        }
        for (id, w, h, hz) in [
            (0, 1920, 1080, 60),
            (1, 0, 1080, 60),
            (1, 1, 1, u32::MAX),
            (1, 1920, 1080, 0),
        ] {
            assert!(mode(id, w, h, hz).is_err())
        }
    }
}
