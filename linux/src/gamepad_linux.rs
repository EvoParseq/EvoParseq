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
    fn SDL_ClearError();
    fn SDL_GetError() -> *const std::ffi::c_char;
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
    fn SDL_HapticOpenFromJoystick(joystick: *mut c_void) -> *mut c_void;
    fn SDL_HapticRumbleInit(haptic: *mut c_void) -> i32;
    fn SDL_HapticRumblePlay(haptic: *mut c_void, strength: f32, duration: u32) -> i32;
    fn SDL_HapticRumbleStop(haptic: *mut c_void) -> i32;
    fn SDL_HapticClose(haptic: *mut c_void);
    fn SDL_GameControllerHasRumble(pad: *mut c_void) -> i32;
    fn SDL_GameControllerRumble(pad: *mut c_void, low: u16, high: u16, duration: u32) -> i32;
}
const SUBSYSTEM: u32 = 0x2000;
const HAPTIC: u32 = 0x1000;
// Use finite effects so even a failed stop or a lost client cannot leave
// motors latched for a minute. Refresh via the existing controller poller.
const EFFECT_MS: u32 = 600;
type Outcome = Result<&'static str, &'static str>;
fn rumble_event(stop: bool, backend: Outcome) -> (&'static str, serde_json::Value) {
    let level = if backend.is_ok() { "INFO" } else { "WARN" };
    let details = serde_json::json!({
        "backend":backend.unwrap_or("rejected"),
        "operation":if stop {"stop"} else {"play"},
        "failure_stage":backend.err()
    });
    (level, details)
}
type Levels = (u8, u8);
#[derive(Default)]
struct Vibration {
    target: Levels,
    retry: Option<Instant>,
    failures: u8,
    reported: [Option<Outcome>; 2],
    last_error: Option<&'static str>,
}
impl Vibration {
    fn request(&mut self, levels: Levels, now: Instant) -> bool {
        if self.target == levels {
            return false;
        }
        self.target = levels;
        // A stop is always immediate. Coalesce changing levels during
        // a device error instead of retrying at input frequency.
        if levels == (0, 0) || self.retry.is_none() {
            self.failures = 0;
        }
        self.failures == 0 || self.due(now)
    }
    fn due(&self, now: Instant) -> bool {
        self.retry.is_some_and(|at| at <= now)
    }
    fn result(&mut self, now: Instant, backend: Outcome) {
        if backend.is_ok() {
            self.failures = 0;
            self.retry = (self.target != (0, 0)).then(|| now + Duration::from_millis(350));
        } else {
            self.failures = self.failures.saturating_add(1);
            // Short game pulses can end before a 125 ms retry. Use the
            // existing controller tick once, then back off and stop.
            self.retry = match self.failures {
                1 => Some(now + gamepad::POLL),
                2 => Some(now + Duration::from_millis(125)),
                _ => None,
            };
        }
        let stop = self.target == (0, 0);
        // A successful stop or a fallback effect is not proof that the
        // controller's play operation recovered.
        if !stop && backend == Ok("controller") {
            self.last_error = None;
        }

        // A successful stop says nothing about the previous play request.
        // Track the two outcomes independently to avoid logging every pulse.
        if self.reported[usize::from(stop)].replace(backend) != Some(backend)
            && crate::event_log::enabled()
        {
            let (level, details) = rumble_event(stop, backend);
            crate::event_log::record(level, "controller_rumble", details);
        }
    }
}
struct Pad {
    raw: NonNull<c_void>,
    id: i32,
    vibration: Vibration,
    haptic: Option<NonNull<c_void>>,
    haptic_available: bool,
}
// Both paths operate on the same SDL instance. Never probe another pad.
// If an established haptic handle fails, release it and try the controller
// immediately, so that a short pulse need not outlast the retry interval.
fn play_effect<H: Copy>(
    active: &mut Option<H>,
    stop: bool,
    mut controller: impl FnMut() -> bool,
    open: impl FnOnce() -> Result<H, &'static str>,
    play: impl FnOnce(H) -> bool,
    close: impl FnOnce(H),
) -> Outcome {
    let existing = active.is_some();
    let handle = if let Some(h) = *active {
        h
    } else {
        if controller() {
            return Ok("controller");
        }
        if stop {
            return Err("controller_stop");
        }
        open()?
    };
    if play(handle) {
        *active = Some(handle);
        return Ok("haptic");
    }
    *active = None;
    close(handle);
    if existing && controller() {
        return Ok("controller");
    }
    Err(if stop { "haptic_stop" } else { "haptic_play" })
}
// SDL errors can contain private paths or device names. Only report
// fixed categories and never copy the diagnostic text into the log.
fn error_kind(error: &[u8]) -> &'static str {
    let contains = |needle: &[u8]| {
        error
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    };
    if contains(b"permission denied") || contains(b"access denied") {
        "permission"
    } else if contains(b"not supported") || contains(b"unsupported") {
        "unsupported"
    } else if contains(b"busy") {
        "busy"
    } else if contains(b"no such device") || contains(b"disconnected") {
        "disconnected"
    } else {
        "unknown"
    }
}
fn report_controller_error(last: &mut Option<&'static str>, error: &[u8]) -> bool {
    let reason = error_kind(error);
    if last.replace(reason) == Some(reason) {
        return false;
    }
    crate::event_log::record(
        "WARN",
        "controller_rumble_error",
        serde_json::json!({"reason":reason}),
    );
    true
}
impl Pad {
    fn apply(&mut self, now: Instant) {
        let (low, high) = self.vibration.target;
        let stop = low == 0 && high == 0;
        let raw = self.raw.as_ptr();
        // SAFETY: this poller owns the controller and closes any associated
        // haptic handle before the joystick. No pointer outlives the pad.
        let backend = unsafe {
            play_effect(
                &mut self.haptic,
                stop,
                || {
                    let diagnose = !stop && crate::event_log::enabled();
                    if diagnose {
                        SDL_ClearError();
                    }
                    let ok = SDL_GameControllerRumble(
                        raw,
                        u16::from(low) * 257,
                        u16::from(high) * 257,
                        if stop { 0 } else { EFFECT_MS },
                    ) == 0;
                    if !ok && diagnose {
                        // SDL owns the thread-local string until the next SDL call.
                        let error = SDL_GetError();
                        let text = if error.is_null() {
                            &[][..]
                        } else {
                            std::ffi::CStr::from_ptr(error).to_bytes()
                        };
                        report_controller_error(&mut self.vibration.last_error, text);
                    }
                    ok
                },
                || {
                    if !self.haptic_available {
                        return Err("haptic_subsystem");
                    }
                    let joystick =
                        NonNull::new(SDL_GameControllerGetJoystick(raw)).ok_or("joystick")?;
                    let h = NonNull::new(SDL_HapticOpenFromJoystick(joystick.as_ptr()))
                        .ok_or("haptic_open")?;
                    if SDL_HapticRumbleInit(h.as_ptr()) != 0 {
                        SDL_HapticClose(h.as_ptr());
                        return Err("haptic_init");
                    }
                    Ok(h)
                },
                |h| {
                    let result = if stop {
                        SDL_HapticRumbleStop(h.as_ptr())
                    } else {
                        SDL_HapticRumblePlay(h.as_ptr(), f32::from(low.max(high)) / 255., EFFECT_MS)
                    };
                    result == 0
                },
                |h| {
                    SDL_HapticRumbleStop(h.as_ptr());
                    SDL_HapticClose(h.as_ptr());
                },
            )
        };
        self.vibration.result(now, backend);
    }
}
impl Drop for Pad {
    fn drop(&mut self) {
        // SAFETY: all handles are live, and are released in acquisition's
        // reverse order before the SDL subsystems shut down.
        unsafe {
            if let Some(h) = self.haptic.take() {
                SDL_HapticRumbleStop(h.as_ptr());
                SDL_HapticClose(h.as_ptr());
            }
            SDL_GameControllerRumble(self.raw.as_ptr(), 0, 0, 0);
            SDL_GameControllerClose(self.raw.as_ptr());
        }
    }
}
#[test]
fn rejected_play_is_distinct_from_an_accepted_stop_in_diagnostics() {
    let (level, failed) = rumble_event(false, Err("haptic_open"));
    assert_eq!(level, "WARN");
    assert_eq!(
        failed,
        serde_json::json!({
            "backend":"rejected","operation":"play","failure_stage":"haptic_open"
        })
    );
    let (level, stopped) = rumble_event(true, Ok("controller"));
    assert_eq!(level, "INFO");
    assert_eq!(
        stopped,
        serde_json::json!({
            "backend":"controller","operation":"stop","failure_stage":null
        })
    );
    let mut last = None;
    assert!(report_controller_error(
        &mut last,
        b"private path: permission denied"
    ));
    assert_eq!(last, Some("permission"));
    assert!(!report_controller_error(
        &mut last,
        b"different device: access denied"
    ));
    assert!(report_controller_error(&mut last, b""));
    assert_eq!(last, Some("unknown"));
}
#[test]
fn short_pulse_retries_on_poll_and_stop_cancels() {
    let mut v = Vibration::default();
    let t = Instant::now();
    assert!(v.request((255, 0), t));
    v.last_error = Some("busy");
    v.result(t, Err("haptic_open"));
    assert!(v.due(t + gamepad::POLL));
    assert!(v.request((0, 0), t));
    v.result(t, Ok("controller"));
    assert!(!v.due(t + gamepad::POLL));
    assert_eq!(v.reported[0], Some(Err("haptic_open")));
    assert_eq!(v.last_error, Some("busy"));
    assert!(v.request((255, 0), t));
    v.result(t, Ok("haptic"));
    assert_eq!(v.last_error, Some("busy"));
    v.result(t, Ok("controller"));
    assert_eq!(v.last_error, None);
}
#[test]
fn rumble_errors_only_expose_categories() {
    for (message, expected) in [
        ("path: Permission denied", "permission"),
        ("ACCESS DENIED", "permission"),
        ("Controller unsupported", "unsupported"),
        ("not supported", "unsupported"),
        ("device busy", "busy"),
        ("disconnected", "disconnected"),
        ("No such device", "disconnected"),
        ("Private device name", "unknown"),
    ] {
        assert_eq!(error_kind(message.as_bytes()), expected);
    }
}
#[test]
fn failed_haptic_is_closed_and_controller_retried_on_same_tick() {
    let mut h = None;
    let mut closed = None;
    assert_eq!(
        play_effect(&mut h, false, || false, || Ok(42), |_| true, |_| panic!()),
        Ok("haptic")
    );
    assert_eq!(h, Some(42));
    assert_eq!(
        play_effect(
            &mut h,
            false,
            || true,
            || panic!(),
            |_| false,
            |id| closed = Some(id)
        ),
        Ok("controller")
    );
    assert_eq!(closed, Some(42));
    assert_eq!(h, None);
    assert_eq!(
        play_effect(
            &mut h,
            true,
            || false,
            || panic!(),
            |_| panic!(),
            |_| panic!()
        ),
        Err("controller_stop")
    );
    assert_eq!(
        play_effect(
            &mut h,
            false,
            || false,
            || Err("haptic_open"),
            |_| panic!(),
            |_| panic!()
        ),
        Err("haptic_open")
    );
    assert_eq!(
        play_effect(
            &mut h,
            false,
            || false,
            || Ok(43),
            |_| false,
            |id| closed = Some(id)
        ),
        Err("haptic_play")
    );
    assert_eq!(closed, Some(43));
    assert_eq!(h, None);
    assert_eq!(
        play_effect(
            &mut h,
            false,
            || true,
            || panic!(),
            |_| panic!(),
            |_| panic!()
        ),
        Ok("controller")
    );
    h = Some(44);
    assert_eq!(
        play_effect(
            &mut h,
            true,
            || false,
            || panic!(),
            |_| false,
            |id| closed = Some(id)
        ),
        Err("haptic_stop")
    );
    assert_eq!(closed, Some(44));
    assert_eq!(h, None);
}
#[test]
fn rumble_retries_are_finite_and_stops_preempt_renewal() {
    let mut v = Vibration::default();
    let t = Instant::now();
    assert!(v.request((1, 2), t));
    v.result(t, Err("haptic_open"));
    assert!(!v.request((2, 3), t));
    assert!(!v.due(t));
    for n in 1..=2 {
        let at = t + Duration::from_millis(125 * n);
        assert!(v.due(at));
        v.result(at, Err("haptic_open"));
    }
    assert!(!v.due(t + Duration::from_secs(2)));
    assert!(!v.request((2, 3), t + Duration::from_secs(2)));
    assert!(v.request((5, 7), t + Duration::from_secs(2)));
    assert_eq!(v.failures, 0);
    assert!(v.request((0, 0), t));
    v.result(t, Ok("controller"));
    assert_eq!(
        v.reported,
        [Some(Err("haptic_open")), Some(Ok("controller"))]
    );
    assert!(v.request((1, 2), t));
    v.result(t, Ok("haptic"));
    assert_eq!(v.reported, [Some(Ok("haptic")), Some(Ok("controller"))]);
    assert!(!v.request((1, 2), t));
    assert!(v.due(t + Duration::from_millis(350)));
    assert!(v.request((0, 0), t));
    v.result(t, Ok("haptic"));
    assert!(!v.due(t + Duration::from_secs(1)));
}
pub struct Devices {
    pads: [Option<Pad>; 4],
    haptic_available: bool,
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
            haptic_available: unsafe { SDL_InitSubSystem(HAPTIC) == 0 },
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
                if pad.vibration.due(now) {
                    pad.apply(now);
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
                if crate::event_log::enabled() {
                    // SAFETY: raw was just opened and belongs to this poller.
                    let supported = unsafe { SDL_GameControllerHasRumble(raw.as_ptr()) } != 0;
                    crate::event_log::record(
                        "INFO",
                        "controller_rumble_capabilities",
                        serde_json::json!({"controller":supported,"haptic_subsystem":self.haptic_available}),
                    );
                }
                *slot = Some(Pad {
                    raw,
                    id,
                    haptic_available: self.haptic_available,
                    haptic: None,
                    vibration: Default::default(),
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
            let now = Instant::now();
            if pad.vibration.request((low, high), now) {
                pad.apply(now);
            }
        }
    }
}
impl Drop for Devices {
    fn drop(&mut self) {
        for pad in &mut self.pads {
            *pad = None;
        }
        unsafe {
            if self.haptic_available {
                SDL_QuitSubSystem(HAPTIC);
            }
            SDL_QuitSubSystem(SUBSYSTEM)
        };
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
