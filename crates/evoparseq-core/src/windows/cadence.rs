//! Measure completed submissions, never wait on a GPU query or queue a frame.
use super::{ID3D11Device, IDXGIDevice, IDXGIOutput1, Instant, Interface};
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

#[derive(Default)]
enum Trial {
    #[default]
    Idle,
    Comparing(u64),
    Restore,
    Done,
}

impl Trial {
    // Only try a small relative scheduling adjustment when DXGI has
    // actually accumulated updates while synchronous submission fell behind.
    fn adjust(&mut self, w: &Window, mut set: impl FnMut(i32) -> bool) {
        match *self {
            Self::Idle
                if w.frames >= 8
                    && w.slow * 2 > w.frames
                    && w.accumulated > w.frames
                    && w.mean() > 0 =>
            {
                *self = if set(1) {
                    Self::Comparing(w.mean())
                } else {
                    Self::Done
                };
            }
            Self::Comparing(before) if w.frames >= 8 && w.mean() * 10 < before * 9 => {
                *self = Self::Done
            }
            Self::Comparing(_) | Self::Restore => {
                *self = if set(0) { Self::Done } else { Self::Restore };
            }
            _ => {}
        }
    }
}

pub(super) struct Monitor {
    start: Instant,
    last: Instant,
    window: Window,
    trial: Trial,
    virtual_display: bool,
}

impl Monitor {
    pub(super) fn new(virtual_display: bool) -> Self {
        Self {
            start: Instant::now(),
            last: Instant::now(),
            window: Window::default(),
            trial: Trial::Idle,
            virtual_display,
        }
    }
    pub(super) fn record(
        &mut self,
        phases: [u64; 4],
        updates: u32,
        fps: u32,
        output: &IDXGIOutput1,
        device: &ID3D11Device,
    ) {
        self.record_with(
            phases,
            updates,
            fps,
            || current(output),
            |level| {
                // SAFETY: this is the capture-owned D3D11 device.
                unsafe {
                    device.cast::<IDXGIDevice>().is_ok_and(|dxgi| {
                        (level == 0 || dxgi.GetGPUThreadPriority().ok() == Some(0))
                            && dxgi.SetGPUThreadPriority(level).is_ok()
                    })
                }
            },
        );
    }
    fn record_with(
        &mut self,
        phases: [u64; 4],
        updates: u32,
        fps: u32,
        mode: impl FnOnce() -> Option<(u32, u32, u32)>,
        mut priority: impl FnMut(i32) -> bool,
    ) {
        let now = Instant::now();
        if now.duration_since(self.last).as_millis() >= 250 {
            self.start = now;
            self.window = Window::default();
            if matches!(self.trial, Trial::Comparing(_)) {
                self.trial.adjust(&self.window, &mut priority);
            }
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
        self.trial.adjust(&w,|level|{
            let applied = priority(level);
            log::info!(target:crate::diagnostics::TARGET,"nvenc_schedule relative={level} applied={applied}");
            applied
        });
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
fn distinguishes_slow_source_from_backlogged_submission() {
    let mut w = Window::default();
    let mut t = Trial::Idle;
    for _ in 0..24 {
        w.add([500, 500, 39000, 1000], 1, 60);
    }
    assert_eq!(w.mean(), 41000);
    assert_eq!(w.peak, 41000);
    assert_eq!(w.totals, [12000, 12000, 936000, 24000]);
    t.adjust(&w, |_| panic!());
    w.add([0, 0, 41000, 0], 3, 60);
    let mut denied = Trial::Idle;
    denied.adjust(&w, |_| false);
    denied.adjust(&w, |_| panic!());
    t.adjust(&w, |level| {
        assert_eq!(level, 1);
        true
    });
    assert!(matches!(t, Trial::Comparing(41000)));
    t.adjust(&w, |level| {
        assert_eq!(level, 0);
        true
    });
    t.adjust(&w, |_| panic!());
    let mut fast = Window::default();
    for _ in 0..60 {
        fast.add([1, 2, 5000, 3], 2, 60);
    }
    Trial::Idle.adjust(&fast, |_| panic!());
    let mut improved = Trial::Comparing(41000);
    improved.adjust(&fast, |_| panic!());
    assert!(matches!(improved, Trial::Done));
    let mut m = Monitor::new(true);
    for _ in 0..10 {
        m.record_with([1, 1, 40000, 1], 2, 60, || None, |_| true);
    }
    m.start -= std::time::Duration::from_secs(2);
    m.record_with(
        [1, 1, 40000, 1],
        2,
        60,
        || Some((1920, 1080, 60)),
        |v| v == 1,
    );
    assert_eq!(m.window.frames, 0);
    assert!(matches!(m.trial, Trial::Comparing(40003)));
    assert!(m.virtual_display);
    m.last -= std::time::Duration::from_secs(1);
    m.record_with([1; 4], 1, 60, || None, |_| false);
    assert!(matches!(m.trial, Trial::Restore));
    assert_eq!(m.window.frames, 1);
    m.trial.adjust(&m.window, |level| level == 0);
    assert!(matches!(m.trial, Trial::Done));
}
