//! Per-slot upload and command preparation. No image data crosses the CPU.
use anyhow::{Result, ensure};
use ash::vk;
use lowlat_decode::h264::dpb::MAX_FRAMES;
use std::ptr::NonNull;

pub(super) struct Mapping(NonNull<u8>);

// SAFETY: Vulkan mappings are not thread-affine. Only the owning submission
// can write, after its fence retires. Retired sessions keep the allocation.
unsafe impl Send for Mapping {}

impl Mapping {
    pub(super) unsafe fn new(device: &ash::Device, memory: vk::DeviceMemory) -> Result<Self> {
        // SAFETY: this is a dedicated HOST_VISIBLE | HOST_COHERENT allocation.
        let ptr = unsafe {
            device.map_memory(
                memory,
                0,
                super::session::MAX_INPUT,
                vk::MemoryMapFlags::empty(),
            )?
        };
        Ok(Self(NonNull::new(ptr.cast()).ok_or_else(|| {
            anyhow::anyhow!("Null Vulkan input mapping")
        })?))
    }

    pub(super) fn write(&mut self, pending: bool, bytes: &[u8], size: u64) -> Result<()> {
        ensure!(!pending, "Cannot overwrite pending Vulkan input");
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= size && size <= super::session::MAX_INPUT,
            "Invalid aligned Vulkan input"
        );
        // SAFETY: the mapping spans MAX_INPUT and the source is a distinct
        // encoded packet. Do not read uninitialized device memory.
        unsafe { write_unit(self.0, bytes, size as usize) };
        Ok(())
    }
}

unsafe fn write_unit(ptr: NonNull<u8>, bytes: &[u8], size: usize) {
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.as_ptr(), bytes.len());
        std::ptr::write_bytes(ptr.as_ptr().add(bytes.len()), 0, size - bytes.len());
    }
}

pub(super) fn used_slots(
    storage: &mut [usize; MAX_FRAMES + 1],
    refs: impl ExactSizeIterator<Item = usize>,
    target: usize,
) -> Result<&[usize]> {
    let count = refs.len();
    ensure!(count <= MAX_FRAMES, "Too many Vulkan references");
    for (dst, slot) in storage.iter_mut().zip(refs) {
        *dst = slot;
    }
    storage[count] = target;
    Ok(&storage[..=count])
}

pub(super) fn begin_slots<'a, 'b>(
    storage: &'a mut [vk::VideoReferenceSlotInfoKHR<'b>; MAX_FRAMES + 1],
    slots: &[vk::VideoReferenceSlotInfoKHR<'b>],
    target: &'b vk::VideoPictureResourceInfoKHR<'b>,
) -> Result<&'a [vk::VideoReferenceSlotInfoKHR<'b>]> {
    ensure!(
        slots.len() <= MAX_FRAMES,
        "Too many Vulkan reference bindings"
    );
    storage[..slots.len()].copy_from_slice(slots);
    storage[slots.len()] = vk::VideoReferenceSlotInfoKHR::default()
        .slot_index(-1)
        .picture_resource(target);
    Ok(&storage[..=slots.len()])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn map_once_and_reuse_the_same_coherent_allocation() {
        use ash::vk::Handle;
        use std::ffi::c_void;
        unsafe extern "system" fn map(
            _: vk::Device,
            memory: vk::DeviceMemory,
            offset: u64,
            size: u64,
            flags: vk::MemoryMapFlags,
            out: *mut *mut c_void,
        ) -> vk::Result {
            if offset != 0
                || size != super::super::session::MAX_INPUT
                || !flags.is_empty()
                || memory == vk::DeviceMemory::null()
            {
                return vk::Result::ERROR_MEMORY_MAP_FAILED;
            }
            // The test handle points at the fixture allocation for this call.
            unsafe {
                out.write(memory.as_raw() as *mut c_void);
            }
            vk::Result::SUCCESS
        }
        let device = unsafe {
            ash::Device::load_with(
                |name| {
                    if name == c"vkMapMemory" {
                        map as vk::PFN_vkMapMemory as *const () as *const c_void
                    } else {
                        std::ptr::null()
                    }
                },
                vk::Device::null(),
            )
        };
        let mut bytes = vec![0u8; super::super::session::MAX_INPUT as usize];
        let memory = vk::DeviceMemory::from_raw(bytes.as_mut_ptr() as u64);
        assert!(unsafe { Mapping::new(&device, vk::DeviceMemory::null()) }.is_err());
        let mut mapping = unsafe { Mapping::new(&device, memory) }.unwrap();
        mapping.write(false, &[5; 16], 16).unwrap();
        mapping.write(false, &[1; 5], 8).unwrap();
        assert_eq!(&bytes[..5], &[1; 5]);
        assert_eq!(&bytes[5..8], &[0; 3]);
        assert_eq!(&bytes[8..16], &[5; 8]);
    }

    #[test]
    fn padded_upload_never_overwrites_a_pending_slot_or_the_tail() {
        let mut storage = [0x55; 9];
        let mut mapping = Mapping(NonNull::new(storage.as_mut_ptr()).unwrap());
        for (pending, size) in [
            (true, 8),
            (false, 2),
            (false, super::super::session::MAX_INPUT + 1),
        ] {
            assert!(mapping.write(pending, &[1, 2, 3], size).is_err());
        }
        assert!(mapping.write(false, &[], 0).is_err());
        assert_eq!(storage, [0x55; 9]);
        mapping.write(false, &[1, 2, 3], 8).unwrap();
        mapping.write(false, &[9, 8], 2).unwrap();
        assert_eq!(storage, [9, 8, 3, 0, 0, 0, 0, 0, 0x55]);
    }

    #[test]
    fn slots_keep_reference_order_and_append_the_inactive_target() {
        let mut ids = [0; MAX_FRAMES + 1];
        assert_eq!(
            used_slots(&mut ids, [2, 0].into_iter(), 1).unwrap(),
            &[2, 0, 1]
        );
        assert_eq!(used_slots(&mut ids, std::iter::empty(), 3).unwrap(), &[3]);
        assert!(used_slots(&mut ids, 0..MAX_FRAMES + 1, 0).is_err());
        let target = vk::VideoPictureResourceInfoKHR::default();
        let mut storage = [vk::VideoReferenceSlotInfoKHR::default(); MAX_FRAMES + 1];
        let refs = [vk::VideoReferenceSlotInfoKHR::default().slot_index(5); MAX_FRAMES + 1];
        assert!(begin_slots(&mut storage, &refs, &target).is_err());
        let result = begin_slots(&mut storage, &refs[..MAX_FRAMES], &target).unwrap();
        assert_eq!(result[0].slot_index, 5);
        assert_eq!(result[MAX_FRAMES].slot_index, -1);
        assert!(std::ptr::eq(result[MAX_FRAMES].p_picture_resource, &target));
    }
}
