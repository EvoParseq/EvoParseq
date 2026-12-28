//! Windows software devices belong to the controller worker, never the media thread.
use super::{Device, Driver, Duration, Instant, Pad};
use anyhow::{ensure, Context, Result};
use rubylight_vgamepad_proto::xinput::{self, host, wire};
use std::{
    cell::RefCell,
    ffi::c_void,
    ptr::{null, null_mut},
    sync::{Arc, OnceLock},
};
use windows_sys::{
    core::{w, GUID},
    Win32::{
        Devices::Enumeration::Pnp::*,
        Foundation::CloseHandle,
        Security::{GetTokenInformation, TokenSessionId, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn identity(player: u8, session: u32) -> Result<host::PadIdentity> {
    ensure!(
        player < xinput::MAX_PADS && session != 0 && session != u32::MAX,
        "invalid XInput seat"
    );
    Ok(host::PadIdentity {
        player,
        session: Some(session),
    })
}

fn session_id() -> Result<u32> {
    let mut token = null_mut();
    let mut session = 0u32;
    let mut bytes = 0;
    // SAFETY: the query writes one DWORD to session. The token is owned and closed here.
    unsafe {
        ensure!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0,
            "cannot query worker token"
        );
        let ok = GetTokenInformation(
            token,
            TokenSessionId,
            (&raw mut session).cast(),
            4,
            &mut bytes,
        );
        CloseHandle(token);
        ensure!(ok != 0 && bytes == 4, "worker session unavailable");
    }
    Ok(session)
}

fn state(pad: Pad) -> host::Submit {
    let [left_x, left_y, right_x, right_y] = pad.axes;
    host::Submit {
        state: wire::PadState {
            buttons: pad.buttons & wire::BUTTONS,
            left_trigger: pad.triggers[0],
            right_trigger: pad.triggers[1],
            left_x,
            left_y,
            right_x,
            right_y,
        },
        ..Default::default()
    }
}

fn motors(bytes: &[u8]) -> Result<u16> {
    let feedback = host::Feedback::from_bytes(bytes).context("invalid XInput feedback")?;
    Ok(u16::from_le_bytes([
        feedback.large_motor,
        feedback.small_motor,
    ]))
}

type Arrival = OnceLock<Option<Vec<u16>>>;

unsafe extern "system" fn arrived(
    _: HSWDEVICE,
    status: i32,
    context: *const c_void,
    id: *const u16,
) {
    // SAFETY: Windows supplies a terminated instance ID for a successful enumeration.
    // The Arc allocation stays live until SwDeviceClose has drained callbacks.
    let result = if status >= 0 && !id.is_null() {
        let mut v = Vec::new();
        for i in 0..200 {
            let code = unsafe { *id.add(i) };
            v.push(code);
            if code == 0 {
                break;
            }
        }
        (v.len() > 1 && v.last() == Some(&0)).then_some(v)
    } else {
        None
    };
    let _ = unsafe { &*context.cast::<Arrival>() }.set(result);
}

struct Node {
    handle: HSWDEVICE,
    arrival: Arc<Arrival>,
}
impl Drop for Node {
    fn drop(&mut self) {
        // SAFETY: unique successful creation. Callback storage is dropped after close.
        unsafe { SwDeviceClose(self.handle) }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn with_descriptor<T>(player: u8, use_info: impl FnOnce(&SW_DEVICE_CREATE_INFO) -> T) -> T {
    let name = wide(&format!("EvoParseqPad{player}"));
    let mut hardware = wide(xinput::HARDWARE_ID);
    hardware.push(0);
    let container = GUID::from_u128(xinput::container_id(player));
    let info = SW_DEVICE_CREATE_INFO {
        cbSize: std::mem::size_of::<SW_DEVICE_CREATE_INFO>() as u32,
        pszInstanceId: name.as_ptr(),
        pszzHardwareIds: hardware.as_ptr(),
        pContainerId: &container,
        CapabilityFlags: (SWDeviceCapabilitiesSilentInstall | SWDeviceCapabilitiesDriverRequired)
            as u32,
        pszDeviceDescription: w!("EvoParseq Xbox 360 Controller"),
        ..Default::default()
    };
    use_info(&info)
}
impl Node {
    fn create(player: u8) -> Result<Self> {
        let arrival = Arc::new(Arrival::new());
        let mut handle = null_mut();
        // SAFETY: all descriptor inputs live through the call. The callback may run inline.
        let hr = with_descriptor(player, |info| unsafe {
            SwDeviceCreate(
                w!("EvoParseq"),
                w!("HTREE\\ROOT\\0"),
                info,
                0,
                null(),
                Some(arrived),
                Arc::as_ptr(&arrival).cast(),
                &mut handle,
            )
        });
        ensure!(hr >= 0, "cannot enumerate Xbox controller");
        Ok(Self { handle, arrival })
    }
}

trait Native: Sized {
    fn start(player: u8) -> Result<Self>;
    fn ready(&mut self) -> Result<bool>;
    fn write(&self, pad: Pad) -> Result<()>;
    fn read(&self) -> Result<u16>;
}

struct Xbox {
    // Drop the plug handle before destroying the software node.
    device: Option<Device>,
    node: Node,
    identity: host::PadIdentity,
    discovery: Discovery,
}
struct Discovery {
    started: Instant,
    retry: Instant,
}
impl Discovery {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            retry: now,
        }
    }
    fn probe<T>(
        &mut self,
        now: Instant,
        arrival: &Arrival,
        open: impl FnOnce(&[u16]) -> Option<T>,
    ) -> Result<Option<T>> {
        ensure!(
            now.duration_since(self.started) < super::IDLE,
            "XInput start timed out"
        );
        let Some(id) = arrival.get() else {
            return Ok(None);
        };
        let instance = id.as_deref().context("PnP rejected XInput")?;
        if now < self.retry {
            return Ok(None);
        }
        self.retry = now + Duration::from_millis(50);
        Ok(open(instance))
    }
}
impl Native for Xbox {
    fn start(player: u8) -> Result<Self> {
        let identity = identity(player, session_id()?)?;
        let node = Node::create(player)?;
        let started = Instant::now();
        Ok(Self {
            device: None,
            node,
            identity,
            discovery: Discovery::new(started),
        })
    }
    fn ready(&mut self) -> Result<bool> {
        let Some(device) =
            self.discovery
                .probe(Instant::now(), &self.node.arrival, |instance| {
                    Device::open_for(xinput::HOST_INTERFACE_GUID, Some(instance)).ok()
                })?
        else {
            return Ok(false);
        };
        device.send(host::IOCTL_PLUG, &self.identity.to_bytes())?;
        self.device = Some(device);
        Ok(true)
    }
    fn write(&self, pad: Pad) -> Result<()> {
        self.device
            .as_ref()
            .context("unplugged")?
            .send(host::IOCTL_SUBMIT, &state(pad).to_bytes())
    }
    fn read(&self) -> Result<u16> {
        motors(
            &self
                .device
                .as_ref()
                .context("unplugged")?
                .call::<{ host::Feedback::LEN }>(host::IOCTL_FEEDBACK, &[])?,
        )
    }
}

// One backend per slot. Never plug both representations of the same controller.
pub(super) fn router() -> impl Driver {
    Router::<_, Xbox, _>::new(super::open)
}
struct Router<D, N, F> {
    open: F,
    legacy: RefCell<[Option<D>; 4]>,
    slots: RefCell<[Option<N>; 4]>,
}
impl<D: Driver, N: Native, F: Fn() -> Result<D>> Router<D, N, F> {
    fn new(open: F) -> Self {
        Self {
            open,
            legacy: RefCell::default(),
            slots: RefCell::default(),
        }
    }
    fn fallback(&self, id: u32, reason: &str) -> Result<()> {
        self.slots.borrow_mut()[id as usize] = None;
        log::warn!(target:crate::diagnostics::TARGET,"gamepad_slot={id} backend=vhf reason={reason}");
        if self.legacy.borrow()[id as usize].is_some() {
            return Ok(());
        }
        // Cleanup is per owning file object. Never share a handle between players.
        let dev = (self.open)()?;
        dev.create(id)?;
        self.legacy.borrow_mut()[id as usize] = Some(dev);
        Ok(())
    }
    fn vhf(&self, id: u32) -> Result<std::cell::Ref<'_, D>> {
        std::cell::Ref::filter_map(self.legacy.borrow(), |pads| pads[id as usize].as_ref())
            .ok()
            .context("missing HID pad")
    }
}
impl<D: Driver, N: Native, F: Fn() -> Result<D>> Driver for Router<D, N, F> {
    fn create(&self, id: u32) -> Result<()> {
        if self.legacy.borrow()[id as usize].is_some() || self.slots.borrow()[id as usize].is_some()
        {
            return Ok(());
        }
        match N::start(id as u8) {
            Ok(device) => {
                self.slots.borrow_mut()[id as usize] = Some(device);
                Ok(())
            }
            Err(_) => self.fallback(id, "enumeration"),
        }
    }
    fn ready(&self, id: u32) -> Result<bool> {
        let result = match &mut self.slots.borrow_mut()[id as usize] {
            Some(n) => n.ready(),
            None => return Ok(true),
        };
        match result {
            Ok(false) => Ok(false),
            Ok(true) => {
                log::info!(target:crate::diagnostics::TARGET,"gamepad_slot={id} backend=xinput");
                Ok(true)
            }
            Err(_) => self.fallback(id, "plug").map(|()| true),
        }
    }
    fn destroy(&self, id: u32) -> Result<()> {
        self.slots.borrow_mut()[id as usize] = None;
        if let Some(dev) = self.legacy.borrow_mut()[id as usize].take() {
            // 8.1.6 entry.rs calls on_file_cleanup on cleanup and close. It
            // drains and deletes every VHF target owned by this file object.
            // Close even on an IOCTL error, then let Slots enforce backoff.
            if let Err(error) = dev.destroy(id) {
                let code = error
                    .downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::raw_os_error);
                log::warn!(target:crate::diagnostics::TARGET,"gamepad_slot={id} cleanup=handle_close os_error={code:?}");
                return Err(error);
            }
        }
        Ok(())
    }
    fn submit(&self, id: u32, pad: Pad) -> Result<()> {
        let native = self.slots.borrow()[id as usize]
            .as_ref()
            .map(|n| n.write(pad));
        match native {
            Some(Ok(())) => return Ok(()),
            Some(Err(_)) => self.fallback(id, "submit")?,
            None => {}
        }
        self.vhf(id)?.submit(id, pad)
    }
    fn feedback(&self, id: u32, current: Pad) -> Result<Option<u16>> {
        let native = self.slots.borrow()[id as usize].as_ref().map(Native::read);
        match native {
            Some(Ok(level)) => Ok(Some(level)),
            Some(Err(_)) => {
                self.fallback(id, "feedback")?;
                self.vhf(id)?.submit(id, current)?;
                Ok(Some(0))
            }
            None => self.vhf(id)?.feedback(id, current),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Slots;
    use super::*;
    use std::cell::Cell;

    #[test]
    fn pnp_configuration_and_start_deadline() {
        for player in 0..4 {
            with_descriptor(player, |d| {
                assert_eq!(
                    d.CapabilityFlags,
                    (SWDeviceCapabilitiesSilentInstall | SWDeviceCapabilitiesDriverRequired) as u32
                );
                // SAFETY: descriptors are live for this call and these lengths include terminators.
                unsafe {
                    let hardware = wide(xinput::HARDWARE_ID);
                    assert_eq!(
                        std::slice::from_raw_parts(d.pszzHardwareIds, hardware.len()),
                        hardware
                    );
                    assert_eq!(*d.pszzHardwareIds.add(hardware.len()), 0);
                    let name = wide(&format!("EvoParseqPad{player}"));
                    assert_eq!(
                        std::slice::from_raw_parts(d.pszInstanceId, name.len()),
                        name
                    );
                    assert_eq!(
                        (*d.pContainerId).data1,
                        GUID::from_u128(xinput::container_id(player)).data1
                    );
                }
            });
        }
        let start = Instant::now();
        let mut d = Discovery::new(start);
        let arrival = Arrival::new();
        assert_eq!(d.probe(start, &arrival, |_| Some(1)).unwrap(), None);
        arrival.set(Some(wide("instance"))).unwrap();
        assert_eq!(d.probe(start, &arrival, |_| None::<u8>).unwrap(), None);
        assert_eq!(
            d.probe(start + Duration::from_millis(49), &arrival, |_| Some(2))
                .unwrap(),
            None
        );
        assert_eq!(
            d.probe(start + Duration::from_millis(50), &arrival, |id| {
                assert_eq!(id, wide("instance"));
                Some(3)
            })
            .unwrap(),
            Some(3)
        );
        assert!(d
            .probe(start + super::super::IDLE, &arrival, |_| Some(4))
            .is_err());
        let rejected = Arrival::new();
        rejected.set(None).unwrap();
        assert!(d.probe(start, &rejected, |_| Some(5)).is_err());
    }
    #[test]
    fn wire_contract() {
        assert!(session_id().is_ok());
        for (i, s) in [(0, 0), (1, u32::MAX), (4, 1)] {
            assert!(identity(i, s).is_err());
        }
        for player in 0..4 {
            let seat = identity(player, 11).unwrap();
            assert_eq!(host::PadIdentity::from_bytes(&seat.to_bytes()), Some(seat));
            assert_eq!(seat.session, Some(11));
        }
        let pad = Pad {
            buttons: 0xf3ff,
            triggers: [1, 255],
            axes: [i16::MIN, -53, 7, i16::MAX],
        };
        let wire = host::Submit::from_bytes(&state(pad).to_bytes()).unwrap();
        assert_eq!(wire.state.buttons, pad.buttons);
        assert_eq!(
            [wire.state.left_trigger, wire.state.right_trigger],
            pad.triggers
        );
        assert_eq!(
            [
                wire.state.left_x,
                wire.state.left_y,
                wire.state.right_x,
                wire.state.right_y
            ],
            pad.axes
        );
        assert_eq!(wire.battery.kind, wire::Battery::WIRED);
        let mut bytes = host::Feedback {
            large_motor: 21,
            small_motor: 52,
            ..Default::default()
        }
        .to_bytes();
        assert_eq!(motors(&bytes).unwrap().to_le_bytes(), [21, 52]);
        bytes[4] = 0;
        assert!(motors(&bytes).is_err());
        assert_eq!(motors(&host::Feedback::default().to_bytes()).unwrap(), 0);
    }

    #[test]
    fn callback_copies_only_successful_bounded_instance_ids() {
        for (status, id, valid) in [
            (0, Some(wide("SWD\\test")), true),
            (-1, None, false),
            (0, None, false),
            (0, Some(wide("")), false),
            (0, Some(vec![65; 200]), false),
        ] {
            let slot = Arrival::new();
            unsafe {
                arrived(
                    null_mut(),
                    status,
                    (&raw const slot).cast(),
                    id.as_ref().map_or(null(), |v| v.as_ptr()),
                )
            };
            assert_eq!(slot.into_inner().unwrap(), if valid { id } else { None });
        }
    }

    #[derive(Default, Clone)]
    struct Legacy(std::rc::Rc<RefCell<Vec<(u32, u16)>>>);
    impl Driver for Legacy {
        fn create(&self, id: u32) -> Result<()> {
            self.0.borrow_mut().push((id, 1));
            Ok(())
        }
        fn destroy(&self, id: u32) -> Result<()> {
            self.0.borrow_mut().push((id, 0));
            ensure!(id != 0, "fixture destroy failed");
            Ok(())
        }
        fn submit(&self, id: u32, pad: Pad) -> Result<()> {
            ensure!(pad.buttons != 98, "legacy unavailable");
            self.0.borrow_mut().push((id, pad.buttons));
            Ok(())
        }
        fn feedback(&self, id: u32, _current: Pad) -> Result<Option<u16>> {
            Ok(Some(10 + id as u16))
        }
    }
    struct TestPad {
        player: u8,
        starting: bool,
        last: Cell<u16>,
    }
    impl Native for TestPad {
        fn start(player: u8) -> Result<Self> {
            ensure!(player != 1, "no driver");
            Ok(Self {
                player,
                starting: true,
                last: Cell::default(),
            })
        }
        fn ready(&mut self) -> Result<bool> {
            ensure!(self.player != 2, "rejected");
            Ok(!std::mem::take(&mut self.starting))
        }
        fn write(&self, pad: Pad) -> Result<()> {
            ensure!(self.player != 3, "removed");
            self.last.set(pad.buttons);
            Ok(())
        }
        fn read(&self) -> Result<u16> {
            ensure!(self.last.get() < 98, "feedback failed");
            Ok(self.last.get())
        }
    }
    #[test]
    fn repeated_fallback_reuses_the_owned_handle() {
        let legacy = Legacy::default();
        let router = Router::<_, TestPad, _>::new(|| Ok(legacy.clone()));
        router.create(1).unwrap();
        router.fallback(1, "duplicate").unwrap();
        router.create(1).unwrap();
        router.destroy(1).unwrap();
        router.destroy(1).unwrap();
        assert_eq!(*legacy.0.borrow(), [(1, 1), (1, 0)]);
        assert!(router.vhf(1).is_err());
    }
    #[test]
    fn broken_fallback_releases_only_that_slot_and_does_not_skip_the_next() {
        let legacy = Legacy::default();
        let router = Router::<_, TestPad, _>::new(|| Ok(legacy.clone()));
        let mut slots = Slots::default();
        let mut pads = [None; 4];
        pads[0] = Some(Pad {
            buttons: 44,
            ..Default::default()
        });
        slots.sync(&router, pads).unwrap();
        slots.sync(&router, pads).unwrap();
        pads[0].as_mut().unwrap().buttons = 98;
        pads[1] = Some(Pad {
            buttons: 11,
            ..Default::default()
        });
        slots.sync(&router, pads).unwrap();
        assert_eq!(slots.motors, [0, 11, 0, 0]);
        assert!(slots.retry[0].is_some());
        assert!(router.legacy.borrow()[0].is_none());
        assert!(router.legacy.borrow()[1].is_some());
        slots.sync(&router, pads).unwrap();
        assert_eq!(*legacy.0.borrow(), [(0, 1), (0, 0), (1, 1), (1, 11)]);
        slots.sync(&router, [None; 4]).unwrap();
        assert!(router.legacy.borrow().iter().all(Option::is_none));
        assert!(slots.retry[0].is_some());
    }
    #[test]
    fn failed_feedback_stops_rumble_and_reapplies_the_current_state_once() {
        let legacy = Legacy::default();
        let router = Router::<_, TestPad, _>::new(|| Ok(legacy.clone()));
        let mut slots = Slots::default();
        let mut pads = [None; 4];
        pads[0] = Some(Pad {
            buttons: 44,
            ..Default::default()
        });
        slots.sync(&router, pads).unwrap();
        slots.sync(&router, pads).unwrap();
        assert_eq!(slots.motors[0], 44);
        pads[0].as_mut().unwrap().buttons = 99;
        slots.sync(&router, pads).unwrap();
        assert_eq!(slots.motors[0], 0);
        slots.sync(&router, pads).unwrap();
        assert_eq!(slots.motors[0], 10);
        assert_eq!(*legacy.0.borrow(), [(0, 1), (0, 99)]);
    }
    #[test]
    fn async_slots_are_isolated_and_never_replay_an_old_snapshot() {
        let legacy = Legacy::default();
        let router = Router::<_, TestPad, _>::new(|| Ok(legacy.clone()));
        let mut slots = Slots::default();
        let mut pads = [Some(Pad {
            buttons: 32,
            ..Default::default()
        }); 4];
        slots.sync(&router, pads).unwrap();
        assert_eq!(slots.motors, [0, 11, 12, 0]);
        pads[0].as_mut().unwrap().buttons = 64;
        slots.sync(&router, pads).unwrap();
        assert_eq!(slots.motors, [64, 11, 12, 13]);
        slots.sync(&router, [None; 4]).unwrap();
        assert_eq!(slots.motors, [0; 4]);
        assert_eq!(
            *legacy.0.borrow(),
            [
                (1, 1),
                (1, 32),
                (2, 1),
                (2, 32),
                (3, 1),
                (3, 32),
                (1, 0),
                (2, 0),
                (3, 0)
            ]
        );
        // Unplugging while PnP is pending must drop the pending node.
        pads[1..].fill(None);
        slots.sync(&router, pads).unwrap();
        slots.sync(&router, [None; 4]).unwrap();
        assert!(router.slots.borrow().iter().all(Option::is_none));
        assert_eq!(slots.starting, [false; 4]);
    }
}
