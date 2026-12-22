//! Linux device adapter through the runtime's documented SDL2 controller API
//! (Freedesktop 25.08 supplies SDL2-compat/SDL3). No window/video subsystem,
//! gamepad mapping policy, transport, polling thread or bundled SDK here.
use crate::gamepad::{self, State};
use std::{
    ffi::c_void,
    ptr::NonNull,
    time::{Duration, Instant},
};
#[link(name = "SDL2")]
unsafe extern "C" {
    fn SDL_SetHint(name: *const std::ffi::c_char, value: *const std::ffi::c_char) -> i32;
    fn SDL_InitSubSystem(flags: u32) -> i32;
    fn SDL_QuitSubSystem(flags: u32);
    fn SDL_NumJoysticks() -> i32;
    fn SDL_IsGameController(index: i32) -> i32;
    fn SDL_GameControllerOpen(index: i32) -> *mut c_void;
    fn SDL_GameControllerClose(pad: *mut c_void);
    fn SDL_GameControllerGetAttached(pad: *mut c_void) -> i32;
    fn SDL_GameControllerGetJoystick(pad: *mut c_void) -> *mut c_void;
    fn SDL_JoystickInstanceID(joystick: *mut c_void) -> i32;
    fn SDL_JoystickGetDeviceInstanceID(index: i32) -> i32;
    fn SDL_GameControllerUpdate();
    fn SDL_GameControllerEventState(state: i32) -> i32;
    fn SDL_JoystickEventState(state: i32) -> i32;
    fn SDL_GameControllerGetAxis(pad: *mut c_void, axis: i32) -> i16;
    fn SDL_GameControllerGetButton(pad: *mut c_void, button: i32) -> u8;
    fn SDL_GameControllerRumble(pad: *mut c_void, low: u16, high: u16, duration: u32) -> i32;
}
const SUBSYSTEM: u32 = 0x2000;
struct Pad {
    raw: NonNull<c_void>,
    id: i32,
    motors: (u8, u8),
    renew: Instant,
}
impl Pad {
    fn rumble(&mut self, low: u8, high: u8, renew: bool) {
        if !renew && self.motors == (low, high) {
            return;
        }
        self.motors = (low, high);
        self.renew = Instant::now() + Duration::from_secs(30);
        // SDL caps effects at roughly 65 seconds. Renew a latched host level
        // through the existing poller, without another timer/thread.
        unsafe {
            SDL_GameControllerRumble(
                self.raw.as_ptr(),
                u16::from(low) * 257,
                u16::from(high) * 257,
                if low == 0 && high == 0 { 0 } else { 60_000 },
            );
        }
    }
}
impl Drop for Pad {
    fn drop(&mut self) {
        unsafe {
            SDL_GameControllerRumble(self.raw.as_ptr(), 0, 0, 0);
            SDL_GameControllerClose(self.raw.as_ptr());
        }
    }
}
pub struct Devices {
    pads: [Option<Pad>; 4],
    discovery: Instant,
    updated: Instant,
    observed: Option<(i32, usize, usize)>,
}
// Only allow-listed capability fields leave the sandbox metadata parser.
fn sandbox_info(text: &str) -> serde_json::Value {
    let mut group = "";
    let mut version = None;
    let mut input = None;
    let mut all = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            group = line;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match (group, key.trim()) {
            ("[Instance]", "flatpak-version")
                if !value.is_empty()
                    && value.len() <= 32
                    && value.bytes().all(|b| b.is_ascii_digit() || b == b'.') =>
            {
                version = Some(value)
            }
            ("[Context]", "devices") => {
                all.get_or_insert(false);
                for token in value.split(';').map(str::trim) {
                    match token {
                        "input" => input = Some(true),
                        "!input" => input = Some(false),
                        "all" => all = Some(true),
                        "!all" => all = Some(false),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    serde_json::json!({"flatpak_version":version,"input_permission":input.or(all)})
}
fn sandbox_event(info: std::io::Result<String>) -> Option<serde_json::Value> {
    match info {
        Ok(text) => Some(sandbox_info(&text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(
            serde_json::json!({"input_permission":null,"flatpak_version":null,"metadata_error":format!("{:?}",error.kind())}),
        ),
    }
}
#[test]
fn controller_metadata_distinguishes_denied_and_unknown_without_private_fields() {
    for (devices, expected) in [
        ("dri;", false),
        ("input;dri;", true),
        ("all;", true),
        ("notinput;", false),
        ("dri; input ;", true),
        ("all;!input;", false),
        ("!all;input;", true),
        ("input;\ndevices=dri;", true),
        ("input;\ndevices=!input;", false),
    ] {
        let text = format!(
            "[Application]\nname=PrivateName\n[Context]\ndevices={devices}\n[Instance]\nflatpak-version=1.14.6\napp-path=/PrivateName"
        );
        let value = sandbox_info(&text);
        assert_eq!(value["input_permission"], expected);
        assert_eq!(value["flatpak_version"], "1.14.6");
        assert!(!value.to_string().contains("PrivateName"));
    }
    assert!(sandbox_event(Err(std::io::ErrorKind::NotFound.into())).is_none());
    let missing = sandbox_event(Err(std::io::ErrorKind::PermissionDenied.into())).unwrap();
    assert!(missing["input_permission"].is_null());
    assert_eq!(missing["metadata_error"], "PermissionDenied");
    assert_eq!(
        sandbox_event(Ok("[Context]\ndevices=dri;".into())).unwrap()["input_permission"],
        false
    );
    assert!(sandbox_info("")["input_permission"].is_null());
    assert!(sandbox_info("[Instance]\nflatpak-version=PrivateName")["flatpak_version"].is_null());
}
impl Devices {
    pub fn new() -> anyhow::Result<Self> {
        if crate::event_log::enabled()
            && let Some(info) = sandbox_event(std::fs::read_to_string("/.flatpak-info"))
        {
            crate::event_log::record("INFO", "controller_sandbox", info);
        }
        // SDL owns no video window here. The controller poller gates every
        // read on the Wayland stream focus and the host input permission.
        // SAFETY: both NUL-terminated strings are static.
        unsafe {
            SDL_SetHint(
                c"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS".as_ptr(),
                c"1".as_ptr(),
            );
        }
        anyhow::ensure!(
            unsafe { SDL_InitSubSystem(SUBSYSTEM) } == 0,
            "Controller subsystem unavailable"
        );
        // State polling is owned by the common Poller. Do not accumulate SDL
        // button/axis events in a second, undrained application event queue.
        unsafe {
            SDL_GameControllerEventState(0);
            SDL_JoystickEventState(0);
        }
        let now = Instant::now();
        Ok(Self {
            pads: std::array::from_fn(|_| None),
            discovery: now,
            updated: now,
            observed: None,
        })
    }
    fn update(&mut self) {
        let now = Instant::now();
        if now >= self.updated {
            unsafe { SDL_GameControllerUpdate() };
            for pad in self.pads.iter_mut().flatten() {
                if pad.motors != (0, 0) && now >= pad.renew {
                    pad.rumble(pad.motors.0, pad.motors.1, true);
                }
            }
            self.updated = now + gamepad::POLL;
        }
        if now < self.discovery {
            return;
        }
        self.discovery = now + Duration::from_secs(1);
        let count = unsafe { SDL_NumJoysticks() };
        let mut mapped = 0;
        for index in 0..count.clamp(0, 64) {
            if unsafe { SDL_IsGameController(index) } == 0 {
                continue;
            }
            mapped += 1;
            let id = unsafe { SDL_JoystickGetDeviceInstanceID(index) };
            if id < 0 || self.pads.iter().flatten().any(|pad| pad.id == id) {
                continue;
            }
            let Some(slot) = self.pads.iter_mut().find(|pad| pad.is_none()) else {
                continue;
            };
            if let Some(raw) = NonNull::new(unsafe { SDL_GameControllerOpen(index) }) {
                let id =
                    unsafe { SDL_JoystickInstanceID(SDL_GameControllerGetJoystick(raw.as_ptr())) };
                *slot = Some(Pad {
                    raw,
                    id,
                    motors: (0, 0),
                    renew: now,
                });
            }
        }
        let opened = self.pads.iter().flatten().count();
        if self.observed.replace((count, mapped, opened)) != Some((count, mapped, opened))
            && crate::event_log::enabled()
        {
            crate::event_log::record(
                "INFO",
                "controller_discovery",
                serde_json::json!({
                    "joysticks":count,"mapped":mapped,"opened":opened,
                    "input_directory":std::path::Path::new("/dev/input").is_dir()
                }),
            );
        }
    }
}
impl Devices {
    pub fn read(&mut self, index: u32) -> Option<State> {
        let i = usize::try_from(index).ok().filter(|i| *i < 4)?;
        if self.pads[i]
            .as_ref()
            .is_some_and(|p| unsafe { SDL_GameControllerGetAttached(p.raw.as_ptr()) } == 0)
        {
            self.pads[i] = None;
            return None; // Shared manager observes unplug before reusing this slot.
        }
        self.update();
        let raw = self.pads[i].as_ref()?.raw.as_ptr();
        let axis = |id, flat, invert| {
            let v = unsafe { SDL_GameControllerGetAxis(raw, id) };
            let value = f32::from(v) / if v < 0 { 32768. } else { 32767. };
            gamepad::stick(if invert { -value } else { value }, flat)
        };
        let mut buttons = 0;
        for (button, mask) in [
            (0, 0x1000),
            (1, 0x2000),
            (2, 0x4000),
            (3, 0x8000),
            (4, 0x20),
            (5, 0x400),
            (6, 0x10),
            (7, 0x40),
            (8, 0x80),
            (9, 0x100),
            (10, 0x200),
            (11, 1),
            (12, 2),
            (13, 4),
            (14, 8),
        ] {
            if unsafe { SDL_GameControllerGetButton(raw, button) } != 0 {
                buttons |= mask
            }
        }
        Some(State {
            buttons,
            lx: axis(0, 7849. / 32767., false),
            ly: axis(1, 7849. / 32767., true),
            rx: axis(2, 8689. / 32767., false),
            ry: axis(3, 8689. / 32767., true),
            lt: gamepad::trigger(
                f32::from(unsafe { SDL_GameControllerGetAxis(raw, 4) }).max(0.) / 32767.,
                30. / 255.,
            ),
            rt: gamepad::trigger(
                f32::from(unsafe { SDL_GameControllerGetAxis(raw, 5) }).max(0.) / 32767.,
                30. / 255.,
            ),
        })
    }
}
impl Devices {
    pub fn rumble(&mut self, id: i32, low: u8, high: u8) {
        if let Some(pad) = usize::try_from(id)
            .ok()
            .and_then(|id| self.pads.get_mut(id))
            .and_then(Option::as_mut)
        {
            pad.rumble(low, high, false);
        }
    }
}
impl Drop for Devices {
    fn drop(&mut self) {
        for pad in &mut self.pads {
            *pad = None;
        }
        unsafe { SDL_QuitSubSystem(SUBSYSTEM) };
    }
}

#[test]
#[ignore = "Runs only on disposable Linux CI runners without physical controllers"]
fn isolated_linux_virtual_pad() {
    unsafe extern "C" {
        fn SDL_JoystickAttachVirtual(kind: i32, axes: i32, buttons: i32, hats: i32) -> i32;
        fn SDL_JoystickDetachVirtual(index: i32) -> i32;
        fn SDL_JoystickSetVirtualButton(joystick: *mut c_void, button: i32, value: u8) -> i32;
        fn SDL_JoystickSetVirtualAxis(joystick: *mut c_void, axis: i32, value: i16) -> i32;
    }
    let mut devices = Devices::new().unwrap();
    // SAFETY: SDL is initialized on this thread. Only operate on the virtual
    // joystick owned by the test. Its controller stays open until detachment.
    unsafe {
        assert_eq!(SDL_NumJoysticks(), 0);
        const GAME_CONTROLLER: i32 = 1;
        let index = SDL_JoystickAttachVirtual(GAME_CONTROLLER, 6, 15, 0);
        assert!(index >= 0);
        assert!(devices.read(4).is_none());
        assert!(devices.read(0).is_some());
        assert_eq!(devices.observed, Some((1, 1, 1)));
        let pad = devices.pads[0].as_ref().unwrap();
        assert_eq!(pad.id, SDL_JoystickGetDeviceInstanceID(index));
        let joystick = SDL_GameControllerGetJoystick(pad.raw.as_ptr());
        assert!(!joystick.is_null());
        assert_eq!(SDL_JoystickSetVirtualButton(joystick, 0, 1), 0);
        assert_eq!(SDL_JoystickSetVirtualAxis(joystick, 0, i16::MAX), 0);
        devices.updated = Instant::now();
        devices.discovery = Instant::now();
        let pressed = devices.read(0).unwrap();
        assert_eq!(pressed.buttons & 0x1000, 0x1000);
        assert!(pressed.lx > 0);
        devices.rumble(0, 10, 20);
        devices.rumble(0, 0, 0);
        assert_eq!(SDL_JoystickDetachVirtual(index), 0);
        assert!(devices.read(0).is_none());
        assert!(devices.pads[0].is_none());
    }
}
