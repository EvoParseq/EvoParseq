//! Session-owned display and native Windows input adapters.
mod input;
pub(crate) mod pads;
use crate::{
    config::Video,
    control::{State, ABSOLUTE},
    media::{Meters, Source},
    vdd::{Driver, Target},
    windows::{take_frame_reset, Capture},
};
use anyhow::{ensure, Result};
use input::{Keyboard, Mouse, MouseButton, Native};
use std::{
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

// 0 is reserved for an invalid position (focus loss or no pointer yet).
fn physical(rect: [i32; 4], x: u16, y: u16) -> Option<(i32, i32)> {
    let axis = |start: i32, end: i32, n: u16| {
        if start >= end || n == 0 {
            return None;
        }
        let span = i64::from(end) - i64::from(start) - 1;
        Some((i64::from(start) + (i64::from(n - 1) * span + 32767) / 65534) as i32)
    };
    Some((axis(rect[0], rect[2], x)?, axis(rect[1], rect[3], y)?))
}

// Map a physical pixel to the centre of its normalized virtual-desktop cell.
// This sends movement itself, rather than warping then sending zero movement.
fn absolute_coordinates(rect: [i32; 4], point: (i32, i32)) -> Option<(u16, u16)> {
    let axis = |start: i32, end: i32, point: i32| {
        if start >= end || point < start || point >= end {
            return None;
        }
        let span = i64::from(end) - i64::from(start);
        let offset = i64::from(point) - i64::from(start);
        Some((((offset * 2 + 1) * 65536) / (span * 2)).min(65535) as u16)
    };
    Some((
        axis(rect[0], rect[2], point.0)?,
        axis(rect[1], rect[3], point.1)?,
    ))
}
fn in_physical_coordinates<T>(action: impl FnOnce() -> Result<T>) -> Result<T> {
    use windows::Win32::UI::HiDpi::*;
    let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) };
    ensure!(
        !previous.0.is_null(),
        "cannot enter physical input DPI context"
    );
    let result = action();
    let restored = unsafe { SetThreadDpiAwarenessContext(previous) };
    ensure!(!restored.0.is_null(), "cannot restore input DPI context");
    result
}
fn virtual_desktop() -> Result<[i32; 4]> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    in_physical_coordinates(|| unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        ensure!(
            width > 0 && height > 0,
            "input desktop bounds are unavailable"
        );
        Ok([
            x,
            y,
            x.checked_add(width)
                .ok_or_else(|| anyhow::anyhow!("desktop width overflow"))?,
            y.checked_add(height)
                .ok_or_else(|| anyhow::anyhow!("desktop height overflow"))?,
        ])
    })
}
fn absolute_motion(mouse: &mut dyn Mouse, point: (i32, i32), desktop: [i32; 4]) -> Result<()> {
    let (x, y) = absolute_coordinates(desktop, point)
        .ok_or_else(|| anyhow::anyhow!("absolute pointer is outside the current input desktop"))?;
    mouse.move_abs(x, y)?;
    Ok(())
}
/// Input-enabled absolute sessions must publish mouse activity before the first
/// decoded frame supplies client pointer coordinates. Ignore other modes.
fn activate_mouse(input: u8, mouse: &mut dyn Mouse) -> Result<()> {
    if input == ABSOLUTE {
        mouse.move_rel(0, 0)?;
    }
    Ok(())
}
#[derive(Default)]
struct PointerGuard {
    output: Option<[i32; 4]>,
    blocked: u8,
}

impl PointerGuard {
    // An interrupted drag must not turn into a fresh press on another display.
    fn filter(&mut self, output: Option<[i32; 4]>, state: &mut State) -> bool {
        let changed = self.output != output;
        let ready = changed && output.is_some();
        self.blocked &= state.buttons;
        if output.is_none() || (self.output.is_some() && changed) {
            self.blocked |= state.buttons;
        }
        self.output = output;
        if output.is_none() || self.blocked != 0 {
            state.x = 0;
            state.y = 0;
            state.buttons = 0;
        }
        ready
    }
}

struct Seat {
    guard: PointerGuard,
    transition: crate::control::DesktopTransition,
    keyboard: Box<dyn Keyboard>,
    mouse: Box<dyn Mouse>,
    previous: State,
    desktop: Option<crate::desktop_access::Binding>,
}
impl Seat {
    fn open(state: State) -> Result<Self> {
        ensure!(
            matches!(state.input, ABSOLUTE | crate::control::RELATIVE),
            "unsupported input mode"
        );
        let desktop = crate::desktop_access::Binding::input()?;
        let (keyboard, mouse) = Native::open()?;
        let mut previous = state;
        previous.release();
        Ok(Self {
            guard: Default::default(),
            transition: Default::default(),
            keyboard,
            mouse,
            previous,
            desktop: Some(desktop),
        })
    }
    fn sync(&mut self, mut state: State, meters: &Meters) -> Result<()> {
        let changed = self
            .desktop
            .as_mut()
            .map(|desktop| desktop.ensure_current(self.transition.requires_check(&state)))
            .transpose()?
            .unwrap_or(false);
        if changed {
            for index in 0..256 {
                if self.previous.pressed(index) {
                    let _ = self.keyboard.key(index, false);
                }
            }
            for (i, &button) in MouseButton::ALL.iter().enumerate() {
                if self.previous.buttons & (1 << i) != 0 {
                    let _ = self.mouse.button(button, false);
                }
            }
            self.previous.release();
            self.previous.x = state.x;
            self.previous.y = state.y;
            self.previous.wheel = state.wheel;
        }
        self.transition.filter(changed, &mut state);
        if state.keys != self.previous.keys {
            for index in 0..256 {
                let down = state.pressed(index);
                if down != self.previous.pressed(index) {
                    self.keyboard.key(index, down)?;
                    self.previous.key(index, down);
                }
            }
        }
        let mode_changed = state.input != self.previous.input;
        if mode_changed && state.input == crate::control::RELATIVE {
            // Desktop coordinates are not cumulative relative counters. Keep
            // held keys/buttons, but consume the new route's initial baseline.
            self.previous.x = state.x;
            self.previous.y = state.y;
        }
        if state.input == ABSOLUTE {
            let output = *meters.output.lock().unwrap();
            let count = crate::control::display_count(state.display);
            let (x, index) = crate::control::split_x(state.x, count);
            let target = {
                let group = meters.companions.lock().unwrap();
                if count != group.len() + 1 {
                    None
                } else if index == 0 {
                    output
                } else {
                    *group[index - 1].output.lock().unwrap()
                }
            };
            let mut point = target.and_then(|rect| physical(rect, x, state.y));
            // Guard against a missing destination, but keep the primary as the
            // stable identity so a drag across ready monitors stays pressed.
            let ready = output.filter(|_| target.is_some() && (count == 1 || point.is_some()));
            if self.guard.filter(ready, &mut state) {
                // The VDD and capture bounds exist now; client video dimensions
                // are not required to deliver this initial mouse activity.
                activate_mouse(state.input, &mut *self.mouse)?;
            }
            // Consume cumulative wheel updates without injecting them while
            // the pointer has no valid destination, including focus loss.
            if state.x == 0 {
                // The guard can cancel an otherwise valid target during a drag.
                point = None;
                self.previous.wheel = state.wheel;
            }
            let press = state.buttons & !self.previous.buttons != 0;
            if mode_changed
                || state.display != self.previous.display
                || state.x != self.previous.x
                || state.y != self.previous.y
                || press
                || state.wheel != self.previous.wheel
            {
                if let Some((x, y)) = point {
                    if count > 1 {
                        self.mouse.move_physical(x, y)?;
                        meters.pointer_output.store(index as u8, Ordering::Release);
                    } else {
                        absolute_motion(&mut *self.mouse, (x, y), virtual_desktop()?)?;
                    }
                }
            }
        } else {
            let dx = state.x.wrapping_sub(self.previous.x) as i16;
            let dy = state.y.wrapping_sub(self.previous.y) as i16;
            if dx != 0 || dy != 0 {
                self.mouse.move_rel(i32::from(dx), i32::from(dy))?;
            }
        }
        for (i, &button) in MouseButton::ALL.iter().enumerate() {
            let mask = 1 << i;
            if (self.previous.buttons ^ state.buttons) & mask != 0 {
                self.mouse.button(button, state.buttons & mask != 0)?;
                self.previous.buttons ^= mask;
            }
        }
        let steps = state.wheel.wrapping_sub(self.previous.wheel).clamp(-32, 32);
        if steps != 0 {
            self.mouse.wheel(i32::from(steps))?;
        }
        self.previous = state;
        Ok(())
    }
}
impl Drop for Seat {
    fn drop(&mut self) {
        for index in 0..256 {
            if self.previous.pressed(index) {
                let _ = self.keyboard.key(index, false);
            }
        }
        for (i, &button) in MouseButton::ALL.iter().enumerate() {
            if self.previous.buttons & (1 << i) != 0 {
                let _ = self.mouse.button(button, false);
            }
        }
    }
}

