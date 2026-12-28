//! All controller IOCTLs run off the network and video paths.
use crate::{
    device_io::Device,
    gamepad::{Motors, Pad, Pads, IDLE},
};
use anyhow::{ensure, Result};
use rubylight_vgamepad_proto::protocol as hid;
use std::{
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

mod native;
const PROFILE: hid::Profile = hid::Profile::XboxOne;
fn open() -> Result<Device> {
    let dev = Device::open(hid::DEVICE_INTERFACE_GUID)?;
    let bytes = dev.call::<{ hid::QueryInfoResponse::WIRE_SIZE }>(
        hid::IOCTL_QUERY_INFO,
        &hid::QueryInfoRequest::new().to_bytes(),
    )?;
    let info = hid::QueryInfoResponse::from_bytes(&bytes)
        .ok_or_else(|| anyhow::anyhow!("invalid controller response"))?;
    ensure!(
        (info.minimum_protocol_version..=info.maximum_protocol_version)
            .contains(&hid::PROTOCOL_VERSION)
            && info.available_profiles & PROFILE.bit() != 0
            && info.available_features & hid::feature_mask::INPUT_STATE != 0
            && info.maximum_controllers >= 4,
        "no compatible Xbox profile"
    );
    Ok(dev)
}
fn request(id: u32, pad: Pad) -> hid::InputStateRequest {
    let [left_x, left_y, right_x, right_y] = pad.axes;
    hid::InputStateRequest {
        header: hid::RequestHeader::new(hid::InputStateRequest::WIRE_SIZE as u32),
        controller_id: id,
        buttons: u32::from(pad.buttons),
        left_x,
        left_y,
        right_x,
        right_y,
        left_trigger: pad.triggers[0],
        right_trigger: pad.triggers[1],
        reserved: 0,
    }
}
fn vibration(id: u32, event: hid::FeedbackEvent) -> Option<u16> {
    if event.controller_id != id
        || event.feedback_type != hid::FeedbackType::XboxRumble as u16
        || event.payload_size != 8
    {
        return None;
    }
    Some(u16::from_le_bytes([event.payload[1], event.payload[3]]))
}
fn vhf_feedback(
    id: u32,
    reply: Result<[u8; hid::FeedbackEvent::WIRE_SIZE]>,
) -> Result<Option<u16>> {
    match reply {
        Ok(b) => {
            let event = hid::FeedbackEvent::from_bytes(&b)
                .ok_or_else(|| anyhow::anyhow!("invalid VHF feedback"))?;
            Ok(vibration(id, event))
        }
        // STATUS_NO_MORE_ENTRIES is the driver's normal empty queue response.
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
                == Some(windows_sys::Win32::Foundation::ERROR_NO_MORE_ITEMS as i32) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
trait Driver {
    fn ready(&self, _id: u32) -> Result<bool> {
        Ok(true)
    }
    fn create(&self, id: u32) -> Result<()>;
    fn destroy(&self, id: u32) -> Result<()>;
    fn submit(&self, id: u32, pad: Pad) -> Result<()>;
    fn feedback(&self, id: u32, current: Pad) -> Result<Option<u16>>;
}
impl Driver for Device {
    fn create(&self, id: u32) -> Result<()> {
        self.send(
            hid::IOCTL_CREATE_CONTROLLER,
            &hid::CreateControllerRequest::new(id, PROFILE as u16).to_bytes(),
        )
    }
    fn destroy(&self, id: u32) -> Result<()> {
        self.send(
            hid::IOCTL_DESTROY_CONTROLLER,
            &hid::ControllerIdRequest::new(id).to_bytes(),
        )
    }
    fn submit(&self, id: u32, pad: Pad) -> Result<()> {
        self.send(hid::IOCTL_SUBMIT_INPUT_STATE, &request(id, pad).to_bytes())
    }
    fn feedback(&self, id: u32, _current: Pad) -> Result<Option<u16>> {
        vhf_feedback(
            id,
            self.call::<{ hid::FeedbackEvent::WIRE_SIZE }>(
                hid::IOCTL_POLL_FEEDBACK,
                &hid::ControllerIdRequest::new(id).to_bytes(),
            ),
        )
    }
}
#[derive(Default)]
struct Slots {
    retry: [Option<Instant>; 4],
    starting: [bool; 4],
    active: Pads,
    motors: Motors,
}
impl Slots {
    fn sync(&mut self, driver: &impl Driver, next: Pads) -> Result<()> {
        let mut failed = false;
        for (i, pad) in next.into_iter().enumerate() {
            if pad.is_none() {
                self.retry[i] = None;
            }
            if self.retry[i].is_some_and(|retry| Instant::now() < retry) {
                continue;
            }
            if self.sync_one(driver, i, pad).is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"gamepad_slot={i} state=failed");
                self.motors[i] = 0;
                failed = true;
                // The router drops this slot's owning handle even if the IOCTL fails.
                if (self.active[i].is_some() || self.starting[i])
                    && driver.destroy(i as u32).is_err()
                {
                    log::warn!(target:crate::diagnostics::TARGET,"gamepad_slot={i} cleanup=handle_close");
                }
                self.active[i] = None;
                self.starting[i] = false;
                self.retry[i] = Some(Instant::now() + Duration::from_secs(3));
            } else {
                self.retry[i] = None;
            }
        }
        ensure!(
            !failed || self.active.iter().any(Option::is_some) || self.starting.contains(&true),
            "all controller backends unavailable"
        );
        Ok(())
    }
    fn sync_one(&mut self, driver: &impl Driver, i: usize, pad: Option<Pad>) -> Result<()> {
        let id = i as u32;
        if let Some(value) = pad {
            if self.active[i].is_none() {
                if !self.starting[i] {
                    driver.create(id)?;
                    self.starting[i] = true;
                }
                if !driver.ready(id)? {
                    return Ok(());
                }
                log::info!(target:crate::diagnostics::TARGET,"gamepad_slot={id} state=connected");
            }
            if self.active[i] != pad {
                driver.submit(id, value)?;
                self.active[i] = pad;
                self.starting[i] = false;
            }
            if let Some(feedback) = driver.feedback(id, value)? {
                self.motors[i] = feedback;
            }
        } else if self.active[i].is_some() || self.starting[i] {
            self.starting[i] = false;
            self.active[i] = None;
            self.motors[i] = 0;
            driver.destroy(id)?;
            log::info!(target:crate::diagnostics::TARGET,"gamepad_slot={id} state=disconnected");
        }
        Ok(())
    }
}
fn run<D: Driver>(
    rx: mpsc::Receiver<()>,
    pending: Arc<Mutex<(Instant, Pads)>>,
    output: Arc<Mutex<Motors>>,
    connect: impl Fn() -> Result<D>,
) {
    let mut driver = None;
    let mut slots = Slots::default();
    let mut retry = Instant::now();
    let mut last = Instant::now();
    let mut pads = [None; 4];
    loop {
        let timeout = if driver.is_some() {
            Duration::from_millis(8)
        } else {
            IDLE
        };
        match rx.recv_timeout(timeout) {
            Ok(()) => {
                (last, pads) = *pending.lock().unwrap();
                if last.elapsed() >= IDLE {
                    pads = [None; 4];
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) if last.elapsed() >= IDLE => pads = [None; 4],
            Err(_) => {}
        }
        if driver.is_none() && pads != [None; 4] && Instant::now() >= retry {
            driver = connect().ok();
            // Opening a device can stall. Recheck the latest host arrival,
            // including a release that superseded the triggering packet.
            (last, pads) = *pending.lock().unwrap();
            if last.elapsed() >= IDLE {
                pads = [None; 4];
            }
            if driver.is_none() {
                log::warn!(target:crate::diagnostics::TARGET,"gamepad_driver=unavailable");
                retry = Instant::now() + Duration::from_secs(3);
            }
        }
        if let Some(dev) = &driver {
            if pads == [None; 4] {
                log::info!(target:crate::diagnostics::TARGET,"gamepad_driver=closing expired={} age_us={}",last.elapsed() >= IDLE,last.elapsed().as_micros());
            }
            let failed = slots.sync(dev, pads).is_err();
            if failed || pads == [None; 4] {
                // Closing the owning handle also cleans up partially created devices.
                driver = None;
                slots = Slots::default();
                if failed {
                    log::warn!(target:crate::diagnostics::TARGET,"gamepad_driver=failed");
                    retry = Instant::now() + Duration::from_secs(3);
                }
            }
            *output.lock().unwrap() = slots.motors;
        }
    }
    if let Some(dev) = driver {
        log::info!(target:crate::diagnostics::TARGET,"gamepad_driver=closing reason=worker_end");
        let _ = slots.sync(&dev, [None; 4]);
    }
}
pub(crate) struct Worker {
    tx: mpsc::SyncSender<()>,
    latest: Arc<Mutex<(Instant, Pads)>>,
    pub motors: Arc<Mutex<Motors>>,
}
impl Worker {
    pub fn start() -> Option<Self> {
        Self::spawn(|| Ok(native::router()))
    }
    fn spawn<D: Driver + 'static>(
        connect: impl Fn() -> Result<D> + Send + 'static,
    ) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new((Instant::now(), [None; 4])));
        let pending = latest.clone();
        let motors = Arc::new(Mutex::new([0; 4]));
        let output = motors.clone();
        std::thread::Builder::new()
            .name("gamepad".into())
            .spawn(move || {
                run(rx, pending, output, connect);
            })
            .ok()?;
        Some(Self { tx, motors, latest })
    }
    pub fn send(&self, pads: Pads) {
        // Local receive time. A held button legitimately refreshes its lease
        // every 150 ms. Never replay a stale press after an IOCTL stall.
        *self.latest.lock().unwrap() = (Instant::now(), pads);
        // A full notification slot already guarantees a wake for the latest snapshot.
        let _ = self.tx.try_send(());
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Fake(std::cell::RefCell<Vec<(u32, u8)>>);
    impl Driver for Fake {
        fn create(&self, id: u32) -> Result<()> {
            self.0.borrow_mut().push((id, 1));
            Ok(())
        }
        fn destroy(&self, id: u32) -> Result<()> {
            self.0.borrow_mut().push((id, 3));
            Ok(())
        }
        fn submit(&self, id: u32, pad: Pad) -> Result<()> {
            let wire = request(id, pad).to_bytes();
            let p = hid::InputStateRequest::from_bytes(&wire).unwrap();
            assert_eq!(p.left_y, -17);
            assert_eq!(p.right_trigger, 245);
            self.0.borrow_mut().push((id, 2));
            Ok(())
        }
        fn feedback(&self, id: u32, _current: Pad) -> Result<Option<u16>> {
            Ok(vibration(
                id,
                hid::FeedbackEvent::new(
                    id,
                    hid::FeedbackType::XboxRumble,
                    &[0, 12, 0, 34, 0, 0, 0, 0],
                ),
            ))
        }
    }
    #[test]
    fn feedback_distinguishes_empty_queue_from_device_loss() {
        use windows_sys::Win32::Foundation::{ERROR_DEVICE_NOT_CONNECTED, ERROR_NO_MORE_ITEMS};
        let os = |code: u32| Err(std::io::Error::from_raw_os_error(code as i32).into());
        assert_eq!(vhf_feedback(2, os(ERROR_NO_MORE_ITEMS)).unwrap(), None);
        assert!(vhf_feedback(2, os(ERROR_DEVICE_NOT_CONNECTED)).is_err());
        let reply = hid::FeedbackEvent::new(
            2,
            hid::FeedbackType::XboxRumble,
            &[0, 12, 0, 34, 0, 0, 0, 0],
        )
        .to_bytes();
        assert_eq!(
            vhf_feedback(2, Ok(reply)).unwrap(),
            Some(u16::from_le_bytes([12, 34]))
        );
    }
    #[test]
    fn worker_refreshes_and_releases_without_physical_hardware() {
        let worker = Worker::spawn(|| Ok(Fake::default())).unwrap();
        let mut pads = [None; 4];
        pads[1] = Some(Pad {
            axes: [0, -17, 0, 0],
            triggers: [0, 245],
            ..Default::default()
        });
        worker.send(pads);
        let wait = |expected| {
            for _ in 0..200 {
                if worker.motors.lock().unwrap()[1] == expected {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("missing feedback transition");
        };
        wait(u16::from_le_bytes([12, 34]));
        wait(0);
        worker.send(pads);
        wait(u16::from_le_bytes([12, 34]));
        worker.send([None; 4]);
        wait(0);
    }
    #[test]
    fn stalled_driver_sees_latest_release() {
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = Worker {
            tx,
            latest: Arc::new(Mutex::new((Instant::now(), [None; 4]))),
            motors: Default::default(),
        };
        for _ in 0..50 {
            worker.send([Some(Pad::default()); 4]);
        }
        worker.send([None; 4]);
        rx.try_recv().unwrap();
        assert_eq!(worker.latest.lock().unwrap().1, [None; 4]);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn input_lifecycle_and_feedback() {
        let fake = Fake::default();
        let mut slots = Slots::default();
        let mut pads = [None; 4];
        pads[2] = Some(Pad {
            axes: [0, -17, 0, 0],
            triggers: [0, 245],
            ..Default::default()
        });
        slots.sync(&fake, pads).unwrap();
        slots.sync(&fake, pads).unwrap();
        assert_eq!(slots.motors[2], u16::from_le_bytes([12, 34]));
        slots.sync(&fake, [None; 4]).unwrap();
        assert_eq!(slots.motors, [0; 4]);
        assert_eq!(*fake.0.borrow(), [(2, 1), (2, 2), (2, 3)]);
        assert!(vibration(
            0,
            hid::FeedbackEvent::new(1, hid::FeedbackType::XboxRumble, &[0; 8])
        )
        .is_none());
    }
}
