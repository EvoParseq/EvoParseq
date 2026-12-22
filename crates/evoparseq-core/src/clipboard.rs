//! Explicit paste barrier and bounded reliable text on the authenticated session.
use crate::{
    control::{Panel, QueuedState},
    protocol::{newer, Channel},
};
use std::{
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Notify};
pub const MAX_TEXT: usize = 32768;
const CHUNK: usize = 512;
const CTRL: usize = 29;
const V: usize = 47;
#[derive(Default)]
pub(crate) struct Commands {
    pub owner: AtomicUsize,
    epoch: AtomicU64,
    paste: AtomicU64,
    wake: Notify,
}
impl Commands {
    pub fn cancel(&self) {
        self.epoch.fetch_add(1, SeqCst);
        self.paste.store(0, SeqCst);
        self.wake.notify_one();
    }
}
impl Panel {
    pub fn clipboard_window(&self, hwnd: usize) {
        self.clipboard.owner.store(hwnd, SeqCst);
    }
    pub fn clipboard_key(&self, hwnd: usize, key: usize, down: bool, repeat: bool) -> bool {
        let s = self.state();
        if key != V
            || !down
            || !(s.pressed(CTRL) || s.pressed(157))
            || s.pressed(56)
            || s.pressed(184)
            || s.input == 0
        {
            return false;
        }
        if !repeat {
            self.clipboard_window(hwnd);
            let id = self.clipboard.epoch.fetch_add(1, SeqCst) + 1;
            self.clipboard.paste.store(id, SeqCst);
            self.clipboard.wake.notify_one();
        }
        true
    }
    fn finish_paste(&self, id: u64) {
        if id == 0
            || self
                .clipboard
                .paste
                .compare_exchange(id, 0, SeqCst, SeqCst)
                .is_err()
        {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        let (state, q) = &mut *guard;
        if state.input == 0 || q.len() > 60 || self.clipboard.epoch.load(SeqCst) != id {
            return;
        }
        let mut chord = *state;
        if !chord.pressed(157) {
            chord.key(CTRL, true);
        }
        q.push_back(QueuedState::new(chord, true));
        chord.key(V, true);
        q.push_back(QueuedState::new(chord, true));
        q.push_back(QueuedState::new(*state, true));
        self.wake.notify_one();
    }
}
struct Transfer {
    id: u32,
    bytes: Vec<u8>,
    missing: u64,
    round: u64,
    until: Instant,
    retry: Instant,
    paste: u64,
}
fn mask(size: usize) -> u64 {
    u64::MAX >> (64 - size.div_ceil(CHUNK))
}
impl Transfer {
    fn new(id: u32, text: String, now: Instant, paste: u64) -> Option<Self> {
        if text.is_empty() || text.len() > MAX_TEXT || text.contains('\0') {
            return None;
        }
        Some(Self {
            id,
            missing: mask(text.len()),
            round: 0,
            bytes: text.into_bytes(),
            until: now + Duration::from_secs(3),
            retry: now,
            paste,
        })
    }
    fn packet(&mut self, now: Instant) -> Option<Vec<u8>> {
        if self.round == 0 && now >= self.retry {
            self.round = self.missing;
            self.retry = now + Duration::from_millis(160);
        }
        if self.round == 0 {
            return None;
        }
        let n = self.round.trailing_zeros() as usize;
        self.round &= self.round - 1;
        let mut out = vec![1, n as u8];
        out.extend_from_slice(&(self.bytes.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.bytes[n * CHUNK..self.bytes.len().min((n + 1) * CHUNK)]);
        Some(out)
    }
    fn ack(&mut self, bits: u64) {
        self.missing &= !bits;
        self.round &= self.missing;
    }
}
#[derive(Default)]
struct Inbox {
    last: Option<u32>,
    bytes: Vec<u8>,
    received: u64,
    done: bool,
}
impl Inbox {
    fn accept(&mut self, id: u32, data: &[u8]) -> Option<(u64, Option<String>)> {
        if data.len() < 5 || data[0] != 1 {
            return None;
        }
        let part = data[1] as usize;
        let size = u16::from_be_bytes([data[2], data[3]]) as usize;
        let start = part * CHUNK;
        if size > MAX_TEXT || start >= size || data.len() - 4 != (size - start).min(CHUNK) {
            return None;
        }
        if self.last != Some(id) {
            if self.last.is_some_and(|last| !newer(id, last)) {
                return None;
            }
            *self = Self {
                last: Some(id),
                bytes: vec![0; size],
                ..Default::default()
            };
        }
        if self.done {
            return Some((u64::MAX, None));
        }
        if self.bytes.len() != size {
            return None;
        }
        self.bytes[start..start + data.len() - 4].copy_from_slice(&data[4..]);
        self.received |= 1 << part;
        if self.received != mask(size) {
            return Some((self.received, None));
        }
        let value = std::str::from_utf8(&self.bytes).ok()?;
        if value.contains('\0') {
            return None;
        }
        Some((0, Some(value.to_owned())))
    }
    fn applied(&mut self) {
        self.done = true;
        self.bytes.clear();
    }
}

pub type Packet = (u32, Vec<u8>);
pub fn queue() -> (mpsc::Sender<Packet>, mpsc::Receiver<Packet>) {
    mpsc::channel(16)
}
pub async fn run(
    conn: &dtls::conn::DTLSConn,
    panel: Option<Arc<Panel>>,
    incoming: mpsc::Receiver<Packet>,
    host: bool,
    allowed: bool,
) {
    if !allowed || (!host && panel.is_none()) {
        return std::future::pending().await;
    }
    #[cfg(windows)]
    exchange(
        conn,
        panel,
        incoming,
        host,
        crate::clipboard_windows::Windows,
    )
    .await;
    #[cfg(target_os = "linux")]
    {
        let Some(desktop) = panel
            .as_ref()
            .and_then(|panel| panel.desktop.get())
            .cloned()
        else {
            return std::future::pending().await;
        };
        exchange(conn, panel, incoming, host, desktop).await;
    }
}
pub trait Desktop: Send + 'static {
    fn active(&self, owner: usize) -> bool;
    fn sequence(&self) -> u32;
    fn read(&self, owner: usize) -> Option<String>;
    fn write(&self, owner: usize, text: &str, expected: u32) -> Option<u32>;
}
#[cfg(target_os = "linux")]
impl Desktop for Arc<dyn Desktop + Sync> {
    fn active(&self, owner: usize) -> bool {
        self.as_ref().active(owner)
    }
    fn sequence(&self) -> u32 {
        self.as_ref().sequence()
    }
    fn read(&self, owner: usize) -> Option<String> {
        self.as_ref().read(owner)
    }
    fn write(&self, owner: usize, text: &str, expected: u32) -> Option<u32> {
        self.as_ref().write(owner, text, expected)
    }
}
pub(crate) async fn exchange(
    conn: &dtls::conn::DTLSConn,
    panel: Option<Arc<Panel>>,
    mut incoming: mpsc::Receiver<Packet>,
    host: bool,
    desktop: impl Desktop + Clone,
) {
    let fallback = Commands::default();
    let cmd = panel.as_ref().map_or(&fallback, |p| &p.clipboard);
    let mut serial = 0u32;
    let mut inbox = Inbox::default();
    let mut tx: Option<Transfer> = None;
    let mut seen = desktop.sequence();
    let mut pulse = Instant::now();
    let mut lease = Instant::now();
    let mut enabled = false;
    let mut epoch = 0;
    let mut check = Instant::now();
    let mut read_failures = 0u8;
    loop {
        let delay = if tx.is_some() { 4 } else { 60 };
        let packet = tokio::select! {
        Some(p)=incoming.recv()=>Some(p),
        _=cmd.wake.notified()=>None,
        _=tokio::time::sleep(Duration::from_millis(delay))=>None,
        };
        let now = Instant::now();
        let owner = cmd.owner.load(SeqCst);
        if host && packet.as_ref().is_some_and(|(_, b)| b.as_slice() == [0]) {
            if !enabled {
                check = now;
            }
            lease = now + Duration::from_secs(2);
        }
        let paste = cmd.paste.load(SeqCst);
        let revision = cmd.epoch.load(SeqCst);
        if now >= check || epoch != revision {
            check = now + Duration::from_millis(60);
            let active = if host {
                now < lease
            } else {
                owner != 0 && panel.as_ref().is_some_and(|p| p.state().input != 0)
            };
            let active = active && desktop.active(owner);
            if !active || epoch != revision {
                if !active && paste != 0 {
                    let _ = cmd.paste.compare_exchange(paste, 0, SeqCst, SeqCst);
                }
                tx = None;
                inbox = Inbox::default();
                epoch = revision;
            }
            if host && !enabled && active {
                seen = desktop.sequence();
            }
            enabled = active;
            if !enabled {
                continue;
            }
            if !host && now >= pulse {
                pulse = now + Duration::from_millis(500);
                let _ = crate::services::send(conn, Channel::Clipboard, 0, &[0]).await;
            }
            let seq = desktop.sequence();
            if seq != seen || (paste != 0 && tx.as_ref().is_none_or(|t| t.paste != paste)) {
                tx = None;
                let reader = desktop.clone();
                if let Ok(Some(value)) =
                    tokio::task::spawn_blocking(move || reader.read(owner)).await
                {
                    if seq != desktop.sequence()
                        || !desktop.active(owner)
                        || epoch != cmd.epoch.load(SeqCst)
                    {
                        continue;
                    }
                    read_failures = 0;
                    serial = serial.wrapping_add(1);
                    tx = Transfer::new(serial, value, now, paste);
                    seen = seq;
                    if tx.is_none() && paste != 0 {
                        let _ = cmd.paste.compare_exchange(paste, 0, SeqCst, SeqCst);
                    }
                } else {
                    read_failures += 1;
                    if read_failures >= 5 {
                        read_failures = 0;
                        seen = seq;
                        let _ = cmd.paste.compare_exchange(paste, 0, SeqCst, SeqCst);
                    }
                }
            }
        }
        if !enabled {
            continue;
        }
        if let Some((id, data)) = packet {
            if data.len() == 9 && data[0] == 2 {
                if let Some(t) = tx.as_mut().filter(|t| t.id == id) {
                    t.ack(u64::from_be_bytes(data[1..].try_into().unwrap()));
                    if t.missing == 0 {
                        if let Some(p) = &panel {
                            if desktop.active(owner) && desktop.sequence() == seen {
                                p.finish_paste(t.paste);
                            }
                        }
                        tx = None;
                    }
                }
            } else if let Some((mut bits, value)) = inbox.accept(id, &data) {
                if let Some(value) = value {
                    if (!host && tx.is_some()) || !desktop.active(owner) {
                        continue;
                    }
                    let expected = seen;
                    let writer = desktop.clone();
                    let result =
                        tokio::task::spawn_blocking(move || writer.write(owner, &value, expected))
                            .await;
                    let Ok(Some(written)) = result else { continue };
                    tx = None;
                    seen = written;
                    inbox.applied();
                    bits = u64::MAX;
                }
                let mut ack = [2; 9];
                ack[1..].copy_from_slice(&bits.to_be_bytes());
                let _ = crate::services::send(conn, Channel::Clipboard, id, &ack).await;
            }
        }
        if let Some(t) = &mut tx {
            if now >= t.until {
                let _ = cmd.paste.compare_exchange(t.paste, 0, SeqCst, SeqCst);
                tx = None;
            } else if let Some(bytes) = t.packet(now) {
                let _ = crate::services::send(conn, Channel::Clipboard, t.id, &bytes).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selective_retry_and_final_ack_survive_reordering_and_loss() {
        let now = Instant::now();
        let mut inbox = Inbox::default();
        for (id, value) in [
            (u32::MAX, "a".repeat(511) + "ő🖥️\r\n"),
            (0, "x".repeat(MAX_TEXT)),
        ] {
            let mut t = Transfer::new(id, value.clone(), now, 1).unwrap();
            let mut packets = Vec::new();
            while let Some(packet) = t.packet(now) {
                assert!(packet.len() + crate::protocol::HEADER <= 576);
                packets.push(packet)
            }
            for packet in packets.iter().skip(1).rev() {
                let (bits, text) = inbox.accept(id, packet).unwrap();
                assert!(text.is_none());
                t.ack(bits);
            }
            assert_eq!(t.missing, 1);
            assert!(t.packet(now).is_none());
            let retry = t.packet(now + Duration::from_millis(170)).unwrap();
            assert_eq!(retry, packets[0]);
            assert_eq!(inbox.accept(id, &retry), Some((0, Some(value))));
            inbox.applied();
            assert_eq!(inbox.accept(id, &retry), Some((u64::MAX, None)));
            t.ack(u64::MAX);
            assert_eq!(t.missing, 0);
        }
        assert!(inbox.accept(u32::MAX, &[1, 0, 0, 1, 65]).is_none());
    }
    #[test]
    fn invalid_fragments_and_non_text_never_apply() {
        for text in [String::new(), "x".repeat(MAX_TEXT + 1), "a\0b".into()] {
            assert!(Transfer::new(1, text, Instant::now(), 0).is_none())
        }
        for packet in [
            &[][..],
            &[1, 1, 0, 1, 0],
            &[1, 0, 0, 1, 255],
            &[1, 0, 0, 1, 0],
            &[1, 0, 255, 255, 1],
            &[1, 0, 0, 2, 1],
        ] {
            assert!(Inbox::default().accept(1, packet).is_none())
        }
    }
    #[test]
    fn paste_is_single_use_and_canceled_on_focus_loss() {
        let p = Panel::default();
        p.change(|s| {
            s.input = 3;
            s.key(CTRL, true)
        });
        assert!(p.clipboard_key(1, V, true, false));
        let id = p.clipboard.paste.load(SeqCst);
        assert!(p.clipboard_key(1, V, true, true));
        p.release();
        p.finish_paste(id);
        assert!(p.inner.lock().unwrap().1.is_empty());
        p.change(|s| s.key(CTRL, true));
        assert!(p.clipboard_key(1, V, true, false));
        let id = p.clipboard.paste.load(SeqCst);
        p.change(|s| s.key(CTRL, false));
        p.finish_paste(id);
        p.finish_paste(id);
        let inner = p.inner.lock().unwrap();
        assert_eq!(
            inner
                .1
                .iter()
                .filter(|s| s.state.pressed(V) && s.state.pressed(CTRL))
                .count(),
            1
        );
        assert!(!inner.1.back().unwrap().state.pressed(V));
    }
}
