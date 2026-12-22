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
    clipboard: smithay_clipboard::Clipboard,
    writer: Mutex<()>,
    // Drop the clipboard worker before releasing its display.
    _connection: Connection,
    window: Weak<Window>,
    revision: AtomicU32,
}
pub fn attach(window: &Arc<Window>, connection: &Connection) {
    window.panel.desktop.get_or_init(|| {
        // SAFETY: the retained connection keeps wl_display live until the native
        // worker has shut down, including after cancellation of a blocking read.
        let clipboard =
            unsafe { smithay_clipboard::Clipboard::new(connection.backend().display_ptr().cast()) };
        Arc::new(Portal {
            clipboard,
            writer: Mutex::new(()),
            _connection: connection.clone(),
            window: Arc::downgrade(window),
            revision: AtomicU32::new(0),
        })
    });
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
        let revision = self.sequence();
        if !self.active(owner) {
            return None;
        }
        let text = self.clipboard.load().ok()?;
        let _writer = self.writer.lock().ok()?;
        (self.sequence() == revision && self.active(owner) && text.len() <= 32768).then_some(text)
    }
    fn write(&self, owner: usize, text: &str, expected: u32) -> Option<u32> {
        let _writer = self.writer.lock().ok()?;
        if !self.active(owner) || text.len() > 32768 {
            return None;
        }
        // The worker acknowledges creation of the selection source, not compositor ownership.
        commit(&self.revision, expected, || {
            self.clipboard.store_checked(text.to_owned())
        })
    }
}

// All writers hold the writer mutex across validation and worker acknowledgement.
fn commit(revision: &AtomicU32, expected: u32, store: impl FnOnce() -> bool) -> Option<u32> {
    if revision.load(Ordering::Acquire) != expected || !store() {
        return None;
    }
    let next = expected.wrapping_add(1);
    revision
        .compare_exchange(expected, next, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| next)
}

#[test]
fn stale_writes_are_rejected_across_wraparound() {
    let revision = AtomicU32::new(u32::MAX);
    assert_eq!(commit(&revision, u32::MAX, || false), None);
    assert_eq!(commit(&revision, u32::MAX, || true), Some(0));
    assert_eq!(commit(&revision, u32::MAX, || panic!("stale write")), None);
    assert_eq!(commit(&revision, 0, || true), Some(1));
}
