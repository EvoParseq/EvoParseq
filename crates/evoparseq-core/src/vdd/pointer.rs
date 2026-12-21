//! Cursor metadata only. No desktop pixels or video textures enter this mapping.
use crate::{cursor::Sample, cursor_image::Image, device_io::Device};
use anyhow::{ensure, Result};
use rubylight_vdisplay_proto::{control::*, cursor::*};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc,
    },
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Memory::*, Threading::*},
};

fn own(h: HANDLE) -> Result<OwnedHandle> {
    if h.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: all callers pass freshly created handles with null on failure.
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}
struct Remote<'a> {
    process: &'a OwnedHandle,
    handle: HANDLE,
}
impl<'a> Remote<'a> {
    fn copy(process: &'a OwnedHandle, source: &OwnedHandle) -> Result<Self> {
        let mut handle = null_mut();
        // SAFETY: both process and source handles live until duplication completes.
        if unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                source.as_raw_handle(),
                process.as_raw_handle(),
                &mut handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { process, handle })
    }
}
impl Drop for Remote<'_> {
    fn drop(&mut self) {
        // SAFETY: only unadopted duplicates are closed, in the same pinned process.
        unsafe {
            DuplicateHandle(
                self.process.as_raw_handle(),
                self.handle,
                null_mut(),
                null_mut(),
                0,
                0,
                DUPLICATE_CLOSE_SOURCE,
            );
        }
    }
}
/// Pin the UMDF process at monitor arrival. Do not look up a potentially
/// recycled PID after Windows finishes applying the requested display mode.
#[derive(Default)]
pub(super) struct PendingCursor(Option<OwnedHandle>);
impl PendingCursor {
    pub(super) fn prepare(supported: bool, pid: u32) -> Self {
        if !supported || pid == 0 {
            return Self::default();
        }
        // SAFETY: request duplication rights only, without inheritance.
        let process = own(unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) }).ok();
        if process.is_none() {
            log::warn!(target:crate::diagnostics::TARGET,"vdd_cursor=unavailable stage=pin fallback=system");
        }
        Self(process)
    }

    pub(super) fn activate(
        &mut self,
        meters: &crate::media::Meters,
        attach: impl FnOnce(OwnedHandle) -> Result<Pointer>,
    ) {
        let Some(process) = self.0.take() else { return };
        match attach(process) {
            Ok(pointer) => {
                *meters.driver_pointer.lock().unwrap() = Some(pointer);
                log::info!(target:crate::diagnostics::TARGET,"vdd_cursor=attached stage=mode_ready");
            }
            Err(_) => {
                log::warn!(target:crate::diagnostics::TARGET,"vdd_cursor=unavailable stage=attach fallback=system")
            }
        }
    }
}

