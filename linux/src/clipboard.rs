//! Explicit client paste and authenticated remote text. Native clipboard I/O
//! runs on the shared clipboard service's blocking workers, outside video.
use crate::gui::platform::Window;
use evoparseq_core::ClipboardDesktop;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU32, Ordering},
};
use wayland_client::Connection;

struct Portal {
    clipboard: Mutex<smithay_clipboard::Clipboard>,
    // Drop the clipboard worker before releasing its display.
    _connection: Connection,
    window: Weak<Window>,
    revision: AtomicU32,
}
pub fn attach(window: &Arc<Window>, connection: &Connection) {
    // SAFETY: the retained connection keeps wl_display live until the native
    // worker has shut down, including after cancellation of a blocking read.
    let clipboard =
        unsafe { smithay_clipboard::Clipboard::new(connection.backend().display_ptr().cast()) };
    let _ = window.panel.desktop.set(Arc::new(Portal {
        clipboard: Mutex::new(clipboard),
        _connection: connection.clone(),
        window: Arc::downgrade(window),
        revision: AtomicU32::new(0),
    }));
}
impl ClipboardDesktop for Portal {
    fn active(&self, owner: usize) -> bool {
        owner != 0
            && self.window.upgrade().is_some_and(|window| {
                window.controller_active()
                    && window
                        .panel
                        .stats
                        .lock()
                        .ok()
                        .is_some_and(|report| report.as_ref().is_some_and(|s| s.permissions[0]))
            })
    }
    fn sequence(&self) -> u32 {
        self.revision.load(Ordering::Acquire)
    }
    fn read(&self, owner: usize) -> Option<String> {
        let clipboard = self.clipboard.lock().ok()?;
        if !self.active(owner) {
            return None;
        }
        let text = clipboard.load().ok()?;
        (self.active(owner) && text.len() <= 32768).then_some(text)
    }
    fn write(&self, owner: usize, text: &str, expected: u32) -> Option<u32> {
        let clipboard = self.clipboard.lock().ok()?;
        if !self.active(owner) || self.sequence() != expected || text.len() > 32768 {
            return None;
        }
        clipboard.store(text.to_owned());
        Some(self.revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1))
    }
}
