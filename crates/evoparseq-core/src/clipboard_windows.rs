//! Win32 adapter. Only the interactive Default desktop may exchange text.
use super::clipboard::MAX_TEXT;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::*,
    System::{DataExchange::*, Memory::*, StationsAndDesktops::*},
    UI::WindowsAndMessaging::*,
};
pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}
pub fn active(owner: usize) -> bool {
    unsafe {
        if owner != 0 && (GetForegroundWindow() != owner as HWND || IsIconic(owner as HWND) != 0) {
            return false;
        }
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            return false;
        }
        let mut name = [0u16; 64];
        let mut len = 0;
        let ok =
            GetUserObjectInformationW(desktop, UOI_NAME, name.as_mut_ptr().cast(), 128, &mut len);
        CloseDesktop(desktop);
        ok != 0
            && name
                .iter()
                .copied()
                .take_while(|v| *v != 0)
                .eq("Default".encode_utf16())
    }
}
struct Owner(HWND);
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}
fn open(owner: usize) -> Option<Clipboard> {
    unsafe {
        if !active(owner) {
            return None;
        }
        let hwnd = CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        );
        if hwnd.is_null() {
            return None;
        }
        let window = Owner(hwnd);
        if OpenClipboard(hwnd) == 0 {
            return None;
        }
        Some(Clipboard { _window: window })
    }
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
struct Clipboard {
    _window: Owner,
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}
struct Locked(HGLOBAL);
impl Drop for Locked {
    fn drop(&mut self) {
        unsafe {
            GlobalUnlock(self.0);
        }
    }
}
pub fn read_text(owner: usize) -> Option<String> {
    let _clipboard = open(owner)?;
    unsafe {
        if IsClipboardFormatAvailable(13) == 0 {
            return Some(String::new());
        }
        let handle = GetClipboardData(13); // CF_UNICODETEXT
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if !(2..=(MAX_TEXT + 1) * 2).contains(&size) || !size.is_multiple_of(2) {
            return None;
        }
        let ptr = GlobalLock(handle).cast::<u16>();
        if ptr.is_null() {
            return None;
        }
        let _locked = Locked(handle);
        // The clipboard is open, the handle locked, and its size bounded.
        let chars = std::slice::from_raw_parts(ptr, size / 2);
        let end = chars.iter().position(|c| *c == 0)?;
        String::from_utf16(&chars[..end]).ok()
    }
}
pub fn write_text(owner: usize, text: &str, expected: u32) -> bool {
    let Some(_clipboard) = open(owner) else {
        return false;
    };
    if sequence() != expected {
        return false;
    }
    let chars = wide(text);
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, chars.len() * 2);
        if handle.is_null() {
            return false;
        }
        let ptr = GlobalLock(handle).cast::<u16>();
        if ptr.is_null() {
            GlobalFree(handle);
            return false;
        }
        std::ptr::copy_nonoverlapping(chars.as_ptr(), ptr, chars.len());
        GlobalUnlock(handle);
        if EmptyClipboard() == 0 || SetClipboardData(13, handle).is_null() {
            GlobalFree(handle);
            return false;
        }
        // SetClipboardData transfers ownership to Windows on success.
        true
    }
}

#[derive(Clone, Copy)]
pub struct Windows;
impl crate::clipboard::Desktop for Windows {
    fn sequence(&self) -> u32 {
        sequence()
    }
    fn active(&self, owner: usize) -> bool {
        active(owner)
    }
    fn read(&self, owner: usize) -> Option<String> {
        read_text(owner)
    }
    fn write(&self, owner: usize, text: &str, expected: u32) -> Option<u32> {
        write_text(owner, text, expected).then(sequence)
    }
}