pub(crate) struct Pointer {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    generation: u32,
    seq: u64,
    image: Option<Arc<Image>>,
}
// SAFETY: the view is process-wide. Meters serializes local access; shared
// header reads are atomic and shape reads use the driver's publication sequence.
unsafe impl Send for Pointer {}
impl Drop for Pointer {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view);
        }
    }
}
impl Pointer {
    fn mapping(generation: u32) -> Result<(Self, OwnedHandle)> {
        let section = own(unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                null(),
                PAGE_READWRITE,
                0,
                SECTION_BYTES as u32,
                null(),
            )
        })?;

        let view = unsafe {
            MapViewOfFile(
                section.as_raw_handle(),
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                SECTION_BYTES,
            )
        };
        ensure!(!view.Value.is_null(), "cursor mapping unavailable");
        let cursor = Self {
            view,
            generation,
            seq: 0,
            image: None,
        };
        cursor.header().init_host(generation);

        Ok((cursor, section))
    }
    fn header(&self) -> Header<'_> {
        // SAFETY: page-aligned view of SECTION_BYTES, header words are always initialized.
        Header::new(unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<AtomicU64>(), HEADER_WORDS)
        })
        .expect("fixed cursor header")
    }
    pub(super) fn attach(device: &Device, session_id: u64, process: OwnedHandle) -> Result<Self> {
        let generation = getrandom::u32()
            .map_err(|_| anyhow::anyhow!("cursor generation"))?
            .max(1);
        let (cursor, section) = Self::mapping(generation)?;
        let event = own(unsafe { CreateEventW(null(), 0, 0, null()) })?;
        let memory = Remote::copy(&process, &section)?;
        let notify = Remote::copy(&process, &event)?;
        let request = SetHardwareCursorRequest {
            session_id,
            generation,
            max_width: MAX_DIM,
            max_height: MAX_DIM,
            section_bytes: SECTION_BYTES as u32,
            section: memory.handle as u64,
            event: notify.handle as u64,
        };
        device.send(IOCTL_SET_HARDWARE_CURSOR, &request.encode())?;
        // The successful IOCTL transfers both duplicates to the driver.
        std::mem::forget(memory);
        std::mem::forget(notify);
        Ok(cursor)
    }
    pub(super) fn detach(self, device: &Device, session_id: u64) {
        let req = ClearHardwareCursorRequest {
            session_id,
            generation: self.generation,
        };
        let _ = device.send(IOCTL_CLEAR_HARDWARE_CURSOR, &req.encode());
    }
    pub(crate) fn active(&self) -> bool {
        let h = self.header();
        h.valid(self.generation) && h.state() == State::Active
    }
    pub(crate) fn visibility(&self) -> Option<bool> {
        if !self.active() {
            return None;
        }
        let position = self.header().read_position()?;
        (position.pos_seq != 0).then_some(position.visible)
    }
    fn shape(&self, seq: u64) -> Option<Image> {
        let h = self.header();
        let (slot, meta) = h.begin_shape_read(seq)?;
        if !meta.valid(SLOT_BYTES) {
            return None;
        }
        let mut data = Vec::with_capacity(meta.data_bytes as usize);
        // SAFETY: slot and length are bounded by the fixed protocol layout. Never
        // borrow a mutable driver pixel buffer as an immutable Rust byte slice.
        let start = slot_pixel_offset(slot);
        for i in 0..meta.data_bytes as usize {
            data.push(unsafe {
                (*self.view.Value.cast::<AtomicU8>().add(start + i)).load(Ordering::Relaxed)
            });
        }
        if !h.finish_shape_read(slot, seq) {
            return None;
        }
        decode_shape(meta, &data)
    }
    pub(crate) fn sample(&mut self, bounds: [i32; 4]) -> Option<(Sample, Option<Arc<Image>>)> {
        if !self.active() {
            return None;
        }
        let pos = self.header().read_position()?;
        if pos.pos_seq == 0 {
            return None;
        }
        if !pos.visible {
            return Some((Sample::new(false, None), None));
        }
        if self.seq != pos.shape_seq || self.image.is_none() {
            let shape = self.shape(pos.shape_seq)?;
            self.image = Some(Arc::new(shape));
            self.seq = pos.shape_seq;
        }
        let mut sample = Sample::new(true, None);
        if pos.position_valid {
            sample.position = hotspot(bounds, pos.x, pos.y, self.image.as_ref()?.hotspot);
        }
        Some((sample, self.image.clone()))
    }
}
fn hotspot(bounds: [i32; 4], x: i32, y: i32, hot: (u16, u16)) -> Option<(i32, i32)> {
    let x = bounds[0].checked_add(x.checked_add(hot.0.into())?)?;
    let y = bounds[1].checked_add(y.checked_add(hot.1.into())?)?;
    ((bounds[0]..bounds[2]).contains(&x) && (bounds[1]..bounds[3]).contains(&y)).then_some((x, y))
}
fn decode_shape(meta: ShapeMeta, data: &[u8]) -> Option<Image> {
    if !meta.valid(SLOT_BYTES) || data.len() != meta.data_bytes as usize {
        return None;
    }
    let mono = meta.shape_type == ShapeType::Monochrome;
    let w = meta.width as usize;
    let rows = meta.height as usize;
    let stride = w.div_ceil(32) * 4;
    let mut image = Image {
        width: w as u16,
        height: (if mono { rows / 2 } else { rows }) as u16,
        hotspot: (
            meta.hotspot_x.try_into().ok()?,
            meta.hotspot_y.try_into().ok()?,
        ),
        color: Vec::new(),
        mask: vec![0; stride * rows],
    };
    for (y, row) in data
        .chunks_exact(meta.pitch as usize)
        .take(rows)
        .enumerate()
    {
        let mask = &mut image.mask[y * stride..(y + 1) * stride];
        if mono {
            let n = w.div_ceil(8);
            mask[..n].copy_from_slice(&row[..n]);
            continue;
        }
        for (x, &pixel) in row.as_chunks::<4>().0.iter().take(w).enumerate() {
            let mut bgra = pixel;
            if meta.shape_type == ShapeType::MaskedColor {
                if bgra[3] != 0 {
                    mask[x / 8] |= 128 >> (x % 8);
                }
                bgra[3] = 0;
            } else if bgra[3] == 0 {
                mask[x / 8] |= 128 >> (x % 8);
            }
            image.color.extend_from_slice(&bgra);
        }
    }
    image.validate().ok()?;
    Some(image)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_activation_consumes_the_pinned_process_once_after_mode_setup() {
        let meters = crate::media::Meters::default();
        let pid = std::process::id();
        for mut pending in [
            PendingCursor::prepare(false, pid),
            PendingCursor::prepare(true, 0),
        ] {
            pending.activate(&meters, |_| panic!());
        }
        let mut failed = PendingCursor::prepare(true, pid);
        failed.activate(&meters, |_| anyhow::bail!("attach failed"));
        failed.activate(&meters, |_| panic!());
        assert!(meters.driver_pointer.lock().unwrap().is_none());

        let mut pending = PendingCursor::prepare(true, pid);
        assert!(meters.driver_pointer.lock().unwrap().is_none());
        pending.activate(&meters, |_| Ok(Pointer::mapping(7)?.0));
        pending.activate(&meters, |_| panic!());
        let guard = meters.driver_pointer.lock().unwrap();
        assert_eq!(guard.as_ref().unwrap().generation, 7);
    }

    #[test]
    fn shared_cursor_follows_driver_visibility_shape_and_generation() {
        let (mut p, _section) = Pointer::mapping(5).unwrap();
        let bounds = [-1920, 80, 0, 1160];
        assert!(!p.active());
        p.header().set_state(State::Active);
        assert!(p.sample(bounds).is_none());
        assert_eq!(p.visibility(), None);
        p.header().publish_position(true, true, 6, 9, 1, 3, 80);
        assert!(p.sample(bounds).is_none());
        let h = p.header();
        let seq = h.next_shape_seq();
        let slot = h.begin_shape_write(seq);
        let meta = ShapeMeta {
            seq,
            shape_id: 2,
            shape_type: ShapeType::Alpha,
            width: 2,
            height: 1,
            pitch: 8,
            data_bytes: 8,
            hotspot_x: 1,
            hotspot_y: 0,
        };
        h.commit_shape_write(slot, meta);
        assert_eq!(p.visibility(), Some(true));
        let (sample, image) = p.sample(bounds).unwrap();
        assert_eq!(sample.position, Some((-1913, 89)));
        assert_eq!(sample.code, Some(15));
        p.header().publish_position(true, false, 7, 9, 2, 3, 80);
        let (next, again) = p.sample(bounds).unwrap();
        assert!(next.position.is_none());
        assert!(Arc::ptr_eq(&image.unwrap(), &again.unwrap()));
        p.header().publish_position(false, false, 0, 0, 3, 3, 80);
        assert_eq!(p.sample(bounds), Some((Sample::new(false, None), None)));
        assert_eq!(p.visibility(), Some(false));
        p.header().set_state(State::Failed(1));
        assert_eq!(p.visibility(), None);
        assert!(p.sample(bounds).is_none());
        p.header().init_host(6);
        p.header().set_state(State::Active);
        assert!(!p.active());
    }
    #[test]
    fn padded_cursor_planes_and_monitor_offset() {
        let mut m = ShapeMeta {
            seq: 1,
            shape_id: 2,
            shape_type: ShapeType::Alpha,
            width: 2,
            height: 1,
            pitch: 12,
            data_bytes: 12,
            hotspot_x: 1,
            hotspot_y: 0,
        };
        let bytes = [1, 2, 3, 255, 0, 0, 0, 0, 0, 0, 0, 0];
        let a = decode_shape(m, &bytes).unwrap();
        assert_eq!(a.mask, [64, 0, 0, 0]);
        assert_eq!(a.color, bytes[..8]);
        assert_eq!(
            hotspot([-1920, 30, 0, 100], -1, 2, a.hotspot),
            Some((-1920, 32))
        );
        assert_eq!(hotspot([0, 0, 8, 8], i32::MAX, 0, a.hotspot), None);
        assert_eq!(hotspot([0, 0, 8, 8], 7, 0, a.hotspot), None);
        m.shape_type = ShapeType::MaskedColor;
        let xor = decode_shape(m, &bytes).unwrap();
        assert_eq!(xor.mask[0], 128);
        assert_eq!(xor.color[3], 0);
        m.shape_type = ShapeType::Monochrome;
        m.height = 2;
        m.pitch = 1;
        m.data_bytes = 2;
        let mono = decode_shape(m, &[128, 64]).unwrap();
        assert_eq!(mono.height, 1);
        assert!(mono.color.is_empty());
        assert_eq!(mono.mask, [128, 0, 0, 0, 64, 0, 0, 0]);
        assert!(decode_shape(m, &[0]).is_none());
        m.hotspot_x = -1;
        assert!(decode_shape(m, &[1, 2]).is_none());
        m.data_bytes = u32::MAX;
        assert!(decode_shape(m, &[]).is_none());
    }
}
