//! Bind only a capture/input thread to the currently receiving desktop. This
//! never switches the visible desktop, edits its ACL or changes Windows policy.
use anyhow::ensure;
use anyhow::Result;
use std::{marker::PhantomData, rc::Rc};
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
const CAPTURE_ACCESS: DESKTOP_ACCESS_FLAGS =
    DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_CREATEWINDOW.0);
#[cfg(any(feature = "devices", test))]
const INPUT_ACCESS: DESKTOP_ACCESS_FLAGS =
    DESKTOP_ACCESS_FLAGS(CAPTURE_ACCESS.0 | DESKTOP_JOURNALPLAYBACK.0);
fn current(access: DESKTOP_ACCESS_FLAGS) -> Result<Opened> {
    unsafe {
        Ok(Opened(OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            access,
        )?))
    }
}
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
    #[cfg(any(feature = "devices", test))]
    access: DESKTOP_ACCESS_FLAGS,
    opened: Opened,
    name: Vec<u16>,
    next_check: std::time::Instant,
    _thread: PhantomData<Rc<()>>,
}
impl Binding {
    pub(crate) fn is_default(&self) -> bool {
        self.name.iter().copied().eq("Default".encode_utf16())
    }
    pub(crate) fn attach() -> Result<Self> {
        Self::with_access(CAPTURE_ACCESS)
    }
    #[cfg(feature = "devices")]
    pub(crate) fn input() -> Result<Self> {
        // SetThreadDesktop uses the granted mask for subsequent SendInput
        // calls too. Request playback, without recording, hooks, DACL writes
        // or switching the visible desktop. No journal hook is installed.
        Self::with_access(INPUT_ACCESS)
    }
    fn with_access(access: DESKTOP_ACCESS_FLAGS) -> Result<Self> {
        unsafe {
            let previous = GetThreadDesktop(GetCurrentThreadId())?;
            let opened = current(access)?;
            let name = name(opened.0)?;
            SetThreadDesktop(opened.0)?;
            Ok(Self {
                previous,
                #[cfg(any(feature = "devices", test))]
                access,
                opened,
                name,
                next_check: std::time::Instant::now(),
                _thread: PhantomData,
            })
        }
    }
    /// Capture must drop its old GPU/COM ownership before rebinding the thread.
    /// Check at most ten times per second, or immediately after a capture error.
    /// This does not switch the visible desktop or alter its security policy.
    pub(crate) fn capture_changed(&mut self, force: bool) -> Result<bool> {
        let now = std::time::Instant::now();
        if !force && now < self.next_check {
            return Ok(false);
        }
        self.next_check = now + std::time::Duration::from_millis(100);
        Ok(name(current(CAPTURE_ACCESS)?.0)? != self.name)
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
        let opened = current(self.access)?;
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
            assert_eq!(binding.access.0, CAPTURE_ACCESS.0);
            #[cfg(feature = "devices")]
            let mut binding = binding;
            #[cfg(feature = "devices")]
            {
                binding.ensure_current(false).unwrap();
                binding.ensure_current(false).unwrap();
            }
            let mut binding = binding;
            assert!(!binding.capture_changed(true).unwrap());
            // A new desktop name is detected without changing thread ownership.
            let original = binding.name.clone();
            binding.name = vec![1];
            assert!(binding.capture_changed(true).unwrap());
            assert!(
                !binding.capture_changed(false).unwrap(),
                "unchanged throttle deadline"
            );
            binding.name = original;
            assert_eq!(name(binding.opened.0).unwrap(), binding.name);
        }
        assert_eq!(
            unsafe { GetThreadDesktop(GetCurrentThreadId()) }.unwrap(),
            desktop
        );
    }
    #[test]
    fn input_binding_retains_playback_access_when_refreshing_the_desktop() {
        assert_eq!(CAPTURE_ACCESS.0 & DESKTOP_JOURNALPLAYBACK.0, 0);
        assert_ne!(INPUT_ACCESS.0 & DESKTOP_JOURNALPLAYBACK.0, 0);
        assert_eq!(
            INPUT_ACCESS.0
                & (DESKTOP_JOURNALRECORD.0 | DESKTOP_HOOKCONTROL.0 | DESKTOP_SWITCHDESKTOP.0),
            0
        );
        #[cfg(feature = "devices")]
        if let Ok(mut binding) = Binding::input() {
            let granted_request = binding.access.0;
            binding.ensure_current(true).unwrap();
            assert_eq!(binding.access.0, granted_request);
            assert_ne!(binding.access.0 & DESKTOP_JOURNALPLAYBACK.0, 0);
            assert_eq!(name(binding.opened.0).unwrap(), binding.name);
        }
    }
}
