//! The shared in-process protocol tests exercise both peers. Linux has no
//! capture device or Windows performance counter. Never access a real device
//! or advertise an active capture session from these test fixtures.
pub(crate) mod clock {
    use std::{sync::OnceLock, time::Instant};

    pub fn now_100ns() -> anyhow::Result<u64> {
        static START: OnceLock<Instant> = OnceLock::new();
        Ok(u64::try_from(
            START.get_or_init(Instant::now).elapsed().as_nanos() / 100,
        )?)
    }
}

pub(crate) mod sound {
    use std::sync::atomic::AtomicBool;
    pub struct Task {
        pub live: AtomicBool,
    }
    impl Task {
        pub fn capture(
            _: tokio::sync::mpsc::Sender<crate::audio::Packet>,
            _: crate::audio::Codec,
        ) -> Self {
            Self {
                live: AtomicBool::new(false),
            }
        }
    }
}