// Each snapshot includes held keys/buttons and cumulative pointer counters.
// Under pressure prefer the latest state over replaying a stale backlog.
struct Pending {
    queue: Mutex<Option<std::collections::VecDeque<State>>>,
    wake: Condvar,
}
impl Pending {
    fn new() -> Self {
        Self {
            queue: Mutex::new(Some(Default::default())),
            wake: Condvar::new(),
        }
    }
    fn send(&self, state: State) {
        if let Some(q) = self.queue.lock().unwrap().as_mut() {
            if state.input == 0 || q.len() >= 64 {
                q.clear();
            }
            q.push_back(state);
            self.wake.notify_one();
        }
    }
    fn next(&self, timeout: Duration) -> Option<(State, bool)> {
        let (mut guard, _) = self
            .wake
            .wait_timeout_while(self.queue.lock().unwrap(), timeout, |queue| {
                queue.as_ref().is_some_and(|q| q.is_empty())
            })
            .unwrap();
        let state = guard.as_mut()?.pop_front();
        Some((state.unwrap_or_default(), state.is_none()))
    }
    fn close(&self) {
        *self.queue.lock().unwrap() = None;
        self.wake.notify_one();
    }
}

#[derive(Default)]
struct InputStatus {
    mode: AtomicU8,
    failures: AtomicU64,
    recoveries: AtomicU64,
}
#[derive(Default)]
struct WorkerTimings {
    since: Duration,
    peak_wait: Duration,
    peak_apply: Duration,
    samples: u64,
}

impl WorkerTimings {
    fn record(&mut self, wait: Duration, apply: Duration, now: Duration) {
        self.peak_wait = self.peak_wait.max(wait);
        self.peak_apply = self.peak_apply.max(apply);
        self.samples += 1;
        if now.saturating_sub(self.since) >= Duration::from_secs(2) {
            log::info!(target:crate::diagnostics::TARGET,"input_worker samples={} idle_wait_peak_us={} apply_peak_us={}",self.samples,self.peak_wait.as_micros(),self.peak_apply.as_micros());
            *self = Self {
                since: now,
                ..Self::default()
            };
        }
    }
}

#[test]
fn input_worker_peaks_reset_between_windows() {
    let mut stats = WorkerTimings::default();
    let ms = Duration::from_millis;
    stats.record(ms(150), ms(1), ms(150));
    stats.record(ms(5), ms(20), ms(175));
    assert_eq!((stats.peak_wait, stats.peak_apply), (ms(150), ms(20)));
    assert_eq!(stats.samples, 2);
    stats.record(ms(2), ms(1), ms(2000));
    assert_eq!(stats.samples, 0);
    stats.record(ms(3), ms(2), ms(2010));
    assert_eq!((stats.peak_wait, stats.peak_apply), (ms(3), ms(2)));
}

