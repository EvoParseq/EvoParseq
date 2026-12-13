//! QPC clock shared with WASAPI capture timestamps, in 100-nanosecond units.
use anyhow::{ensure, Result};
use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
pub fn from_ticks(ticks: i64) -> Result<u64> {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = if let Some(value) = FREQUENCY.get() {
        *value
    } else {
        let mut value = 0;
        unsafe {
            QueryPerformanceFrequency(&mut value)?;
        }
        ensure!(value > 0, "invalid performance clock frequency");
        *FREQUENCY.get_or_init(|| value)
    };
    ensure!(ticks >= 0, "invalid performance timestamp");
    Ok((ticks as u128 * 10_000_000 / frequency as u128).min(u64::MAX as u128) as u64)
}
pub fn now_100ns() -> Result<u64> {
    let mut ticks = 0;
    unsafe {
        QueryPerformanceCounter(&mut ticks)?;
    }
    from_ticks(ticks)
}
#[cfg(test)]
mod tests {
    #[test]
    fn qpc_conversion_is_monotonic_and_rejects_negative_timestamps() {
        assert!(super::from_ticks(-1).is_err());
        assert_eq!(super::from_ticks(0).unwrap(), 0);
        let a = super::now_100ns().unwrap();
        let b = super::now_100ns().unwrap();
        assert!(a > 0 && b >= a);
    }
}
