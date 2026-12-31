//! Same-device decode/render dependencies. No image copies or CPU waits.
use super::device::Context;
use anyhow::Result;
use ash::vk;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

pub struct Sync {
    context: Arc<Context>,
    pub decode: vk::Semaphore,
    pub graphics: vk::Semaphore,
    decoded: AtomicU64,
    state: Mutex<super::surface_usage::Usage>,
}
impl Sync {
    pub fn new(context: Arc<Context>) -> Result<Arc<Self>> {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let decode = unsafe { context.raw.create_semaphore(&info, None)? };
        let graphics = match unsafe { context.raw.create_semaphore(&info, None) } {
            Ok(value) => value,
            Err(error) => {
                unsafe { context.raw.destroy_semaphore(decode, None) };
                return Err(error.into());
            }
        };
        Ok(Arc::new(Self {
            context,
            decode,
            graphics,
            decoded: AtomicU64::new(0),
            state: Mutex::new(super::surface_usage::Usage::default()),
        }))
    }
    pub fn next_decode(&self) -> u64 {
        self.decoded
            .load(Ordering::Acquire)
            .checked_add(1)
            .expect("GPU timeline exhausted")
    }
    pub fn submitted(&self, value: u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .decoded(value);
        self.decoded.store(value, Ordering::Release);
    }
    pub fn graphics_value(&self, used: &[usize]) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .decode_wait(used)
    }
    pub fn select(&self, surface: usize) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .select(surface);
    }
    pub fn selected(&self, surface: usize) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .selected(surface)
    }
    pub fn prepare_submit(&self, surface: usize) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prepare(surface);
    }
    pub fn before_submit(&self, queue: &wgpu::Queue) -> Option<(u64, u64)> {
        let (ready, value) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stage()?;
        // Called only from the Linux painter's immediate submit hook. No
        // other submission/mapping can consume the staged dependencies.
        let hal =
            unsafe { queue.as_hal::<wgpu::hal::api::Vulkan>() }.expect("Vulkan graphics queue");
        hal.add_wait_semaphore(
            self.decode,
            Some(ready),
            self.context.sync2.graphics_stage(),
        );
        hal.add_signal_semaphore(self.graphics, Some(value));
        Some((ready, value))
    }
    // Latest submitted decode on this timeline, not a scanout timestamp.
    pub fn decode_done(&self) -> Option<bool> {
        let target = self.decoded.load(Ordering::Acquire);
        if target == 0 {
            return None;
        }
        // SAFETY: the session owns this timeline throughout the nonblocking query.
        unsafe { self.context.raw.get_semaphore_counter_value(self.decode) }
            .ok()
            .map(|value| value >= target)
    }
    // Only synchronization metadata. No wait, command submission or image access.
    pub fn completed_at_return(&self, (ready, value): (u64, u64)) -> Option<super::Completion> {
        // SAFETY: this Sync owns both timeline semaphores on the live device.
        unsafe {
            if self
                .context
                .raw
                .get_semaphore_counter_value(self.graphics)
                .ok()?
                >= value
            {
                return Some(super::Completion::Rendered);
            }
            if self
                .context
                .raw
                .get_semaphore_counter_value(self.decode)
                .ok()?
                < ready
            {
                return Some(super::Completion::DecodePending);
            }
        }
        Some(super::Completion::RenderPending)
    }
    pub fn after_submit(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish();
    }
}
impl Drop for Sync {
    fn drop(&mut self) {
        // A callback can retain these semaphores beyond Session teardown.
        // Its last owner must also drain any later render submission. This
        // wait happens only at teardown, never in the per-picture path.
        if self.context.wait_graphics().is_err() {
            struct Retired {
                _context: Arc<Context>,
                _semaphores: [vk::Semaphore; 2],
            }
            static RETIRED: std::sync::OnceLock<Mutex<Vec<Retired>>> = std::sync::OnceLock::new();
            RETIRED
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Retired {
                    _context: self.context.clone(),
                    _semaphores: [self.decode, self.graphics],
                });
            return;
        }
        unsafe {
            self.context.raw.destroy_semaphore(self.decode, None);
            self.context.raw.destroy_semaphore(self.graphics, None);
        }
    }
}
