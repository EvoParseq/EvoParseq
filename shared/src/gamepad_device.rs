pub const PADS: usize = 4;
pub const POLL: std::time::Duration = std::time::Duration::from_millis(8);
pub const DISCOVERY: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub buttons: u16,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
    pub lt: u8,
    pub rt: u8,
}

/// Finite, clamped, rescaled dead zone; both platforms use the same rule.
pub fn stick(value: f32, flat: f32) -> i16 {
    if !value.is_finite() || !flat.is_finite() {
        return 0;
    }
    let flat = flat.clamp(0., 0.99);
    let v = value.clamp(-1., 1.);
    let v = v.signum() * ((v.abs() - flat).max(0.) / (1. - flat));
    (v * if v < 0. { 32768. } else { 32767. }).round() as i16
}
pub fn trigger(value: f32, flat: f32) -> u8 {
    if !value.is_finite() || !flat.is_finite() {
        return 0;
    }
    let flat = flat.clamp(0., 0.99);
    (((value.clamp(0., 1.) - flat).max(0.) / (1. - flat)) * 255.).round() as u8
}
