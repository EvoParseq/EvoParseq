//! Stream-scoped, thread-affine display/system power request. No power-plan,
//! lock-screen, screen-saver or user sleep policy is changed.
use anyhow::{ensure, Result};
use std::{marker::PhantomData, rc::Rc};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    EXECUTION_STATE,
};
fn set(state: EXECUTION_STATE) -> EXECUTION_STATE {
    unsafe { SetThreadExecutionState(state) }
}
pub(crate) struct DisplayPower {
    previous: EXECUTION_STATE,
    set: fn(EXECUTION_STATE) -> EXECUTION_STATE,
    _thread: PhantomData<Rc<()>>,
}
impl DisplayPower {
    pub(crate) fn acquire() -> Result<Self> {
        Self::with(set)
    }
    fn with(set: fn(EXECUTION_STATE) -> EXECUTION_STATE) -> Result<Self> {
        let previous = set(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        ensure!(
            previous.0 != 0,
            "Windows rejected the stream display power request"
        );
        Ok(Self {
            previous,
            set,
            _thread: PhantomData,
        })
    }
}
impl Drop for DisplayPower {
    fn drop(&mut self) {
        // Restore this thread's pre-existing request, including nested guards.
        if (self.set)(self.previous | ES_CONTINUOUS).0 == 0 {
            log::warn!(target:crate::diagnostics::TARGET,"display_power=restore_failed");
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    thread_local! {
        static STATE: Cell<EXECUTION_STATE> = const { Cell::new(ES_CONTINUOUS) };
        static CALLS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    }
    fn fake(next: EXECUTION_STATE) -> EXECUTION_STATE {
        CALLS.with_borrow_mut(|calls| calls.push(next.0));
        STATE.with(|state| state.replace(next))
    }
    #[test]
    fn streaming_wakes_display_and_restores_nested_requests_on_exit_and_failure() {
        let original = ES_CONTINUOUS | ES_SYSTEM_REQUIRED;
        STATE.with(|state| state.set(original));
        CALLS.with_borrow_mut(Vec::clear);
        let active = ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED;
        let outer = DisplayPower::with(fake).unwrap();
        assert_eq!(STATE.with(Cell::get), active);
        {
            let _nested = DisplayPower::with(fake).unwrap();
        }
        assert_eq!(STATE.with(Cell::get), active);
        drop(outer);
        assert_eq!(STATE.with(Cell::get), original);
        assert_eq!(
            CALLS.with_borrow(Clone::clone),
            [active.0, active.0, active.0, original.0]
        );
        let failed_open = || -> Result<()> {
            let _guard = DisplayPower::with(fake)?;
            anyhow::bail!("isolated VDD initialization failure")
        };
        assert!(failed_open().is_err());
        assert_eq!(STATE.with(Cell::get), original);
        let before = CALLS.with_borrow(Vec::len);
        assert!(DisplayPower::with(|_| EXECUTION_STATE(0)).is_err());
        assert_eq!(CALLS.with_borrow(Vec::len), before);
        // Exercise failed cleanup without changing actual machine power state.
        let guard = DisplayPower::with(fake).unwrap();
        STATE.with(|state| state.set(EXECUTION_STATE(0)));
        drop(guard);
        assert_eq!(STATE.with(Cell::get), original);
    }
}