pub struct InputWorker {
    sender: Arc<Pending>,
    thread: Option<thread::JoinHandle<()>>,
    status: Arc<InputStatus>,
}
impl InputWorker {
    pub fn spawn(meters: Arc<Meters>) -> Self {
        let tx = Arc::new(Pending::new());
        let rx = tx.clone();
        let status = Arc::new(InputStatus::default());
        let active = status.clone();
        let thread = thread::spawn(move || {
            use crate::control::{InputEvent, InputSession};
            let mut session = InputSession::default();
            let start = Instant::now();
            let mut wait_start = start;
            let mut timings = WorkerTimings::default();
            while let Some((state, expired)) = rx.next(Duration::from_millis(750)) {
                let ready = Instant::now();
                let connected = session.device.is_some();
                if expired && connected {
                    log::warn!(target:crate::diagnostics::TARGET,"input_worker reason=heartbeat_timeout wait_us={}",ready.duration_since(wait_start).as_micros());
                }
                let event = session.apply(
                    state,
                    start.elapsed().as_micros().min(u64::MAX as u128) as u64,
                    Seat::open,
                    |device, s| device.sync(s, &meters),
                );
                let elapsed = ready.elapsed();
                if connected || session.device.is_some() || !expired {
                    timings.record(
                        ready.duration_since(wait_start),
                        elapsed,
                        ready.duration_since(start),
                    );
                }
                if connected != session.device.is_some() {
                    log::info!(target:crate::diagnostics::TARGET,"hid_seat connected={} expired={} apply_us={}",session.device.is_some(),expired,elapsed.as_micros());
                }
                match event {
                    InputEvent::OpenFailed | InputEvent::SyncFailed => {
                        active.failures.fetch_add(1, Ordering::Relaxed);
                        log::warn!(target:crate::diagnostics::TARGET,"input_device state=unavailable operation={} retry_ms=250",if event==InputEvent::OpenFailed{"open"}else{"sync"});
                    }
                    InputEvent::Recovered => {
                        active.recoveries.fetch_add(1, Ordering::Relaxed);
                        log::info!(target:crate::diagnostics::TARGET,"input_device state=recovered");
                    }
                    InputEvent::None => {}
                }
                active.mode.store(
                    if session.device.is_some() {
                        state.input
                    } else {
                        0
                    },
                    Ordering::Relaxed,
                );
                wait_start = Instant::now();
            }
            if session.device.is_some() {
                log::info!(target:crate::diagnostics::TARGET,"hid_seat connected=false reason=session_end");
            }
        });
        Self {
            sender: tx,
            thread: Some(thread),
            status,
        }
    }
    pub fn mode(&self) -> u8 {
        self.status.mode.load(Ordering::Relaxed)
    }
    pub fn health(&self) -> crate::control::InputHealth {
        crate::control::InputHealth {
            failures: self.status.failures.load(Ordering::Relaxed),
            recoveries: self.status.recoveries.load(Ordering::Relaxed),
        }
    }
    pub fn send(&self, s: State) {
        self.sender.send(s);
    }
}
impl Drop for InputWorker {
    fn drop(&mut self) {
        self.sender.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
// Declaration order matters: release the virtual driver before checking
// the physical source. Never save a temporary mode in the registry.
struct PhysicalGuard(Option<(String, crate::display_mode::Timing)>);
impl PhysicalGuard {
    fn snapshot() -> Self {
        let state = physical_output(None, OutputPolicy::Guard)
            .ok()
            .flatten()
            .and_then(|name| crate::display_mode::saved_physical(&name).map(|mode| (name, mode)));
        Self(state)
    }
}
impl Drop for PhysicalGuard {
    fn drop(&mut self) {
        let Some((name, mode)) = &self.0 else {
            return;
        };
        if physical_output(None, OutputPolicy::Guard)
            .ok()
            .flatten()
            .as_ref()
            == Some(name)
        {
            crate::display_mode::repair_physical(name, *mode);
        }
    }
}
fn render_index(
    adapters: &[crate::connection_settings::GpuPreference],
    preferred: Option<&crate::connection_settings::GpuPreference>,
    evohevc: bool,
) -> Result<usize> {
    let index = match preferred {
        Some(gpu) => gpu.match_index(adapters).ok_or_else(|| {
            anyhow::anyhow!("selected VDD render GPU is unavailable or ambiguous")
        })?,
        None if evohevc => adapters.iter().position(|g| g.vendor_id == 0x10de).ok_or(
            crate::config::EncoderIssue::Unsupported(crate::config::VideoCodec::Hevc),
        )?,
        None => 0,
    };
    ensure!(
        !evohevc || adapters.get(index).is_some_and(|g| g.vendor_id == 0x10de),
        crate::config::EncoderIssue::Unsupported(crate::config::VideoCodec::Hevc)
    );
    Ok(index)
}
struct Monitor {
    driver: Driver,
    _physical: PhysicalGuard,
    added: Target,
    last_ping: Instant,
    pending_mode: Option<(u32, u32, u32)>,
}
impl Monitor {
    fn open(
        video: Video,
        mode: u8,
        meters: &Arc<Meters>,
        preferred: Option<&crate::connection_settings::GpuPreference>,
        broaden: bool,
    ) -> Result<Self> {
        let mut driver = Driver::open(video.hdr, Arc::clone(meters))?;
        let adapters = crate::gpu_windows::enumerate()?;
        let identities: Vec<_> = adapters.iter().map(|a| a.preference.clone()).collect();
        let index = render_index(&identities, preferred, video.evohevc)?;
        let gpu = identities
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("no hardware render GPU"))?;
        let (w, h, hz) = dimensions(video, mode);
        // Fullscreen games can restore the driver preferred rate after Windows
        // confirmed the requested timing. Match the successful recreation path.
        let (initial, alternate) =
            arrival_order((w, h, hz), gpu.vendor_id, broaden, video.codec, video.hdr);
        log::info!(target:crate::diagnostics::TARGET,"vdd_mode_arrival width={w} height={h} preferred_hz={initial} requested_hz={hz}");
        let physical = PhysicalGuard::snapshot();
        let added = match driver.add(gpu.luid, w, h, initial) {
            Err(_) if initial != alternate => {
                drop(driver);
                driver = Driver::open(video.hdr, Arc::clone(meters))?;
                driver.add(gpu.luid, w, h, alternate)?
            }
            result => result?,
        };
        Ok(Self {
            driver,
            _physical: physical,
            added,
            last_ping: Instant::now(),
            pending_mode: Some((w, h, hz)),
        })
    }
}
// Avoid a synchronous Windows timing change at AMD AV1 SDR startup.
fn arrival_order(
    timing: (u32, u32, u32),
    vendor: u32,
    broaden: bool,
    codec: crate::config::VideoCodec,
    hdr: bool,
) -> (u32, u32) {
    let offered = preferred_refresh(timing, vendor, broaden);
    if vendor == 0x1002 && codec == crate::config::VideoCodec::Av1 && !hdr {
        (timing.2, offered)
    } else {
        (offered, timing.2)
    }
}
#[test]
fn amd_av1_sdr_prefers_exact_arrival_without_losing_advertised_fallback() {
    use crate::config::VideoCodec::*;
    for hz in [60, 120] {
        let t = (1920, 1080, hz);
        assert_eq!(arrival_order(t, 0x1002, true, Av1, false), (hz, 240));
        assert_eq!(arrival_order(t, 0x1002, true, Av1, true), (240, hz));
        assert_eq!(arrival_order(t, 0x1002, true, Hevc, false), (240, hz));
        assert_eq!(arrival_order(t, 0x8086, true, Av1, false), (240, hz));
        assert_eq!(arrival_order(t, 0x10de, true, Av1, false), (hz, hz));
        assert_eq!(arrival_order(t, 0x1002, false, Av1, false), (hz, hz));
    }
}
fn preferred_refresh(timing: (u32, u32, u32), vendor: u32, broaden: bool) -> u32 {
    if broaden && vendor != 0x10de {
        crate::display_mode::arrival_hz(timing)
    } else {
        timing.2
    }
}

#[test]
fn nvidia_initial_and_recreated_virtual_timings_match() {
    for hz in [30, 60, 120, 240] {
        let timing = (1920, 1080, hz);
        for broaden in [true, false] {
            assert_eq!(preferred_refresh(timing, 0x10de, broaden), hz);
        }
        assert_eq!(preferred_refresh(timing, 0x1002, false), hz);
        assert_eq!(
            preferred_refresh(timing, 0x8086, true),
            crate::display_mode::arrival_hz(timing)
        );
    }
}

fn dimensions(v: Video, _mode: u8) -> (u32, u32, u32) {
    (v.width, v.height, v.fps)
}
// Lifetime budget for this desktop session. A first tile or successful
// key cannot reset the budget if the driver repeatedly stalls on TILE_LAST.
#[cfg(feature = "native-encoders")]
#[derive(Default)]
struct StallBudget {
    avc: u8,
    av1: u8,
    hevc: u8,
}
#[cfg(feature = "native-encoders")]
impl StallBudget {
    fn take(
        &mut self,
        meters: &Meters,
        codec: crate::config::VideoCodec,
        error: &anyhow::Error,
    ) -> Option<u8> {
        if codec == crate::config::VideoCodec::H264 && error.is::<crate::amf::AvcSliceFailure>() {
            return (!meters.amf_avc_full.swap(true, Ordering::AcqRel)).then_some(1);
        }
        if !error.is::<crate::amf::OutputStall>() {
            return None;
        }
        let (attempts, full) = match codec {
            crate::config::VideoCodec::Av1 => (&mut self.av1, &meters.av1_full),
            crate::config::VideoCodec::Hevc => (&mut self.hevc, &meters.amf_hevc_full),
            crate::config::VideoCodec::H264 => (&mut self.avc, &meters.amf_avc_full),
        };
        if *attempts >= 2 {
            return None;
        }
        *attempts += 1;
        if *attempts == 2 {
            full.store(true, Ordering::Release);
        }
        Some(*attempts)
    }
}
#[cfg(all(test, feature = "native-encoders"))]
#[test]
fn stall_budget_keeps_codec_deadlines_independent_of_avc_layout_failures() {
    use crate::config::VideoCodec::*;
    let mut budget = StallBudget::default();
    let meters = Meters::default();
    let timeout = anyhow::Error::new(crate::amf::OutputStall).context("capture");
    assert_eq!(budget.take(&meters, H264, &timeout), Some(1));
    assert!(!meters.amf_avc_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, H264, &timeout), Some(2));
    assert!(meters.amf_avc_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, H264, &timeout), None);
    let meters = Meters::default();
    let mut budget = StallBudget::default();
    let slice = anyhow::anyhow!("bad output").context(crate::amf::AvcSliceFailure);
    assert_eq!(budget.take(&meters, H264, &slice), Some(1));
    assert!(meters.amf_avc_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, H264, &slice), None);

    assert_eq!(budget.take(&meters, Hevc, &timeout), Some(1));
    assert!(!meters.amf_hevc_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, Hevc, &timeout), Some(2));
    assert!(meters.amf_hevc_full.load(Ordering::Acquire));
    assert!(!meters.av1_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, Hevc, &timeout), None);
    assert_eq!(budget.take(&meters, Av1, &anyhow::anyhow!("other")), None);
    assert_eq!(budget.take(&meters, Av1, &timeout), Some(1));
    assert!(!meters.av1_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, Av1, &timeout), Some(2));
    assert!(meters.av1_full.load(Ordering::Acquire));
    assert_eq!(budget.take(&meters, Av1, &timeout), None);
}
// One reopen per outage. A lone successful key or first slice is
// insufficient evidence of sustained progress.
#[derive(Default)]
struct CaptureDeadline {
    remaining: u8,
}
impl CaptureDeadline {
    fn take(&mut self, error: &anyhow::Error) -> bool {
        if self.remaining != 0 || !error.is::<crate::windows::CaptureOutputDeadline>() {
            return false;
        }
        self.remaining = 60;
        true
    }
    fn produced(&mut self) {
        self.remaining = self.remaining.saturating_sub(1);
    }
}
#[test]
fn capture_deadline_rearms_only_after_sustained_output() {
    let mut budget = CaptureDeadline::default();
    assert!(!budget.take(&anyhow::anyhow!("timeout")));
    let stall = anyhow::Error::new(crate::windows::CaptureOutputDeadline);
    assert!(budget.take(&stall));
    for _ in 0..59 {
        budget.produced();
    }
    assert!(!budget.take(&stall));
    budget.produced();
    assert!(budget.take(&stall));
}
pub struct Desktop {
    #[cfg(feature = "native-encoders")]
    stalls: StallBudget,
    capture: Option<Capture>,
    monitor: Option<Monitor>,
    video: Video,
    meters: Arc<Meters>,
    requested: u8,
    epoch: u32,
    recoveries: u8,
    frame_reset_used: bool,
    deadline: CaptureDeadline,
    first_physical: Option<Instant>,
    // Last: retain display power through capture and owned-monitor cleanup.
    _power: crate::display_power::DisplayPower,
}
impl Desktop {
    pub fn open(video: Video, meters: Arc<Meters>) -> Result<Self> {
        let power = crate::display_power::DisplayPower::acquire()?;
        let mode = meters.desired.load(Ordering::Relaxed);
        let mut desktop = Self {
            #[cfg(feature = "native-encoders")]
            stalls: Default::default(),
            capture: None,
            monitor: None,
            video,
            meters,
            requested: 0,
            epoch: 0,
            recoveries: 0,
            frame_reset_used: false,
            deadline: CaptureDeadline::default(),
            first_physical: None,
            _power: power,
        };
        desktop.switch(mode)?;
        Ok(desktop)
    }
    fn switch(&mut self, mode: u8) -> Result<()> {
        self.requested = mode;
        self.first_physical = (mode == 0).then(Instant::now);
        self.meters.active.store(0, Ordering::Relaxed);
        *self.meters.output.lock().unwrap() = None;
        self.capture.take();
        self.monitor.take();
        let physical = if mode == 0 || mode == 3 {
            physical_output(
                self.meters.encoder.as_ref(),
                OutputPolicy::capture(self.requested, self.video.evohevc),
            )?
        } else {
            None
        };
        let effective = if mode == 0 {
            if physical.is_some() {
                0
            } else {
                2
            }
        } else if mode == 3 {
            0
        } else {
            mode
        };
        if mode == 3 {
            ensure!(physical.is_some(), "no connected physical display");
        }
        if effective != 0 {
            self.monitor = Some(Monitor::open(
                self.video,
                effective,
                &self.meters,
                self.meters.encoder.as_ref(),
                true,
            )?);
        }
        log::info!(target:crate::diagnostics::TARGET,"capture_select requested={mode} effective={effective} hdr={}",self.video.hdr);
        let mut effective = effective;
        if let Err(error) = self.reopen() {
            if !(recover_missing_output(mode, self.monitor.is_some(), &error)
                || (self.monitor.is_some() && error.is::<crate::display_mode::ModeUnavailable>()))
            {
                return Err(error);
            }
            log::warn!(target:crate::diagnostics::TARGET,"capture_recovery action=provision_virtual previous_virtual={}",self.monitor.is_some());
            self.monitor.take();
            if effective == 0 {
                effective = 2;
            }
            self.monitor = Some(Monitor::open(
                self.video,
                effective,
                &self.meters,
                self.meters.encoder.as_ref(),
                false,
            )?);
            self.reopen_with_attempts(30)?;
        }
        self.meters.active.store(effective, Ordering::Relaxed);
        Ok(())
    }
    fn auto_virtual(&mut self, reason: &'static str) -> Result<()> {
        self.first_physical = None;
        log::warn!(target:crate::diagnostics::TARGET,"capture_auto action=virtual reason={reason}");
        self.replace_virtual(2)?;
        self.meters.active.store(2, Ordering::Relaxed);
        Ok(())
    }
    fn replace_virtual(&mut self, mode: u8) -> Result<()> {
        // Release only this session's target and cursor mapping. The input
        // endpoints, transport, selected GPU and negotiated format survive.
        self.capture.take();
        *self.meters.output.lock().unwrap() = None;
        self.monitor.take();
        log::info!(target:crate::diagnostics::TARGET,"vdd_mode_recreate requested={:?} hdr={}",dimensions(self.video,mode),self.video.hdr);
        self.monitor = Some(Monitor::open(
            self.video,
            mode,
            &self.meters,
            self.meters.encoder.as_ref(),
            false,
        )?);
        self.reopen_with_attempts(30)
    }
    fn configure_capture(
        &mut self,
        value: crate::control::LiveVideo,
        mode: u8,
        virtual_output: bool,
    ) -> Result<()> {
        self.video = value.video;
        self.meters
            .slice_rows
            .store(value.slice_rows, Ordering::Relaxed);
        if !virtual_output {
            return self.reopen();
        }
        let Some(monitor) = &mut self.monitor else {
            // Previous recreation failed before it could acquire a target.
            return self.replace_virtual(mode);
        };
        monitor.pending_mode = Some(dimensions(value.video, mode));
        match self.reopen() {
            Err(e) if e.is::<crate::display_mode::ModeUnavailable>() => self.replace_virtual(mode),
            result => result,
        }
    }
    fn reopen(&mut self) -> Result<()> {
        self.reopen_with_attempts(20)
    }
    fn reopen_with_attempts(&mut self, attempts: usize) -> Result<()> {
        self.capture.take();
        *self.meters.output.lock().unwrap() = None;
        let mut stage = "topology";
        let mut hdr = crate::display_mode::HdrActivation::for_stream(self.video.hdr);
        let attempts = if self.monitor.is_some() {
            attempts.max(35)
        } else {
            attempts
        };
        let mut polls = 0;
        let mut mode_poll = crate::display_mode::ModePoll::default();
        let capture = retry_capture(
            || {
                polls += 1;
                stage = "resolve_output";
                let name = if let Some(monitor) = &mut self.monitor {
                    monitor.driver.ping()?;
                    let Some(name) = monitor.driver.output(&mut monitor.added)? else {
                        return Ok(None);
                    };
                    if let Some(requested) = monitor.pending_mode {
                        stage = "apply_mode";
                        if !crate::display_mode::apply(&name, requested, &mut mode_poll, || {
                            let (w, h, hz) = requested;
                            log::info!(target:crate::diagnostics::TARGET,"vdd_mode_publish width={w} height={h} hz={hz}");
                            monitor.driver.update(w, h, hz)
                        })? {
                            return Ok(None);
                        }
                    }
                    {
                        stage = "color_target";
                        if !hdr.request(&monitor.added)? {
                            ensure!(polls < attempts, crate::config::EncoderIssue::Capture);
                            return Ok(None);
                        }
                        // Advanced Color can trigger a second display transition.
                        if let Some(mode) = monitor.pending_mode {
                            if !crate::display_mode::confirmed(&name, mode)? {
                                return Ok(None);
                            }
                        }
                    }
                    Some(name)
                } else {
                    physical_output(
                        self.meters.encoder.as_ref(),
                        OutputPolicy::capture(self.requested, self.video.evohevc),
                    )?
                };
                let Some(name) = name else {
                    return Ok(None);
                };
                stage = "open_output";
                match Capture::target(
                    self.video,
                    Some(&name),
                    self.meters.clone(),
                    self.monitor.is_some(),
                ) {
                    Ok(capture) => {
                        if self.monitor.is_some() {
                            log::info!(target:crate::diagnostics::TARGET,"vdd_hdr capture=ready polls={polls} active={} ten_bit={}",self.video.hdr,self.video.is_10bit());
                        }
                        Ok(Some(capture))
                    }
                    Err(error) if error.is::<crate::windows::SdrPending>() => {
                        stage = "sdr_activation";
                        if polls >= attempts {
                            return Err(error.context(crate::config::EncoderIssue::Capture));
                        }
                        Ok(None)
                    }
                    Err(error)
                        if self.monitor.is_some()
                            && self.video.hdr
                            && polls < attempts
                            && error.downcast_ref::<crate::config::EncoderIssue>()
                                == Some(&crate::config::EncoderIssue::HdrDisplay) =>
                    {
                        stage = "hdr_activation";
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            },
            || thread::sleep(Duration::from_millis(100)),
            attempts,
        );
        let capture = capture.inspect_err(|_| {
            log::warn!(target:crate::diagnostics::TARGET,
                "capture_start_failed stage={stage} polls={polls} virtual={}",self.monitor.is_some());
        })?;
        if let Some(monitor) = &mut self.monitor {
            if let Some(actual) = monitor.pending_mode.take() {
                log::info!(target:crate::diagnostics::TARGET,"vdd_mode_confirmed mode={actual:?} hdr={}",self.video.hdr);
            }
        }
        // Reopening may have spent seconds waiting for Winlogon. Start the
        // first desktop deadline only once this physical capture is ready.
        self.first_physical =
            renew_first_frame(self.first_physical, self.monitor.is_some(), Instant::now);
        self.capture = Some(capture);
        self.epoch = self.epoch.wrapping_add(1);
        Ok(())
    }
}
// Only retry a missing output once. Never replace a requested physical
// monitor or reinterpret an encoder or permission error as a topology change.
fn recover_missing_output(mode: u8, owned: bool, error: &anyhow::Error) -> bool {
    (mode == 0 || owned) && error.is::<crate::windows::OutputUnavailable>()
}
#[test]
fn recover_only_missing_auto_or_owned_targets() {
    let missing = crate::windows::OutputUnavailable.into();
    assert!(recover_missing_output(0, false, &missing));
    assert!(recover_missing_output(2, true, &missing));
    assert!(!recover_missing_output(3, false, &missing));
    assert!(!recover_missing_output(
        2,
        true,
        &crate::windows::DesktopUnavailable.into()
    ));
    assert!(!recover_missing_output(
        0,
        false,
        &crate::config::EncoderIssue::HdrDisplay.into()
    ));
}
/// Retry only documented output/topology transitions. Encoder/permission/driver
/// failures retain their original cause instead of becoming a display timeout.
fn retry_capture<T>(
    mut open: impl FnMut() -> Result<Option<T>>,
    mut pause: impl FnMut(),
    attempts: usize,
) -> Result<T> {
    let mut last = anyhow::Error::from(crate::windows::OutputUnavailable);
    for index in 0..attempts {
        match open() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(error) if crate::windows::topology_transition(&error) => last = error,
            Err(error) => return Err(error),
        }
        if index + 1 < attempts {
            pause();
        }
    }
    Err(last)
}
/// A failed/unknown topology query is not evidence that the host is headless.
fn physical_technology(
    value: windows::Win32::Devices::Display::DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY,
) -> Option<bool> {
    use windows::Win32::Devices::Display::*;
    match value {
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL => Some(false),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDTVDONGLE
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL => Some(true),
        _ => None,
    }
}
fn fallback_due(
    first: &mut Option<Instant>,
    mode: u8,
    result: &Result<Option<Vec<u8>>>,
    capture: &crate::media::CaptureProgress,
) -> bool {
    let Some(start) = *first else { return false };
    let progress = capture.snapshot();
    if progress.stage == crate::control::CaptureStage::Captured
        || result.as_ref().is_ok_and(Option::is_some)
    {
        *first = None;
        return false;
    }
    mode == 0 && matches!(result, Ok(None)) && stalled_physical(progress, start.elapsed())
}
fn renew_first_frame(
    waiting: Option<Instant>,
    owned: bool,
    now: impl FnOnce() -> Instant,
) -> Option<Instant> {
    (waiting.is_some() && !owned).then(now)
}
// Only before the first desktop sample. An idle desktop after capture is valid.
fn stalled_physical(progress: crate::control::CaptureHealth, elapsed: Duration) -> bool {
    progress.stage == crate::control::CaptureStage::WaitingDesktop
        && progress.timeouts >= 3
        && elapsed >= Duration::from_secs(2)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputPolicy {
    Guard,
    Physical,
    Auto { nvenc: bool },
}
impl OutputPolicy {
    fn capture(requested: u8, evohevc: bool) -> Self {
        if requested == 0 {
            Self::Auto { nvenc: evohevc }
        } else {
            Self::Physical
        }
    }
    fn eligible(self, available: bool, luid: u64, selected: Option<u64>, nvidia: &[u64]) -> bool {
        available
            && selected.is_none_or(|id| id == luid)
            && (self != Self::Auto { nvenc: true } || nvidia.contains(&luid))
    }
    fn missing(self, other_physical: bool, unknown: bool) -> Result<Option<String>> {
        ensure!(!unknown, "physical display availability is unknown");
        ensure!(!other_physical || matches!(self,Self::Auto{..}), "physical displays belong to another GPU; select a virtual display to use this encoder without an application cross-adapter copy");
        if other_physical {
            log::info!(target:crate::diagnostics::TARGET,"capture_auto reason=no_compatible_physical action=virtual");
        }
        Ok(None)
    }
}
fn adapter_filter(
    preferred: Option<&crate::connection_settings::GpuPreference>,
    policy: OutputPolicy,
    enumerate: impl FnOnce() -> Result<Vec<crate::connection_settings::GpuPreference>>,
) -> Result<(Option<u64>, Vec<u64>)> {
    let mut nvidia = Vec::new();
    let identities: Vec<_> =
        if preferred.is_some() || policy == (OutputPolicy::Auto { nvenc: true }) {
            enumerate()?
        } else {
            Vec::new()
        };
    if policy == (OutputPolicy::Auto { nvenc: true }) {
        nvidia.extend(
            identities
                .iter()
                .filter(|g| g.vendor_id == 0x10de)
                .map(|g| g.luid),
        );
        ensure!(
            !nvidia.is_empty(),
            crate::config::EncoderIssue::Unsupported(crate::config::VideoCodec::Hevc)
        );
    }
    let selected = if let Some(preferred) = preferred {
        Some(
            identities[preferred.match_index(&identities).ok_or_else(|| {
                anyhow::anyhow!("selected capture GPU is unavailable or ambiguous")
            })?]
            .luid,
        )
    } else {
        None
    };
    Ok((selected, nvidia))
}
fn choose_physical(
    paths: &[windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO],
    policy: OutputPolicy,
    selected: Option<u64>,
    nvidia: &[u64],
    resolve: impl FnOnce(&windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO) -> Result<String>,
) -> Result<Option<String>> {
    let mut unknown = false;
    let mut other_physical = false;
    for path in paths {
        let technology = path.targetInfo.outputTechnology;
        match physical_technology(technology) {
            Some(false) => continue,
            None => {
                unknown = true;
                continue;
            }
            Some(true) => {}
        }
        let luid = (u64::from(path.sourceInfo.adapterId.HighPart as u32) << 32)
            | u64::from(path.sourceInfo.adapterId.LowPart);
        if !policy.eligible(
            path.targetInfo.targetAvailable.as_bool(),
            luid,
            selected,
            nvidia,
        ) {
            other_physical |= path.targetInfo.targetAvailable.as_bool();
            continue;
        }
        if policy == OutputPolicy::Guard && !crate::vdd::exclusive_source(paths, path) {
            continue;
        }
        return resolve(path).map(Some);
    }
    policy.missing(other_physical, unknown)
}
fn physical_output(
    preferred: Option<&crate::connection_settings::GpuPreference>,
    policy: OutputPolicy,
) -> Result<Option<String>> {
    let (selected, nvidia) = adapter_filter(preferred, policy, || {
        Ok(crate::gpu_windows::enumerate()?
            .into_iter()
            .map(|a| a.preference)
            .collect())
    })?;
    use windows::Win32::{Devices::Display::*, Foundation::ERROR_INSUFFICIENT_BUFFER};
    unsafe {
        for _ in 0..3 {
            let (mut path_count, mut mode_count) = (0, 0);
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
                .ok()?;
            ensure!(
                path_count <= 1024 && mode_count <= 4096,
                "display topology exceeds bounds"
            );
            if path_count == 0 {
                return Ok(None);
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            let status = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            if status == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            status.ok()?;
            return choose_physical(
                &paths[..path_count as usize],
                policy,
                selected,
                &nvidia,
                |path| {
                    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
                    name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                        size: std::mem::size_of_val(&name) as u32,
                        adapterId: path.sourceInfo.adapterId,
                        id: path.sourceInfo.id,
                    };
                    ensure!(
                        DisplayConfigGetDeviceInfo(&mut name.header) == 0,
                        "cannot resolve physical display name"
                    );
                    Ok(String::from_utf16_lossy(&name.viewGdiDeviceName)
                        .trim_end_matches('\0')
                        .into())
                },
            );
        }
    }
    anyhow::bail!("display topology changed repeatedly")
}
impl Desktop {
    fn output_result(&mut self, result: Result<Option<Vec<u8>>>) -> Result<Option<Vec<u8>>> {
        #[cfg(feature = "native-encoders")]
        if let Err(error) = &result {
            if let Some(attempt) = self.stalls.take(&self.meters, self.video.codec, error) {
                log::warn!(target:crate::diagnostics::TARGET,"amf_recovery=started reason=output_failure attempt={attempt} codec={:?}",self.video.codec);
                // Reopen on the owning worker. Keep the display, transport and
                // input session alive. The epoch boundary forces a new key.
                self.reopen()?;
                log::info!(target:crate::diagnostics::TARGET,"amf_recovery=completed attempt={attempt}");
                return Ok(None);
            }
        }
        result
    }
}
impl Source for Desktop {
    fn drain_picture(&mut self) -> Result<Option<Vec<u8>>> {
        let result = self.capture.as_mut().unwrap().drain_picture();
        self.output_result(result)
    }
    fn epoch(&self) -> u32 {
        self.epoch
    }
    fn timestamp_us(&self) -> Option<u64> {
        self.capture.as_ref().and_then(Source::timestamp_us)
    }
    fn slice_rows(&self) -> u32 {
        self.capture.as_ref().map_or(0, Source::slice_rows)
    }
    fn configure(&mut self, next: crate::control::LiveVideo) -> Result<()> {
        next.validate()?;
        let previous = crate::control::LiveVideo {
            video: self.video,
            slice_rows: self.meters.slice_rows.load(Ordering::Relaxed),
        };
        if (
            previous.video.width,
            previous.video.height,
            previous.video.fps,
            previous.slice_rows,
        ) == (
            next.video.width,
            next.video.height,
            next.video.fps,
            next.slice_rows,
        ) {
            return self.set_bitrate(next.video.bitrate);
        }
        self.capture.take();
        let mode = self.meters.active.load(Ordering::Relaxed);
        let virtual_output = self.monitor.is_some();
        if let Err(error) = self.configure_capture(next, mode, virtual_output) {
            log::warn!(target:crate::diagnostics::TARGET,"video_mode_rollback requested={:?} previous={:?}",dimensions(next.video,mode),dimensions(previous.video,mode));
            if self
                .configure_capture(previous, mode, virtual_output)
                .is_err()
            {
                return Err(crate::media::ReconfigurationLost.into());
            }
            return Err(error);
        }
        Ok(())
    }
    fn poll(&mut self) -> Result<Option<Vec<u8>>> {
        let desired = self.meters.desired.load(Ordering::Relaxed);
        if desired != self.requested {
            let previous = self.requested;
            if self.switch(desired).is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"vdd_switch=failed");
                self.switch(previous)?;
                self.requested = desired;
            }
            return Ok(None);
        }
        if let Some(m) = &mut self.monitor {
            if m.last_ping.elapsed() >= Duration::from_secs(1) {
                let interval = m.last_ping.elapsed();
                if interval >= Duration::from_millis(1500) {
                    log::warn!(target:crate::diagnostics::TARGET,"vdd_state=heartbeat_late interval_us={}",interval.as_micros());
                }
                m.driver.ping()?;
                m.last_ping = Instant::now();
            }
        }
        let result = self.capture.as_mut().unwrap().poll();
        if fallback_due(
            &mut self.first_physical,
            self.requested,
            &result,
            &self.meters.capture_progress,
        ) {
            self.auto_virtual("first_frame_timeout")?;
            return Ok(None);
        }
        match result {
            // The outer capture loop exhausted its output deadline. Normal
            // static-desktop timeouts return Ok(None) and never reach here.
            Err(error) if self.deadline.take(&error) => {
                log::warn!(target:crate::diagnostics::TARGET,"capture_recovery=started reason=output_deadline");
                self.reopen()?;
                log::info!(target:crate::diagnostics::TARGET,"capture_recovery=completed reason=output_deadline");
                Ok(None)
            }
            Err(error) if take_frame_reset(&error, &mut self.frame_reset_used) => {
                log::warn!(target:crate::diagnostics::TARGET,"capture_recovery=started reason=dxgi_frame_state");
                self.reopen()?;
                log::info!(target:crate::diagnostics::TARGET,"capture_recovery=completed reason=dxgi_frame_state");
                Ok(None)
            }
            Err(error) if crate::windows::topology_transition(&error) => {
                ensure!(
                    self.recoveries < 3,
                    "desktop capture repeatedly lost before producing video"
                );
                self.recoveries += 1;
                log::info!(target:crate::diagnostics::TARGET,"capture_recovery=started reason=desktop_unavailable attempt={}",self.recoveries);
                // Keep DTLS, input and the owned VDD through Winlogon handover.
                if let Err(e) = self.reopen_with_attempts(50) {
                    if self.requested == 0
                        && self.monitor.is_none()
                        && e.is::<crate::windows::OutputUnavailable>()
                    {
                        self.auto_virtual("physical_lost")?;
                    } else {
                        return Err(e);
                    }
                }
                log::info!(target:crate::diagnostics::TARGET,"capture_recovery=completed");
                Ok(None)
            }
            result => {
                if matches!(&result, Ok(Some(_))) {
                    self.recoveries = 0;
                    self.deadline.produced();
                }
                self.output_result(result)
            }
        }
    }
    fn request_keyframe(&self) -> Result<()> {
        self.capture.as_ref().unwrap().request_keyframe()
    }
    fn set_bitrate(&mut self, rate: u32) -> Result<()> {
        self.capture.as_mut().unwrap().set_bitrate(rate)?;
        self.video.bitrate = rate;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automatic_display_requires_a_connected_compatible_target() {
        let auto = OutputPolicy::capture(0, false);
        let nv = OutputPolicy::capture(0, true);
        let strict = OutputPolicy::capture(3, true);
        assert!(auto.eligible(true, 1, None, &[]));
        assert!(!auto.eligible(false, 1, None, &[]));
        assert!(!auto.eligible(true, 1, Some(2), &[]));
        assert!(!nv.eligible(true, 1, None, &[2]));
        assert!(nv.eligible(true, 2, None, &[2]));
        assert!(!nv.eligible(true, 2, Some(3), &[2, 3]));
        assert!(auto.missing(true, false).unwrap().is_none());
        assert!(strict.missing(true, false).is_err());
        assert!(auto.missing(false, true).is_err());
        assert!(nv.missing(true, true).is_err());
        assert!(strict.missing(false, false).unwrap().is_none());
    }
    #[test]
    fn evohevc_virtual_gpu_respects_explicit_adapter() {
        let gpu = |vendor_id, luid| crate::connection_settings::GpuPreference {
            name: "gpu".into(),
            vendor_id,
            luid,
            revision: 0,
            device_id: 1,
            subsystem_id: 0,
        };
        let gpus = [gpu(0x1002, 1), gpu(0x10de, 2), gpu(0x10de, 3)];
        let auto = OutputPolicy::capture(0, true);
        assert_eq!(
            adapter_filter(None, auto, || Ok(gpus.to_vec())).unwrap(),
            (None, vec![2, 3])
        );
        assert_eq!(
            adapter_filter(Some(&gpus[1]), auto, || Ok(gpus.to_vec())).unwrap(),
            (Some(2), vec![2, 3])
        );
        assert!(adapter_filter(None, auto, || Ok(gpus[..1].to_vec())).is_err());
        // A changed LUID still resolves to a unique matching adapter.
        assert_eq!(
            adapter_filter(Some(&gpus[2]), auto, || Ok(gpus[..2].to_vec())).unwrap(),
            (Some(2), vec![2])
        );
        let absent = gpu(0x8086, 4);
        assert!(adapter_filter(Some(&absent), auto, || Ok(gpus.to_vec())).is_err());
        let ambiguous = gpu(0x10de, 4);
        assert!(adapter_filter(Some(&ambiguous), auto, || Ok(gpus.to_vec())).is_err());
        assert_eq!(
            adapter_filter(None, OutputPolicy::Guard, || panic!()).unwrap(),
            (None, vec![])
        );
        assert_eq!(render_index(&gpus, None, false).unwrap(), 0);
        assert_eq!(render_index(&gpus, None, true).unwrap(), 1);
        assert_eq!(render_index(&gpus, Some(&gpus[2]), true).unwrap(), 2);
        assert!(render_index(&gpus[..1], None, true).is_err());
        assert!(render_index(&gpus, Some(&gpus[0]), true).is_err());
        assert!(render_index(&gpus[..1], Some(&gpus[2]), true).is_err());
    }
    #[test]
    fn topology_selection_skips_disconnected_and_mirrored_paths() {
        use windows::Win32::Devices::Display::*;
        let path = |luid, available: bool| {
            let mut p = DISPLAYCONFIG_PATH_INFO::default();
            p.targetInfo.targetAvailable = available.into();
            p.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL;
            p.sourceInfo.adapterId.LowPart = luid;
            p
        };
        let dp = path(1, false);
        let amd = path(1, true);
        let nv = path(2, true);
        let physical = OutputPolicy::Physical;
        let auto = OutputPolicy::capture(0, true);
        assert!(choose_physical(&[dp], physical, Some(1), &[], |_| panic!())
            .unwrap()
            .is_none());
        assert!(choose_physical(&[dp, amd], physical, Some(2), &[], |_| panic!()).is_err());
        assert!(choose_physical(&[dp, amd], auto, None, &[2], |_| panic!())
            .unwrap()
            .is_none());
        let target = choose_physical(&[dp, amd, nv], auto, None, &[2], |p| {
            Ok(p.sourceInfo.adapterId.LowPart.to_string())
        })
        .unwrap();
        assert_eq!(target.as_deref(), Some("2"));
        assert!(
            choose_physical(&[amd, amd], OutputPolicy::Guard, None, &[], |_| panic!())
                .unwrap()
                .is_none()
        );
        assert!(choose_physical(&[nv], auto, None, &[2], |_| anyhow::bail!(
            "resolution failed"
        ))
        .is_err());
        let mut virtual_path = nv;
        virtual_path.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
        assert!(
            choose_physical(&[virtual_path], auto, None, &[2], |_| panic!())
                .unwrap()
                .is_none()
        );
        virtual_path.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER;
        assert!(choose_physical(&[virtual_path], auto, None, &[2], |_| panic!()).is_err());
    }
    #[test]
    fn first_frame_fallback_is_disarmed_after_capture() {
        let capture = crate::media::CaptureProgress::default();
        capture.waiting();
        let start = Instant::now() - Duration::from_secs(3);
        let mut first = Some(start);
        for _ in 0..3 {
            capture.timeout();
        }
        assert!(!fallback_due(&mut first, 3, &Ok(None), &capture));
        assert!(!fallback_due(
            &mut first,
            0,
            &Err(anyhow::anyhow!("capture error")),
            &capture
        ));
        assert!(fallback_due(&mut first, 0, &Ok(None), &capture));
        assert!(!fallback_due(&mut first, 0, &Ok(Some(vec![1])), &capture));
        assert!(first.is_none());
        assert!(!fallback_due(&mut first, 0, &Ok(None), &capture));
        capture.captured();
        first = Some(start);
        assert!(!fallback_due(&mut first, 0, &Ok(None), &capture));
        assert!(first.is_none());
    }
    #[test]
    fn startup_timeout_needs_repeated_desktop_waits() {
        use crate::control::{CaptureHealth, CaptureStage::*};
        let check = |stage, timeouts, ms| {
            stalled_physical(CaptureHealth { stage, timeouts }, Duration::from_millis(ms))
        };
        let before = Instant::now();
        let ready = before + Duration::from_secs(5);
        assert_eq!(
            renew_first_frame(Some(before), false, || ready),
            Some(ready)
        );
        assert_eq!(renew_first_frame(Some(before), true, || panic!()), None);
        assert_eq!(renew_first_frame(None, false, || panic!()), None);
        assert!(!check(Preparing, 5, 3000));
        assert!(!check(WaitingDesktop, 2, 3000));
        assert!(!check(WaitingDesktop, 5, 1999));
        assert!(check(WaitingDesktop, 3, 2000));
        assert!(!check(Captured, 400, 30000));
    }
    #[test]
    fn capture_arrival_wakes_once_without_waiting_for_client_video_coordinates() {
        let mut guard = PointerGuard::default();
        let mut state = State {
            input: ABSOLUTE,
            ..Default::default()
        };
        let first = Some([0, 0, 1920, 1080]);
        assert!(!guard.filter(None, &mut state));
        assert!(guard.filter(first, &mut state));
        assert_eq!((state.x, state.y), (0, 0));
        assert!(!guard.filter(first, &mut state));
        assert!(!guard.filter(None, &mut state));
        assert!(guard.filter(first, &mut state));
        assert!(guard.filter(Some([-1920, 0, 0, 1080]), &mut state));
        assert!(!guard.filter(Some([-1920, 0, 0, 1080]), &mut state));
    }
    #[test]
    fn capture_retries_only_transient_topology_and_preserves_encoder_failures() {
        use windows::{
            core::Error,
            Win32::{Foundation::E_UNEXPECTED, Graphics::Dxgi::*},
        };
        let mut calls = 0;
        let mut pauses = 0;
        let value = retry_capture(
            || {
                calls += 1;
                match calls {
                    1 => Ok(None),
                    2 => Err(crate::windows::OutputUnavailable.into()),
                    3 => Err(Error::from_hresult(DXGI_ERROR_ACCESS_LOST).into()),
                    _ => Ok(Some(42)),
                }
            },
            || pauses += 1,
            5,
        )
        .unwrap();
        assert_eq!((value, calls, pauses), (42, 4, 3));
        calls = 0;
        let error = retry_capture::<()>(
            || {
                calls += 1;
                Err(anyhow::Error::from(Error::from_hresult(E_UNEXPECTED))
                    .context("encoder activation"))
            },
            || panic!("a fatal encoder error must not be retried"),
            20,
        )
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.downcast_ref::<Error>().unwrap().code(), E_UNEXPECTED);
        assert!(format!("{error:#}").contains("encoder activation"));
        pauses = 0;
        assert!(retry_capture::<()>(|| Ok(None), || pauses += 1, 3)
            .unwrap_err()
            .is::<crate::windows::OutputUnavailable>());
        assert_eq!(pauses, 2);
        let denied = || {
            anyhow::Error::from(Error::from_hresult(
                windows::Win32::Foundation::E_ACCESSDENIED,
            ))
        };
        assert!(
            !crate::windows::topology_transition(&denied()),
            "encoder access denied is fatal"
        );
        assert!(!crate::windows::topology_transition(
            &Error::from_hresult(DXGI_ERROR_UNSUPPORTED).into()
        ));
        assert!(crate::windows::topology_transition(
            &anyhow::Error::from(Error::from_hresult(DXGI_ERROR_UNSUPPORTED))
                .context(crate::windows::DesktopUnavailable)
        ));
        let mut transitioning = 0;
        let captured = retry_capture(
            || {
                transitioning += 1;
                if transitioning < 3 {
                    Err(denied().context(crate::windows::DesktopUnavailable))
                } else {
                    Ok(Some(7))
                }
            },
            || (),
            3,
        )
        .unwrap();
        assert_eq!((captured, transitioning), (7, 3));
        let exhausted = retry_capture::<()>(
            || Err(denied().context(crate::windows::DesktopUnavailable)),
            || (),
            2,
        )
        .unwrap_err();
        assert_eq!(
            exhausted.downcast_ref::<Error>().unwrap().code(),
            windows::Win32::Foundation::E_ACCESSDENIED
        );
        for code in [
            DXGI_ERROR_NOT_FOUND,
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
            DXGI_ERROR_SESSION_DISCONNECTED,
        ] {
            assert!(crate::windows::topology_transition(
                &Error::from_hresult(code).into()
            ));
        }
        assert!(
            retry_capture::<()>(|| panic!("zero attempts"), || panic!("zero pauses"), 0).is_err()
        );
    }
    #[test]
    fn physical_connector_evidence_never_turns_unknown_indirect_outputs_into_headless() {
        use windows::Win32::Devices::Display::*;
        for value in [
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL,
        ] {
            assert_eq!(physical_technology(value), Some(true));
        }
        assert_eq!(
            physical_technology(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL),
            Some(false)
        );
        for value in [
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
            DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY(999),
        ] {
            assert_eq!(physical_technology(value), None);
        }
    }
    #[test]
    fn input_desktop_metrics_restore_the_callers_dpi_context() {
        unsafe {
            use windows::Win32::UI::HiDpi::GetThreadDpiAwarenessContext;
            let before = GetThreadDpiAwarenessContext();
            assert!(in_physical_coordinates::<()>(|| anyhow::bail!("injection failed")).is_err());
            assert_eq!(GetThreadDpiAwarenessContext(), before);
            let bounds = virtual_desktop();
            assert_eq!(GetThreadDpiAwarenessContext(), before);
            if let Ok(rect) = bounds {
                assert!(rect[0] < rect[2] && rect[1] < rect[3]);
            }
        }
    }
    #[test]
    fn absolute_cells_preserve_physical_pixels_on_offset_and_scaled_desktops() {
        for rect in [
            [0, 0, 1920, 1080],
            [-1920, -200, 2560, 1440],
            [100, 200, 101, 201],
        ] {
            for point in [
                (rect[0], rect[1]),
                (rect[2] - 1, rect[3] - 1),
                ((rect[0] + rect[2]) / 2, (rect[1] + rect[3]) / 2),
            ] {
                let (x, y) = absolute_coordinates(rect, point).unwrap();
                let pixel = |n: u16, start: i32, end: i32| {
                    i64::from(start) + (i64::from(n) * (i64::from(end) - i64::from(start))) / 65536
                };
                assert_eq!(
                    (pixel(x, rect[0], rect[2]), pixel(y, rect[1], rect[3])),
                    (i64::from(point.0), i64::from(point.1))
                );
            }
        }
        for (rect, point) in [
            ([0; 4], (0, 0)),
            ([0, 0, 10, 10], (-1, 5)),
            ([0, 0, 10, 10], (10, 5)),
            ([0, 0, 10, 10], (5, 10)),
            ([0, 0, 10, 10], (5, -1)),
        ] {
            assert!(absolute_coordinates(rect, point).is_none());
        }
    }
    #[test]
    fn absolute_position_respects_capture_origin_and_both_edges() {
        let r = [-1920, 200, 0, 1280];
        assert_eq!(physical(r, 1, 1), Some((-1920, 200)));
        assert_eq!(physical(r, 32768, 32768), Some((-960, 740)));
        assert_eq!(physical(r, 65535, 65535), Some((-1, 1279)));
        assert_eq!(physical(r, 0, 100), None);
        assert_eq!(physical([0; 4], 1, 1), None);
    }
    #[test]
    fn switching_outputs_requires_release_before_a_new_drag() {
        let mut guard = PointerGuard::default();
        let mut filter = |output, buttons| {
            let mut s = State {
                input: ABSOLUTE,
                x: 1,
                y: 2,
                buttons,
                ..Default::default()
            };
            guard.filter(output, &mut s);
            (s.x, s.buttons)
        };
        let a = Some([0, 0, 800, 600]);
        let b = Some([800, 0, 1600, 600]);
        assert_eq!(filter(a, 1), (1, 1));
        assert_eq!(filter(None, 1), (0, 0));
        assert_eq!(filter(b, 1), (0, 0));
        assert_eq!(filter(b, 0), (1, 0));
        assert_eq!(filter(b, 1), (1, 1));
        assert_eq!(filter(a, 1), (0, 0));
    }
    #[test]
    fn bounded_display_profiles_and_physical_keys() {
        assert_eq!(dimensions(Video::default(), 2), (1920, 1080, 60));
        assert!(Seat::open(State::default()).is_err());
    }

