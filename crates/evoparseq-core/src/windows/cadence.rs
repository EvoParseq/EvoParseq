//! Measure completed submissions, never wait on a GPU query or queue a frame.
use super::{IDXGIOutput1, Instant};
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};

#[derive(Default)]
struct Window {
    frames: u64,
    accumulated: u64,
    slow: u64,
    totals: [u64; 4],
    peak: u64,
}

impl Window {
    fn add(&mut self, phases: [u64; 4], updates: u32, fps: u32) {
        let us = phases.iter().sum::<u64>();
        self.frames += 1;
        self.accumulated += u64::from(updates);
        self.peak = self.peak.max(us);
        self.slow += u64::from(us.saturating_mul(u64::from(fps)) > 1_000_000);
        for (sum, value) in self.totals.iter_mut().zip(phases) {
            *sum += value;
        }
    }

    fn mean(&self) -> u64 {
        self.totals.iter().sum::<u64>() / self.frames.max(1)
    }
}

pub(super) struct Monitor {
    start: Instant,
    last: Instant,
    window: Window,

    virtual_display: bool,
}

impl Monitor {
    pub(super) fn new(virtual_display: bool) -> Self {
        Self {
            start: Instant::now(),
            last: Instant::now(),
            window: Window::default(),

            virtual_display,
        }
    }
    pub(super) fn record(
        &mut self,
        phases: [u64; 4],
        updates: u32,
        fps: u32,
        output: &IDXGIOutput1,
    ) {
        self.record_with(phases, updates, fps, || current(output));
    }
    fn record_with(
        &mut self,
        phases: [u64; 4],
        updates: u32,
        fps: u32,
        mode: impl FnOnce() -> Option<(u32, u32, u32)>,
    ) {
        let now = Instant::now();
        if now.duration_since(self.last).as_millis() >= 250 {
            self.start = now;
            self.window = Window::default();
        }
        self.last = now;
        self.window.add(phases, updates, fps);
        if self.start.elapsed().as_secs() == 0 {
            return;
        }
        self.start = Instant::now();
        let w = std::mem::take(&mut self.window);
        let avg = w.totals.map(|v| v / w.frames);
        log::info!(target:crate::diagnostics::TARGET,"nvenc_window frames={} dxgi_updates={} slow={} peak_us={} mean_us={} map_submit_lock_release_us={avg:?} virtual={} current_mode={:?}",w.frames,w.accumulated,w.slow,w.peak,w.mean(),self.virtual_display,mode());
    }
}
fn current(output: &IDXGIOutput1) -> Option<(u32, u32, u32)> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: GetDesc supplies the active output's GDI name. Keep the
    // terminated array alive through the read-only current-mode query.
    unsafe {
        let desc = output.GetDesc().ok()?;
        if !desc.DeviceName.contains(&0) {
            return None;
        }
        EnumDisplaySettingsW(
            windows::core::PCWSTR(desc.DeviceName.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .as_bool()
        .then_some((mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency))
    }
}

#[test]
fn cadence_groups_stages_and_discards_idle_gaps() {
    let mut m = Monitor::new(true);
    for _ in 0..10 {
        m.record_with([500, 500, 39000, 1000], 3, 60, || None);
    }
    assert_eq!(m.window.mean(), 41000);
    assert_eq!(m.window.accumulated, 30);
    assert_eq!(m.window.slow, 10);
    assert_eq!(m.window.peak, 41000);
    assert_eq!(m.window.totals, [5000, 5000, 390000, 10000]);
    m.last -= std::time::Duration::from_secs(1);
    m.record_with([1; 4], 1, 60, || None);
    assert_eq!(m.window.frames, 1);
    assert_eq!(m.window.slow, 0);
    m.start -= std::time::Duration::from_secs(2);
    m.record_with([1; 4], 1, 60, || Some((1920, 1080, 60)));
    assert_eq!(m.window.frames, 0);
    assert!(m.virtual_display);
}
