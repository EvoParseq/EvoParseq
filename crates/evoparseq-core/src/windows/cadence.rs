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
        self.record_with(phases, updates, fps, || {
            // SAFETY: the capture owns the live output throughout this query.
            let desc = unsafe { output.GetDesc() }.ok()?;
            current(&desc.DeviceName)
        });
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
fn current(name: &[u16]) -> Option<(u32, u32, u32)> {
    if name.first().is_none_or(|v| *v == 0) || !name.contains(&0) {
        return None;
    }
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: the name is terminated and the output structure is sized.
    unsafe {
        let valid = EnumDisplaySettingsW(
            windows::core::PCWSTR(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .as_bool();
        if valid {
            timing(&mode)
        } else {
            None
        }
    }
}

// Windows reports 0 or 1 for an unspecified default refresh rate.
fn timing(mode: &DEVMODEW) -> Option<(u32, u32, u32)> {
    let (width, height, hz) = (mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency);
    (width != 0 && height != 0 && hz > 1).then_some((width, height, hz))
}

#[test]
fn unavailable_display_is_unknown_and_never_uses_the_primary() {
    assert_eq!(current(&[]), None);
    assert_eq!(current(&[0]), None);
    assert_eq!(current(&[65; 32]), None);
    let name: Vec<_> = "EvoParseq-absent-fixture"
        .encode_utf16()
        .chain([0])
        .collect();
    assert_eq!(current(&name), None);
    for hz in [0, 1, 24, 30, 60, 120, 240] {
        let mut mode = DEVMODEW {
            dmPelsWidth: 1920,
            dmPelsHeight: 1080,
            dmDisplayFrequency: hz,
            ..Default::default()
        };
        assert_eq!(
            timing(&mode),
            if hz > 1 { Some((1920, 1080, hz)) } else { None }
        );
        mode.dmPelsHeight = 0;
        assert_eq!(timing(&mode), None);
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
