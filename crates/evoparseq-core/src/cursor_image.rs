//! Bounded lossless cursor images. These are OS cursor bitmaps, never video pixels.
use crate::protocol::{newer, Channel, Header, MAX_PAYLOAD};
use anyhow::{ensure, Result};
pub const MAX_SIDE: usize = 256;
pub const MAX_BYTES: usize = 16 + MAX_SIDE * MAX_SIDE * 4 + MAX_SIDE * MAX_SIDE / 4;
pub const MAX_FRAGMENTS: usize = MAX_BYTES.div_ceil(544);
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u16,
    pub height: u16,
    pub hotspot: (u16, u16),
    /// Top-down premultiplied BGRA, or empty for a monochrome AND/XOR cursor.
    pub color: Vec<u8>,
    /// DWORD-aligned top-down AND mask; monochrome includes the XOR plane below it.
    pub mask: Vec<u8>,
}
impl Image {
    pub fn validate(&self) -> Result<()> {
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        ensure!(
            w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE,
            "cursor dimensions exceed bounds"
        );
        ensure!(
            usize::from(self.hotspot.0) < w && usize::from(self.hotspot.1) < h,
            "invalid cursor hotspot"
        );
        ensure!(
            self.color.is_empty() || self.color.len() == w * h * 4,
            "invalid cursor color plane"
        );
        ensure!(
            self.mask.len() == w.div_ceil(32) * 4 * h * if self.color.is_empty() { 2 } else { 1 },
            "invalid cursor mask"
        );
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut bytes = b"ECI1".to_vec();
        for value in [self.width, self.height, self.hotspot.0, self.hotspot.1] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&(self.color.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&self.color);
        bytes.extend_from_slice(&self.mask);
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            (16..=MAX_BYTES).contains(&bytes.len()) && &bytes[..4] == b"ECI1",
            "invalid cursor image"
        );
        let n = |i| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        let color = u32::from_be_bytes(bytes[12..16].try_into()?) as usize;
        ensure!(color <= bytes.len() - 16, "truncated cursor color");
        let image = Self {
            width: n(4),
            height: n(6),
            hotspot: (n(8), n(10)),
            color: bytes[16..16 + color].to_vec(),
            mask: bytes[16 + color..].to_vec(),
        };
        image.validate()?;
        Ok(image)
    }
}
#[derive(Default)]
pub struct Receiver {
    revision: Option<u32>,
    fragments: Vec<Option<Vec<u8>>>,
    bytes: usize,
    started: u64,
    completed: bool,
}
impl Receiver {
    pub fn push(&mut self, h: Header, payload: &[u8], now: u64) -> Result<Option<Image>> {
        ensure!(
            h.channel == Channel::Cursor
                && !h.keyframe
                && h.parts > 0
                && usize::from(h.parts) <= MAX_FRAGMENTS
                && h.part < h.parts
                && !payload.is_empty()
                && payload.len() <= MAX_PAYLOAD,
            "invalid cursor fragment"
        );
        if self
            .revision
            .is_some_and(|last| h.frame != last && !newer(h.frame, last))
        {
            return Ok(None);
        }
        if self.revision != Some(h.frame) || now.saturating_sub(self.started) >= 1_000_000 {
            self.revision = Some(h.frame);
            self.fragments = vec![None; h.parts as usize];
            self.bytes = 0;
            self.started = now;
            self.completed = false;
        }
        if self.completed {
            return Ok(None);
        }
        ensure!(
            self.fragments.len() == usize::from(h.parts),
            "cursor fragment count changed"
        );
        let slot = &mut self.fragments[h.part as usize];
        if slot.is_none() {
            ensure!(
                self.bytes + payload.len() <= MAX_BYTES,
                "cursor image exceeds limit"
            );
            self.bytes += payload.len();
            *slot = Some(payload.to_vec());
        }
        if self.fragments.iter().any(Option::is_none) {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(self.bytes);
        for fragment in &mut self.fragments {
            bytes.extend(fragment.take().unwrap());
        }
        self.completed = true;
        Ok(Some(Image::decode(&bytes)?))
    }
}
#[cfg(windows)]
#[path = "cursor_image_windows.rs"]
pub mod platform;
#[cfg(test)]
mod tests {
    use super::*;
    fn image() -> Image {
        Image {
            width: 3,
            height: 2,
            hotspot: (2, 1),
            color: vec![127; 24],
            mask: vec![0; 8],
        }
    }
    fn header(revision: u32, part: u16, parts: u16) -> Header {
        Header {
            channel: Channel::Cursor,
            keyframe: false,
            sequence: part.into(),
            frame: revision,
            part,
            parts,
            timestamp_us: 0,
            generation: 0,
            budget_10ms: 0,
        }
    }
    #[test]
    fn color_alpha_and_exact_monochrome_masks_roundtrip_with_hotspots() {
        let mut shape = image();
        assert_eq!(Image::decode(&shape.encode().unwrap()).unwrap(), shape);
        shape.color.clear();
        shape.mask = vec![0x80; 16];
        assert_eq!(Image::decode(&shape.encode().unwrap()).unwrap(), shape);
        for size in [(0, 2), (3, 0), (257, 2), (3, 257)] {
            let mut bad = image();
            bad.width = size.0;
            bad.height = size.1;
            assert!(bad.encode().is_err());
        }
        for hotspot in [(3, 0), (0, 2)] {
            let mut bad = image();
            bad.hotspot = hotspot;
            assert!(bad.validate().is_err());
        }
        let mut bad = image();
        bad.mask.pop();
        assert!(bad.validate().is_err());
        bad = image();
        bad.color.pop();
        assert!(bad.validate().is_err());
        for bytes in [&[][..], b"bad image", &vec![0; MAX_BYTES + 1]] {
            assert!(Image::decode(bytes).is_err());
        }
        let mut bytes = image().encode().unwrap();
        bytes[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(Image::decode(&bytes).is_err());
    }
    #[test]
    fn fragmented_loss_reorder_retries_new_shape_and_sequence_wrap_are_bounded() {
        let bytes = image().encode().unwrap();
        let half = bytes.len() / 2;
        let mut rx = Receiver::default();
        assert!(rx
            .push(header(u32::MAX, 1, 2), &bytes[half..], 0)
            .unwrap()
            .is_none());
        assert!(rx
            .push(header(u32::MAX, 1, 2), &bytes[half..], 1)
            .unwrap()
            .is_none());
        assert_eq!(
            rx.push(header(u32::MAX, 0, 2), &bytes[..half], 2).unwrap(),
            Some(image())
        );
        assert!(rx
            .push(header(u32::MAX, 0, 2), &bytes[..half], 3)
            .unwrap()
            .is_none());
        assert!(rx
            .push(header(0, 0, 2), &bytes[..half], 4)
            .unwrap()
            .is_none());
        assert!(rx
            .push(header(u32::MAX, 1, 2), &bytes[half..], 5)
            .unwrap()
            .is_none());
        assert!(rx.push(header(0, 1, 3), &bytes[half..], 6).is_err());
        assert!(rx
            .push(header(0, 1, 2), &bytes[half..], 1_000_005)
            .unwrap()
            .is_none());
        assert_eq!(
            rx.push(header(0, 0, 2), &bytes[..half], 1_000_006).unwrap(),
            Some(image())
        );
        for h in [
            header(1, 0, 0),
            header(1, 2, 2),
            header(1, 0, MAX_FRAGMENTS as u16 + 1),
        ] {
            assert!(rx.push(h, &bytes, 0).is_err());
        }
        assert!(rx.push(header(1, 0, 1), &[], 0).is_err());
        assert!(rx
            .push(header(1, 0, 1), &vec![0; MAX_PAYLOAD + 1], 0)
            .is_err());
    }
}
