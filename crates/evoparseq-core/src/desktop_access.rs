//! Bind only a capture/input thread to the currently receiving desktop. This
//! never switches the visible desktop, edits its ACL or changes Windows policy.
#[cfg(any(feature = "devices", test))]
use anyhow::ensure;
use anyhow::Result;
use std::{marker::PhantomData, rc::Rc};
#[cfg(any(feature = "devices", test))]
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::{StationsAndDesktops::*, Threading::GetCurrentThreadId};
struct Opened(HDESK);
impl Drop for Opened {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseDesktop(self.0);
        }
    }
}
fn current() -> Result<Opened> {
    unsafe {
        Ok(Opened(OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(
                DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_CREATEWINDOW.0,
            ),
        )?))
    }
}
#[cfg(any(feature = "devices", test))]
fn name(desktop: HDESK) -> Result<Vec<u16>> {
    unsafe {
        let mut buffer = [0u16; 256];
        let mut bytes = 0;
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            Some(&mut bytes),
        )?;
        ensure!(
            bytes >= 2 && bytes as usize <= std::mem::size_of_val(&buffer),
            "Invalid desktop identity"
        );
        let length = buffer
            .iter()
            .position(|v| *v == 0)
            .ok_or_else(|| anyhow::anyhow!("Unterminated desktop identity"))?;
        Ok(buffer[..length].to_vec())
    }
}
pub(crate) struct Binding {
    previous: HDESK,
    opened: Opened,
    #[cfg(any(feature = "devices", test))]
    name: Vec<u16>,
    #[cfg(feature = "devices")]
    next_check: std::time::Instant,
    _thread: PhantomData<Rc<()>>,
}
impl Binding {
    pub(crate) fn attach() -> Result<Self> {
        unsafe {
            let previous = GetThreadDesktop(GetCurrentThreadId())?;
            let opened = current()?;
            #[cfg(any(feature = "devices", test))]
            let name = name(opened.0)?;
            SetThreadDesktop(opened.0)?;
            Ok(Self {
                previous,
                opened,
                #[cfg(any(feature = "devices", test))]
                name,
                #[cfg(feature = "devices")]
                next_check: std::time::Instant::now(),
                _thread: PhantomData,
            })
        }
    }
    /// Existing input retry/release policy reopens the seat on a desktop switch.
    /// Throttled independently of mouse-packet rate; no additional thread/timer.
    #[cfg(feature = "devices")]
    pub(crate) fn ensure_current(&mut self, force: bool) -> Result<bool> {
        let now = std::time::Instant::now();
        if !force && now < self.next_check {
            return Ok(false);
        }
        self.next_check = now + std::time::Duration::from_millis(100);
        let opened = current()?;
        let latest = name(opened.0)?;
        if latest == self.name {
            return Ok(false);
        }
        unsafe {
            SetThreadDesktop(opened.0)?;
        }
        self.opened = opened;
        self.name = latest;
        Ok(true)
    }
}
impl Drop for Binding {
    fn drop(&mut self) {
        unsafe {
            // Capture stores this field after all COM/GPU ownership. Input stores it
            // after keyboard/mouse ownership. Restore before closing the opened handle.
            if SetThreadDesktop(self.previous).is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"desktop_binding=restore_failed");
            }
            let _ = &self.opened;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_identity_uses_a_borrowed_thread_handle_without_capture_or_policy_changes() {
        let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.unwrap();
        assert!(!name(desktop).unwrap().is_empty());
        // A non-interactive CI runner may have no input desktop. Do not invent
        // access or relax a DACL. Exercise the supported result in either case.
        if let Ok(binding) = Binding::attach() {
            #[cfg(feature = "devices")]
            let mut binding = binding;
            #[cfg(feature = "devices")]
            {
                binding.ensure_current(false).unwrap();
                binding.ensure_current(false).unwrap();
            }
            assert_eq!(name(binding.opened.0).unwrap(), binding.name);
        }
        assert_eq!(
            unsafe { GetThreadDesktop(GetCurrentThreadId()) }.unwrap(),
            desktop
        );
    }
}
