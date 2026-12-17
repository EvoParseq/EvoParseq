//! Alluno user-mode APIs. Only open devices selected by an authorized session.
use crate::{
    config::Video,
    control::{State, ABSOLUTE},
    media::{Meters, Source},
    windows::Capture,
};
use alluno_input_core::{Host, Key, Keyboard, Mouse, MouseButton};
use alluno_input_windows::{scan, Input};
use alluno_vdd::{AddResult, AllunoVdd};
use anyhow::{ensure, Result};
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

// Map a physical pixel to the centre of its SendInput virtual-desktop cell.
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
fn virtual_desktop() -> Result<[i32; 4]> {
    use windows::Win32::UI::{HiDpi::*, WindowsAndMessaging::*};
    unsafe {
        let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        ensure!(
            !previous.0.is_null(),
            "cannot obtain physical input desktop bounds"
        );
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let restored = SetThreadDpiAwarenessContext(previous);
        ensure!(!restored.0.is_null(), "cannot restore input DPI context");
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
    }
}
fn absolute_motion(mouse: &mut dyn Mouse, point: (i32, i32), desktop: [i32; 4]) -> Result<()> {
    let (x, y) = absolute_coordinates(desktop, point)
        .ok_or_else(|| anyhow::anyhow!("absolute pointer is outside the current input desktop"))?;
    mouse.move_abs(x, y)?;
    Ok(())
}
/// Input-enabled absolute sessions must publish mouse activity before the first
/// decoded frame supplies client pointer coordinates. Never activate HID/off.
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
        let desktop = if matches!(state.input, ABSOLUTE | crate::control::RELATIVE) {
            crate::desktop_access::Binding::input()?
        } else {
            crate::desktop_access::Binding::attach()?
        };
        let host = Input::open(Default::default())?;
        let (keyboard, mouse) = match state.input {
            ABSOLUTE | crate::control::RELATIVE => (host.user_keyboard()?, host.user_mouse()?),
            2 => (host.bus_keyboard()?, host.bus_mouse()?),
            _ => anyhow::bail!("unknown input mode"),
        };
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
            for &key in Key::ALL {
                if let Some((code, extended)) = scan::of(key) {
                    if self
                        .previous
                        .pressed(usize::from(code) + 128 * usize::from(extended))
                    {
                        let _ = self.keyboard.key(key, false);
                    }
                }
            }
            for (i, &button) in MouseButton::ALL[..3].iter().enumerate() {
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
            for &key in Key::ALL {
                let Some((code, extended)) = scan::of(key) else {
                    continue;
                };
                let index = usize::from(code) + 128 * usize::from(extended);
                let down = state.pressed(index);
                if down != self.previous.pressed(index) {
                    self.keyboard.key(key, down)?;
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
            if self.guard.filter(output, &mut state) {
                // The VDD and capture bounds exist now; client video dimensions
                // are not required to deliver this initial mouse activity.
                activate_mouse(state.input, &mut *self.mouse)?;
            }
            // Consume cumulative wheel updates without injecting them while
            // the pointer has no valid destination, including focus loss.
            if state.x == 0 {
                self.previous.wheel = state.wheel;
            }
            let press = state.buttons & !self.previous.buttons != 0;
            if mode_changed
                || state.x != self.previous.x
                || state.y != self.previous.y
                || press
                || state.wheel != self.previous.wheel
            {
                if let Some((x, y)) = output.and_then(|r| physical(r, state.x, state.y)) {
                    absolute_motion(&mut *self.mouse, (x, y), virtual_desktop()?)?;
                }
            }
        } else {
            let dx = state.x.wrapping_sub(self.previous.x) as i16;
            let dy = state.y.wrapping_sub(self.previous.y) as i16;
            if dx != 0 || dy != 0 {
                self.mouse.move_rel(i32::from(dx), i32::from(dy))?;
            }
        }
        for (i, &button) in MouseButton::ALL[..3].iter().enumerate() {
            let mask = 1 << i;
            if (self.previous.buttons ^ state.buttons) & mask != 0 {
                self.mouse.button(button, state.buttons & mask != 0)?;
                self.previous.buttons ^= mask;
            }
        }
        let steps = state.wheel.wrapping_sub(self.previous.wheel).clamp(-32, 32);
        if steps != 0 {
            self.mouse.wheel(0, i32::from(steps))?;
        }
        self.previous = state;
        Ok(())
    }
}
impl Drop for Seat {
    fn drop(&mut self) {
        for &key in Key::ALL {
            if let Some((c, e)) = scan::of(key) {
                if self.previous.pressed(usize::from(c) + 128 * usize::from(e)) {
                    let _ = self.keyboard.key(key, false);
                }
            }
        }
        for (i, &button) in MouseButton::ALL[..3].iter().enumerate() {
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
    fn next(&self, timeout: Duration) -> Option<State> {
        let (mut guard, _) = self
            .wake
            .wait_timeout_while(self.queue.lock().unwrap(), timeout, |queue| {
                queue.as_ref().is_some_and(|q| q.is_empty())
            })
            .unwrap();
        Some(guard.as_mut()?.pop_front().unwrap_or_default())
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
            while let Some(state) = rx.next(Duration::from_millis(750)) {
                let event = session.apply(
                    state,
                    start.elapsed().as_micros().min(u64::MAX as u128) as u64,
                    Seat::open,
                    |device, s| device.sync(s, &meters),
                );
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
#[derive(Default)]
struct HdrActivation {
    sent: bool,
    unsupported: u8,
}
impl HdrActivation {
    fn retry_driver(
        &mut self,
        status: crate::display_mode::HdrStatus,
        already_reconnected: bool,
    ) -> bool {
        use crate::display_mode::HdrStatus;
        if status == HdrStatus::Submitted {
            self.sent = true;
        }
        if status != HdrStatus::Unsupported || self.sent || already_reconnected {
            self.unsupported = 0;
            return false;
        }
        self.unsupported = self.unsupported.saturating_add(1);
        self.unsupported == 3
    }
}
#[test]
fn reconnect_only_on_repeated_missing_hdr_support() {
    use crate::display_mode::HdrStatus::*;
    let mut h = HdrActivation::default();
    for status in [
        Unsupported,
        Unsupported,
        Pending,
        Unsupported,
        Policy,
        Active,
        Unsupported,
        Unsupported,
    ] {
        assert!(!h.retry_driver(status, false));
    }
    assert!(h.retry_driver(Unsupported, false));
    for _ in 0..10 {
        assert!(!h.retry_driver(Unsupported, true));
    }
    assert!(!h.retry_driver(Submitted, false));
    assert!(h.sent);
    for _ in 0..10 {
        assert!(!h.retry_driver(Unsupported, false));
    }
}
struct Monitor {
    hdr_reconnected: bool,
    driver: AllunoVdd,
    added: AddResult,
    last_ping: Instant,
    pending_mode: Option<(u32, u32, u32)>,
}
impl Monitor {
    fn open(
        video: Video,
        mode: u8,
        preferred: Option<&crate::connection_settings::GpuPreference>,
    ) -> Result<Self> {
        let driver = AllunoVdd::new()?;
        ensure!(driver.is_compatible()?, "incompatible AllunoVDD");
        // Adapter and watchdog controls are driver-global. Never rebind or
        // change crash cleanup underneath another application's monitors.
        ensure!(
            driver.list_displays()?.is_empty(),
            "AllunoVDD is already in use; refusing to change another display's render adapter"
        );
        let adapters = crate::gpu_windows::enumerate()?;
        let identities: Vec<_> = adapters.iter().map(|a| a.preference.clone()).collect();
        let index = if let Some(preferred) = preferred {
            preferred.match_index(&identities).ok_or_else(|| {
                anyhow::anyhow!("selected VDD render GPU is unavailable or ambiguous")
            })?
        } else {
            0
        };
        let gpu = identities
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("no hardware render GPU"))?;
        driver.set_render_adapter(gpu.luid as i64)?;
        let watchdog = driver.get_watchdog()?;
        if watchdog.timeout_ms == 0 {
            log::warn!(target:crate::diagnostics::TARGET,"vdd_watchdog=disabled crash_cleanup=unavailable");
        }
        let (w, h, hz) = dimensions(video, mode);
        let (depth, hdr) = display_color(video);
        let added = driver.add_display(w, h, hz, "EvoParseq", depth, hdr)?;
        Ok(Self {
            driver,
            added,
            last_ping: Instant::now(),
            pending_mode: Some((w, h, hz)),
            hdr_reconnected: false,
        })
    }
    // The Alluno GUID survives a driver departure/arrival. DisplayConfig
    // target IDs and GDI names do not. Resolve again before any mode write.
    fn refresh_target(&mut self, report: bool) -> Result<bool> {
        let displays = self.driver.list_displays()?;
        let Some(info) = displays
            .iter()
            .find(|e| e.monitor_guid == self.added.monitor_guid && e.active)
        else {
            log::info!(target:crate::diagnostics::TARGET,"vdd_hdr driver_target=pending");
            return Ok(false);
        };
        let changed =
            self.added.adapter_luid != info.adapter_luid || self.added.target_id != info.target_id;
        if changed || report {
            log::info!(target:crate::diagnostics::TARGET,"vdd_hdr driver_target=active changed={changed} bpc={} hdr_mode={} width={} height={} refresh_millihz={}",info.bits_per_channel,info.hdr_mode,info.width,info.height,info.refresh_rate);
        }
        self.added.adapter_luid = info.adapter_luid;
        self.added.target_id = info.target_id;
        Ok(true)
    }
    fn renegotiate_hdr(&mut self, video: Video) -> Result<()> {
        let custom = crate::vdd_edid::probe(&self.added);
        let id = &self.added.monitor_guid;
        if let Some(data) = custom {
            let accepted = self.driver.set_custom_edid(id, &data).is_ok();
            log::info!(target:crate::diagnostics::TARGET,"vdd_hdr custom_edid_accepted={accepted}");
        }
        let (depth, hdr) = display_color(video);
        // SetCustomEdid stages the descriptor. SetHdr causes the driver to
        // rebuild the target. No old Windows target is used after this call.
        let result = self.driver.set_hdr(id, hdr, depth);
        log::info!(target:crate::diagnostics::TARGET,"vdd_hdr set_hdr_accepted={} bpc={depth} hdr_mode={hdr}",result.is_ok());
        result.map_err(|_| crate::config::EncoderIssue::HdrDisplay)?;
        self.pending_mode = Some((video.width, video.height, video.fps));
        Ok(())
    }
    fn output(&self) -> Option<String> {
        alluno_vdd::resolve_gdi_device_name(self.added.adapter_luid, self.added.target_id)
    }
}
impl Drop for Monitor {
    fn drop(&mut self) {
        if self
            .driver
            .remove_display(&self.added.monitor_guid)
            .is_err()
        {
            log::warn!(target:crate::diagnostics::TARGET,"vdd_remove=failed");
        }
    }
}
fn display_color(video: Video) -> (u32, u32) {
    if video.hdr {
        (10, alluno_vdd::ALLUNO_VDD_HDR_HDR10)
    } else {
        (8, alluno_vdd::ALLUNO_VDD_HDR_OFF)
    }
}
fn dimensions(v: Video, _mode: u8) -> (u32, u32, u32) {
    (v.width, v.height, v.fps)
}
// Lifetime budget for this desktop session. A first tile or successful
// key cannot reset the budget if the driver repeatedly stalls on TILE_LAST.
#[cfg(feature = "native-encoders")]
#[derive(Default)]
struct StallBudget(u8);
#[cfg(feature = "native-encoders")]
impl StallBudget {
    fn take(&mut self, codec: crate::config::VideoCodec, error: &anyhow::Error) -> Option<u8> {
        if self.0 >= 2
            || codec != crate::config::VideoCodec::Av1
            || !error.is::<crate::amf::OutputStall>()
        {
            return None;
        }
        self.0 += 1;
        Some(self.0)
    }
}
#[cfg(all(test, feature = "native-encoders"))]
#[test]
fn stall_budget_is_per_session_and_accepts_only_amf_av1_deadlines() {
    use crate::config::VideoCodec::*;
    let mut budget = StallBudget::default();
    let timeout = anyhow::Error::new(crate::amf::OutputStall).context("capture");
    assert_eq!(budget.take(Hevc, &timeout), None);
    assert_eq!(budget.take(Av1, &anyhow::anyhow!("other")), None);
    assert_eq!(budget.take(Av1, &timeout), Some(1));
    assert_eq!(budget.take(Av1, &timeout), Some(2));
    assert_eq!(budget.take(Av1, &timeout), None);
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
            _power: power,
        };
        desktop.switch(mode)?;
        Ok(desktop)
    }
    fn switch(&mut self, mode: u8) -> Result<()> {
        self.requested = mode;
        self.meters.active.store(0, Ordering::Relaxed);
        *self.meters.output.lock().unwrap() = None;
        self.capture.take();
        self.monitor.take();
        let physical = if mode == 0 || mode == 3 {
            physical_output(self.meters.encoder.as_ref())?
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
                self.meters.encoder.as_ref(),
            )?);
        }
        log::info!(target:crate::diagnostics::TARGET,"capture_select requested={mode} effective={effective} hdr={}",self.video.hdr);
        let mut effective = effective;
        if let Err(error) = self.reopen() {
            if !recover_missing_output(mode, self.monitor.is_some(), &error) {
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
                self.meters.encoder.as_ref(),
            )?);
            self.reopen_with_attempts(30)?;
        }
        self.meters.active.store(effective, Ordering::Relaxed);
        Ok(())
    }
    fn reopen(&mut self) -> Result<()> {
        self.reopen_with_attempts(20)
    }
    fn reopen_with_attempts(&mut self, attempts: usize) -> Result<()> {
        self.capture.take();
        *self.meters.output.lock().unwrap() = None;
        let mut stage = "topology";
        let mut hdr = HdrActivation::default();
        let mut inspect_after = false;
        let attempts = if self.video.hdr && self.monitor.is_some() {
            attempts.max(35)
        } else {
            attempts
        };
        let mut polls = 0;
        let capture = retry_capture(
            || {
                polls += 1;
                stage = "resolve_output";
                let name = if let Some(monitor) = &mut self.monitor {
                    monitor.driver.ping()?;
                    if self.video.hdr
                        && !monitor.refresh_target(polls == 1 || monitor.pending_mode.is_some())?
                    {
                        return Ok(None);
                    }
                    let name = monitor.output();
                    if let (Some(name), Some(requested)) = (&name, monitor.pending_mode) {
                        stage = "apply_mode";
                        if !crate::display_mode::apply(name, requested)? {
                            return Ok(None);
                        }
                        monitor.pending_mode = None;
                    }
                    if self.video.hdr && name.is_some() {
                        stage = "hdr_target";
                        if inspect_after {
                            let _ = crate::vdd_edid::probe(&monitor.added);
                            inspect_after = false;
                        }
                        let status = crate::display_mode::request_hdr(&monitor.added, hdr.sent)?;
                        if hdr.retry_driver(status, monitor.hdr_reconnected) {
                            stage = "hdr_reconnect";
                            monitor.hdr_reconnected = true;
                            monitor.renegotiate_hdr(self.video)?;
                            inspect_after = true;
                            return Ok(None);
                        }
                    }
                    name
                } else {
                    physical_output(self.meters.encoder.as_ref())?
                };
                let Some(name) = name else {
                    return Ok(None);
                };
                stage = "open_output";
                match Capture::target(self.video, Some(&name), self.meters.clone()) {
                    Ok(capture) => {
                        if self.monitor.is_some() && self.video.hdr {
                            log::info!(target:crate::diagnostics::TARGET,"vdd_hdr capture=ready polls={polls}");
                        }
                        Ok(Some(capture))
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
fn physical_output(
    preferred: Option<&crate::connection_settings::GpuPreference>,
) -> Result<Option<String>> {
    let selected = if let Some(preferred) = preferred {
        let adapters = crate::gpu_windows::enumerate()?;
        let identities: Vec<_> = adapters.into_iter().map(|a| a.preference).collect();
        Some(
            identities[preferred.match_index(&identities).ok_or_else(|| {
                anyhow::anyhow!("selected capture GPU is unavailable or ambiguous")
            })?]
            .luid,
        )
    } else {
        None
    };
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
            let mut unknown = false;
            let mut other_physical = false;
            for path in &paths[..path_count as usize] {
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
                if selected.is_some_and(|wanted| wanted != luid) {
                    other_physical = true;
                    continue;
                }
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
                return Ok(Some(
                    String::from_utf16_lossy(&name.viewGdiDeviceName)
                        .trim_end_matches('\0')
                        .into(),
                ));
            }
            ensure!(!other_physical, "physical displays belong to another GPU; select a virtual display to use this encoder without an application cross-adapter copy");
            ensure!(!unknown, "physical display availability is unknown");
            return Ok(None);
        }
    }
    anyhow::bail!("display topology changed repeatedly")
}
impl Desktop {
    fn output_result(&mut self, result: Result<Option<Vec<u8>>>) -> Result<Option<Vec<u8>>> {
        #[cfg(feature = "native-encoders")]
        if let Err(error) = &result {
            if let Some(attempt) = self.stalls.take(self.video.codec, error) {
                if attempt == 2 {
                    self.meters.av1_full.store(true, Ordering::Release);
                }
                log::warn!(target:crate::diagnostics::TARGET,"amf_recovery=started reason=output_deadline attempt={attempt}");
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
        let mut reopen = |value: crate::control::LiveVideo| -> Result<()> {
            self.video = value.video;
            self.meters
                .slice_rows
                .store(value.slice_rows, Ordering::Relaxed);
            if let Some(monitor) = &mut self.monitor {
                let mode = self.meters.active.load(Ordering::Relaxed);
                let (w, h, hz) = dimensions(value.video, mode);
                monitor.driver.ping()?;
                let (depth, hdr) = display_color(value.video);
                monitor
                    .driver
                    .update_mode(&monitor.added.monitor_guid, w, h, hz, depth, hdr)?;
                monitor.last_ping = Instant::now();
                monitor.pending_mode = Some((w, h, hz));
            }
            self.reopen()
        };
        if let Err(error) = reopen(next) {
            if reopen(previous).is_err() {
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
                m.driver.ping()?;
                m.last_ping = Instant::now();
            }
        }
        match self.capture.as_mut().unwrap().poll() {
            Err(error) if crate::windows::topology_transition(&error) => {
                ensure!(
                    self.recoveries < 3,
                    "desktop capture repeatedly lost before producing video"
                );
                self.recoveries += 1;
                log::info!(target:crate::diagnostics::TARGET,"capture_recovery=started reason=desktop_unavailable attempt={}",self.recoveries);
                // Keep DTLS, input and the owned VDD through Winlogon handover.
                self.reopen_with_attempts(50)?;
                log::info!(target:crate::diagnostics::TARGET,"capture_recovery=completed");
                Ok(None)
            }
            result => {
                if matches!(&result, Ok(Some(_))) {
                    self.recoveries = 0;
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
        assert_eq!(
            display_color(Video::default()),
            (8, alluno_vdd::ALLUNO_VDD_HDR_OFF)
        );
        assert_eq!(
            display_color(Video {
                hdr: true,
                codec: crate::config::VideoCodec::Av1,
                ..Default::default()
            }),
            (10, alluno_vdd::ALLUNO_VDD_HDR_HDR10)
        );
        assert_eq!(dimensions(Video::default(), 2), (1920, 1080, 60));
        assert_eq!(scan::of(Key::A), Some((30, false)));
        assert_eq!(scan::of(Key::ControlRight), Some((29, true)));
        assert!(Seat::open(State::default()).is_err());
    }

    #[test]
    fn simulated_devices_release_every_held_key_and_button() {
        use std::{cell::RefCell, rc::Rc};
        #[derive(Clone, Default)]
        struct Fake(Rc<RefCell<Vec<String>>>);
        impl Keyboard for Fake {
            fn key(&mut self, key: Key, down: bool) -> alluno_input_core::Result<()> {
                self.0.borrow_mut().push(format!("{key:?} {down}"));
                Ok(())
            }
        }
        impl Mouse for Fake {
            fn move_abs(&mut self, x: u16, y: u16) -> alluno_input_core::Result<()> {
                self.0.borrow_mut().push(format!("absolute {x} {y}"));
                Ok(())
            }
            fn move_rel(&mut self, x: i32, y: i32) -> alluno_input_core::Result<()> {
                self.0.borrow_mut().push(format!("move {x} {y}"));
                Ok(())
            }
            fn button(&mut self, b: MouseButton, down: bool) -> alluno_input_core::Result<()> {
                self.0.borrow_mut().push(format!("{b:?} {down}"));
                Ok(())
            }
            fn wheel(&mut self, _: i32, y: i32) -> alluno_input_core::Result<()> {
                self.0.borrow_mut().push(format!("wheel {y}"));
                Ok(())
            }
        }
        let initial = Fake::default();
        for mode in [0, 2] {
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
                "A true",
                "move -1 4",
                "Left true",
                "wheel 32",
                "A false",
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
            ["A false", "Left false"]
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
        assert_eq!(queue.next(Duration::ZERO).unwrap().x, 64);
        assert_eq!(queue.next(Duration::ZERO), Some(State::default()));
        queue.send(State {
            input: 2,
            buttons: 1,
            ..Default::default()
        });
        queue.send(State::default());
        assert_eq!(queue.next(Duration::ZERO), Some(State::default()));
        queue.send(State {
            input: 1,
            ..Default::default()
        });
        queue.close();
        queue.send(State::default());
        assert_eq!(queue.next(Duration::ZERO), None);
    }
}
