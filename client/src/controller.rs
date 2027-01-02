//! Poll only active XInput slots at game cadence. Discovery is once a second.
#[cfg(target_os = "linux")]
use crate::gui::platform::Window;
#[cfg(windows)]
use crate::window::Window;
use evoparseq_core::gamepad::{Motors, Pad, Pads, Updates};
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
#[cfg(windows)]
use windows_sys::Win32::UI::Input::XboxController::{
    XInputGetState, XInputSetState, XINPUT_STATE, XINPUT_VIBRATION,
};
trait Devices {
    fn read(&self, id: u32) -> Option<Pad>;
    fn rumble(&self, id: u32, speeds: u16);
}
#[cfg(windows)]
struct Xbox;
#[cfg(windows)]
fn state(s: XINPUT_STATE) -> Pad {
    let p = s.Gamepad;
    Pad {
        buttons: p.wButtons & 0xf3ff,
        triggers: [p.bLeftTrigger, p.bRightTrigger],
        axes: [p.sThumbLX, p.sThumbLY, p.sThumbRX, p.sThumbRY],
    }
}
#[cfg(windows)]
impl Devices for Xbox {
    fn read(&self, id: u32) -> Option<Pad> {
        let mut s = XINPUT_STATE::default();
        // SAFETY: XInput writes one initialized state for index 0..3.
        (unsafe { XInputGetState(id, &mut s) } == 0).then(|| state(s))
    }
    fn rumble(&self, id: u32, speeds: u16) {
        let [low, high] = speeds.to_le_bytes();
        let v = XINPUT_VIBRATION {
            wLeftMotorSpeed: u16::from(low) * 257,
            wRightMotorSpeed: u16::from(high) * 257,
        };
        // SAFETY: v lives for the synchronous call. Unplug is handled on next poll.
        unsafe {
            XInputSetState(id, &v);
        }
    }
}
#[derive(Default)]
struct Poll {
    pads: Pads,
    motors: Motors,
    discovery: Option<Instant>,
    updates: Updates,
}
impl Poll {
    fn tick(
        &mut self,
        devices: &impl Devices,
        now: Instant,
        feedback: Option<Motors>,
    ) -> Option<Pads> {
        let discover = feedback.is_some() && self.discovery.is_none_or(|t| t <= now);
        if discover {
            self.discovery = Some(now + Duration::from_secs(1));
        }
        if feedback.is_none() {
            self.discovery = None;
        }
        for (i, pad) in self.pads.iter_mut().enumerate() {
            let connected = pad.is_some();
            *pad = if feedback.is_some() && (discover || connected) {
                devices.read(i as u32)
            } else {
                None
            };
            let speed = feedback
                .filter(|_| connected && pad.is_some())
                .map_or(0, |m| m[i]);
            if speed != self.motors[i] {
                devices.rumble(i as u32, speed);
                self.motors[i] = speed;
            }
        }
        self.updates.due(now, self.pads).then_some(self.pads)
    }
}
fn run(
    devices: &impl Devices,
    panel: &evoparseq_core::control::Panel,
    focused: impl Fn() -> bool,
    stop: mpsc::Receiver<()>,
) {
    let mut poll = Poll::default();
    let mut previous = None;
    loop {
        let now = Instant::now();
        let status = *panel.pad_status.lock().unwrap();
        let active = status.filter(|_| focused()).map(|s| s.feedback(now));
        let forwarding = (status.is_some(), active.is_some());
        if previous != Some(forwarding) {
            log::info!(target:evoparseq_core::diagnostics::TARGET,"gamepad_forward negotiated={} active={}",forwarding.0,forwarding.1);
            previous = Some(forwarding);
        }
        if let Some(pads) = poll.tick(devices, now, active) {
            *panel.pads.lock().unwrap() = pads;
            panel.pads_changed.notify_one();
        }
        let ms = if poll.pads == [None; 4] { 150 } else { 8 };
        if stop.recv_timeout(Duration::from_millis(ms)) != Err(mpsc::RecvTimeoutError::Timeout) {
            break;
        }
    }
    poll.tick(devices, Instant::now(), None);
}
#[cfg(target_os = "linux")]
impl Devices for std::cell::RefCell<crate::gamepad_linux::Devices> {
    fn read(&self, id: u32) -> Option<Pad> {
        let p = self.borrow_mut().read(id)?;
        Some(Pad {
            buttons: p.buttons & 0xf3ff,
            triggers: [p.lt, p.rt],
            axes: [p.lx, p.ly, p.rx, p.ry],
        })
    }
    fn rumble(&self, id: u32, speeds: u16) {
        let [low, high] = speeds.to_le_bytes();
        self.borrow_mut().rumble(id as i32, low, high);
    }
}
pub fn start(window: Arc<Window>) -> Option<mpsc::Sender<()>> {
    let (guard, stop) = mpsc::channel();
    std::thread::Builder::new()
        .name("controller".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            match crate::gamepad_linux::Devices::new() {
                Ok(devices) => {
                    run(
                        &std::cell::RefCell::new(devices),
                        &window.panel,
                        || window.controller_active(),
                        stop,
                    );
                }
                Err(_) => crate::event_log::record(
                    "WARN",
                    "controller_initialization_failed",
                    serde_json::json!({"backend":"SDL"}),
                ),
            }
            #[cfg(windows)]
            run(&Xbox, &window.panel, || window.controller_active(), stop);
        })
        .ok()?;
    Some(guard)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Fake {
        reads: std::cell::Cell<u32>,
        motor: std::cell::Cell<u16>,
    }
    impl Devices for Fake {
        fn read(&self, id: u32) -> Option<Pad> {
            self.reads.set(self.reads.get() + 1);
            (id == 1).then_some(Pad::default())
        }
        fn rumble(&self, id: u32, speed: u16) {
            assert_eq!(id, 1);
            self.motor.set(speed);
        }
    }
    #[test]
    fn discovery_release_and_feedback() {
        let mut p = Poll::default();
        let d = Fake::default();
        let now = Instant::now();
        assert!(p.tick(&d, now, None).is_none());
        assert_eq!(d.reads.get(), 0);
        let motors = Some([0, 317, 0, 0]);
        assert!(p.tick(&d, now, motors).unwrap()[1].is_some());
        assert_eq!(d.reads.get(), 4);
        assert!(p.tick(&d, now, motors).is_none());
        assert_eq!(d.reads.get(), 5);
        assert_eq!(d.motor.get(), 317);
        assert_eq!(p.tick(&d, now, None), Some([None; 4]));
        assert_eq!(d.motor.get(), 0);
        assert!(p.tick(&d, now, motors).is_some());
        assert_eq!(d.reads.get(), 9);
    }
    #[test]
    fn polling_worker_uses_negotiated_input_without_rumble() {
        let panel = evoparseq_core::control::Panel::default();
        let report = evoparseq_core::control::Stats {
            pad_protocol: Some(true),
            permissions: [true, false, false],
            ..Default::default()
        };
        *panel.pad_status.lock().unwrap() =
            evoparseq_core::gamepad::Status::from_report(&report, Instant::now());
        let d = Fake::default();
        for active in [false, true] {
            let (tx, rx) = mpsc::channel();
            drop(tx);
            run(&d, &panel, || active, rx);
            assert_eq!(panel.pads.lock().unwrap()[1].is_some(), active);
        }
        assert_eq!(d.reads.get(), 4);
        assert_eq!(d.motor.get(), 0);
    }
    #[test]
    #[cfg(windows)]
    fn native_range_and_reserved_bits() {
        let mut s = XINPUT_STATE::default();
        s.Gamepad.wButtons = 0xffff;
        s.Gamepad.sThumbLY = i16::MIN;
        s.Gamepad.bRightTrigger = 255;
        let p = state(s);
        assert_eq!(p.axes[1], i16::MIN);
        assert_eq!(p.buttons, 0xf3ff);
        assert_eq!(p.triggers, [0, 255]);
    }
}