    #[derive(Clone, Default)]
    struct Fake(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
    impl Keyboard for Fake {
        fn key(&mut self, key: usize, down: bool) -> Result<()> {
            self.0.borrow_mut().push(format!("{key:?} {down}"));
            Ok(())
        }
    }
    impl Mouse for Fake {
        fn move_physical(&mut self, x: i32, y: i32) -> Result<()> {
            self.0.borrow_mut().push(format!("pixel {x} {y}"));
            Ok(())
        }
        fn move_abs(&mut self, x: u16, y: u16) -> Result<()> {
            self.0.borrow_mut().push(format!("absolute {x} {y}"));
            Ok(())
        }
        fn move_rel(&mut self, x: i32, y: i32) -> Result<()> {
            self.0.borrow_mut().push(format!("move {x} {y}"));
            Ok(())
        }
        fn button(&mut self, b: MouseButton, down: bool) -> Result<()> {
            self.0.borrow_mut().push(format!("{b:?} {down}"));
            Ok(())
        }
        fn wheel(&mut self, y: i32) -> Result<()> {
            self.0.borrow_mut().push(format!("wheel {y}"));
            Ok(())
        }
    }

    #[test]
    fn drag_across_virtual_monitors_uses_signed_output_pixels() {
        let f = Fake::default();
        let mut seat = Seat {
            guard: Default::default(),
            transition: Default::default(),
            desktop: None,
            keyboard: Box::new(f.clone()),
            mouse: Box::new(f.clone()),
            previous: Default::default(),
        };
        let meters = Meters::default();
        *meters.output.lock().unwrap() = Some([0, 0, 1920, 1080]);
        let second = Arc::new(Meters::default());
        *second.output.lock().unwrap() = Some([-1280, -120, 0, 600]);
        meters.companions.lock().unwrap().push(second.clone());
        let mut s = State {
            display: 4,
            input: ABSOLUTE,
            x: crate::control::desktop_x(1, 0, 2),
            y: 1,
            buttons: 1,
            ..Default::default()
        };
        seat.sync(s, &meters).unwrap();
        s.x = crate::control::desktop_x(1, 1, 2);
        seat.sync(s, &meters).unwrap();
        assert_eq!(meters.pointer_output.load(Ordering::Acquire), 1);
        s.x = u16::MAX;
        s.y = u16::MAX;
        s.buttons = 0;
        seat.sync(s, &meters).unwrap();
        assert_eq!(
            *f.0.borrow(),
            [
                "move 0 0",
                "pixel 0 0",
                "Left true",
                "pixel -1280 -120",
                "pixel -1 599",
                "Left false"
            ]
        );
        f.0.borrow_mut().clear();
        s.display = 5;
        s.buttons = 1;
        s.wheel = 4;
        seat.sync(s, &meters).unwrap();
        let third = Arc::new(Meters::default());
        meters.companions.lock().unwrap().push(third.clone());
        seat.sync(s, &meters).unwrap();
        assert!(f.0.borrow().is_empty());
        *third.output.lock().unwrap() = Some([1920, 80, 3840, 1160]);
        seat.sync(s, &meters).unwrap();
        s.buttons = 0;
        seat.sync(s, &meters).unwrap();
        assert_eq!(*f.0.borrow(), ["move 0 0", "pixel 3839 1159"]);
    }
    #[test]
    fn simulated_devices_release_every_held_key_and_button() {
        let initial = Fake::default();
        for mode in [0, crate::control::RELATIVE] {
            activate_mouse(mode, &mut initial.clone()).unwrap();
        }
        assert!(initial.0.borrow().is_empty());
        activate_mouse(ABSOLUTE, &mut initial.clone()).unwrap();
        assert_eq!(*initial.0.borrow(), ["move 0 0"]);
        let activity = Fake::default();
        let mut mouse = activity.clone();
        absolute_motion(&mut mouse, (-30, 42), [-40, 0, 60, 100]).unwrap();
        assert_eq!(*activity.0.borrow(), ["absolute 6881 27852"]);
        assert!(absolute_motion(&mut mouse, (60, 42), [-40, 0, 60, 100]).is_err());
        assert_eq!(
            *activity.0.borrow(),
            ["absolute 6881 27852"],
            "invalid bounds must not inject motion"
        );
        let f = Fake::default();
        let mut seat = Seat {
            guard: Default::default(),
            transition: Default::default(),
            desktop: None, // Isolated input adapter fixture, no real desktop access.
            keyboard: Box::new(f.clone()),
            mouse: Box::new(f.clone()),
            previous: Default::default(),
        };
        let mut state = State {
            x: u16::MAX,
            y: 4,
            buttons: 1,
            wheel: 53,
            ..Default::default()
        };
        state.key(30, true);
        seat.sync(state, &Meters::default()).unwrap();
        seat.sync(state, &Meters::default()).unwrap();
        drop(seat);
        assert_eq!(
            *f.0.borrow(),
            [
                "30 true",
                "move -1 4",
                "Left true",
                "wheel 32",
                "30 false",
                "Left false"
            ]
        );
        let g = Fake::default();
        let mut switching = Seat {
            guard: Default::default(),
            transition: Default::default(),
            desktop: None, // Isolated input adapter fixture, no real desktop access.
            keyboard: Box::new(g.clone()),
            mouse: Box::new(g.clone()),
            previous: State {
                input: ABSOLUTE,
                buttons: 1,
                ..Default::default()
            },
        };
        let absolute = State {
            x: 1,
            y: 1,
            wheel: 53,
            ..switching.previous
        };
        switching.sync(absolute, &Meters::default()).unwrap();
        assert_eq!(switching.previous.buttons, 0);
        assert_eq!(switching.previous.wheel, 53);
        let ready = Meters::default();
        *ready.output.lock().unwrap() = Some([0, 0, 800, 600]);
        switching
            .sync(
                State {
                    wheel: 55,
                    ..absolute
                },
                &ready,
            )
            .unwrap();
        switching
            .sync(
                State {
                    buttons: 0,
                    x: 0,
                    y: 0,
                    wheel: 55,
                    ..absolute
                },
                &ready,
            )
            .unwrap();
        assert_eq!(switching.previous.wheel, 55);
        assert_eq!(*g.0.borrow(), ["Left false", "move 0 0"]);
        // Cursor visibility changes keep the same native seat and held controls.
        let native = Fake::default();
        let mut held = State {
            input: ABSOLUTE,
            buttons: 1,
            x: 1,
            y: 1,
            ..Default::default()
        };
        held.key(30, true);
        let mut native_seat = Seat {
            guard: Default::default(),
            transition: Default::default(),
            desktop: None,
            keyboard: Box::new(native.clone()),
            mouse: Box::new(native.clone()),
            previous: held,
        };
        let mut relative = State {
            input: crate::control::RELATIVE,
            x: 65535,
            y: 100,
            ..held
        };
        native_seat.sync(relative, &ready).unwrap();
        assert!(
            native.0.borrow().is_empty(),
            "no key/button release and no baseline jump"
        );
        relative.x = 1;
        relative.y = 99;
        native_seat.sync(relative, &ready).unwrap();
        assert_eq!(*native.0.borrow(), ["move 2 -1"]);
        native_seat.sync(held, &ready).unwrap();
        let events = native.0.borrow();
        assert!(events.iter().any(|e| e.starts_with("absolute ")));
        assert!(!events
            .iter()
            .any(|e| e.contains("false") || e.contains("true")));
        drop(events);
        drop(native_seat);
        assert_eq!(
            &native.0.borrow()[native.0.borrow().len() - 2..],
            ["30 false", "Left false"]
        );
        let idle = InputWorker::spawn(Default::default());
        idle.send(State::default());
        drop(idle);
    }

    #[test]
    fn backlog_converges_on_latest_state_and_disable_preempts_work() {
        let queue = Pending::new();
        for x in 0..=64 {
            queue.send(State {
                input: 1,
                x,
                ..Default::default()
            });
        }
        assert_eq!(queue.next(Duration::ZERO).unwrap().0.x, 64);
        assert_eq!(queue.next(Duration::ZERO), Some((State::default(), true)));
        queue.send(State {
            input: crate::control::RELATIVE,
            buttons: 1,
            ..Default::default()
        });
        queue.send(State::default());
        assert_eq!(queue.next(Duration::ZERO), Some((State::default(), false)));
        queue.send(State {
            input: 1,
            ..Default::default()
        });
        queue.close();
        queue.send(State::default());
        assert_eq!(queue.next(Duration::ZERO), None);
    }
}
