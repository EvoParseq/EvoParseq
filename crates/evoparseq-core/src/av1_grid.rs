//! AV1 low-overhead streams: sequence and uncompressed frame header fields
//! through tile_info. No entropy decoding or picture storage.
//! https://aomediacodec.github.io/av1-spec/
use anyhow::{ensure, Context, Result};

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}
impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.data.len() * 8).then_some(())
    }
    fn read(&mut self, n: usize) -> Option<usize> {
        if n > 16 {
            return None;
        }
        let start = self.pos;
        self.skip(n)?;
        let mut v = 0;
        for i in start..self.pos {
            v = (v << 1) | usize::from((self.data[i / 8] >> (7 - i % 8)) & 1);
        }
        Some(v)
    }
    fn bit(&mut self) -> Option<bool> {
        Some(self.read(1)? != 0)
    }
    fn ns(&mut self, n: usize) -> Option<usize> {
        if n == 0 {
            return None;
        }
        let width = n.ilog2() as usize;
        let cutoff = (2 << width) - n;
        let v = self.read(width)?;
        if v < cutoff {
            Some(v)
        } else {
            Some(2 * v - cutoff + self.read(1)?)
        }
    }
    fn choice(&mut self) -> Option<Option<bool>> {
        if self.bit()? {
            Some(None)
        } else {
            Some(Some(self.bit()?))
        }
    }
    fn resolve(&mut self, choice: Option<bool>) -> Option<bool> {
        choice.or_else(|| self.bit())
    }
}
#[derive(Clone, Copy)]
pub(crate) struct Sequence {
    width_bits: usize,
    height_bits: usize,
    pub(super) maximum: (usize, usize),
    delta: usize,
    id: usize,
    sb: usize,
    hint: usize,
    ref_mvs: bool,
    screen: Option<bool>,
    integer: Option<bool>,
    superres: bool,
}
impl Sequence {
    pub(crate) fn read(data: &[u8]) -> Option<Self> {
        let mut b = Bits::new(data);
        b.skip(4)?;
        if b.bit()? {
            return None;
        }
        if b.bit()? {
            b.skip(64)?;
            if b.bit()? {
                let mut zeros = 0;
                while !b.bit()? {
                    zeros += 1;
                    if zeros >= 32 {
                        return None;
                    }
                }
                b.skip(zeros)?;
            }
            // Decoder-model operating points require per-layer removal times.
            if b.bit()? {
                return None;
            }
        }
        let delay = b.bit()?;
        for _ in 0..=b.read(5)? {
            b.skip(12)?;
            if b.read(5)? > 7 {
                b.skip(1)?;
            }
            if delay && b.bit()? {
                b.skip(4)?;
            }
        }
        let width_bits = b.read(4)? + 1;
        let height_bits = b.read(4)? + 1;
        let maximum = (b.read(width_bits)? + 1, b.read(height_bits)? + 1);
        let (delta, id) = if b.bit()? {
            let d = b.read(4)? + 2;
            (d, d + b.read(3)? + 1)
        } else {
            (0, 0)
        };
        let sb = if b.bit()? { 128 } else { 64 };
        b.skip(6)?;
        let ordered = b.bit()?;
        let ref_mvs = if ordered {
            b.skip(1)?;
            b.bit()?
        } else {
            false
        };
        let screen = b.choice()?;
        let integer = if screen == Some(false) {
            None
        } else {
            b.choice()?
        };
        let hint = if ordered { b.read(3)? + 1 } else { 0 };
        Some(Self {
            width_bits,
            height_bits,
            maximum,
            delta,
            id,
            sb,
            hint,
            ref_mvs,
            screen,
            integer,
            superres: b.bit()?,
        })
    }
    pub(crate) fn grid(self, data: &[u8]) -> Option<Grid> {
        let mut b = Bits::new(data);
        if b.bit()? {
            return None;
        }
        let kind = b.read(2)?;
        let intra = kind == 0 || kind == 2;
        let show = b.bit()?;
        if !show {
            b.skip(1)?;
        }
        let refresh_all = kind == 3 || (kind == 0 && show);
        let resilient = refresh_all || b.bit()?;
        let no_update = b.bit()?;
        let screen = b.resolve(self.screen)?;
        let integer = screen && b.resolve(self.integer)?;
        b.skip(self.id)?;
        let resize = kind == 3 || b.bit()?;
        b.skip(self.hint)?;
        if !intra && !resilient {
            b.skip(3)?;
        }
        let refresh = if refresh_all { 255 } else { b.read(8)? };
        if (!intra || refresh != 255) && resilient {
            b.skip(8 * self.hint)?;
        }
        if !intra {
            let short = self.hint > 0 && b.bit()?;
            if short {
                b.skip(6)?;
            }
            b.skip(7 * (self.delta + if short { 0 } else { 3 }))?;
            // A reference-derived size must not be guessed from the requested
            // desktop size. Leave these streams to the structural checks.
            if resize && !resilient && b.read(7)? != 0 {
                return None;
            }
        }
        let (upscaled, height) = if resize {
            (b.read(self.width_bits)? + 1, b.read(self.height_bits)? + 1)
        } else {
            self.maximum
        };
        let width = if self.superres && b.bit()? {
            let denom = b.read(3)? + 9;
            (8 * upscaled + denom / 2) / denom
        } else {
            upscaled
        };
        if b.bit()? {
            b.skip(32)?;
        }
        if intra {
            if screen && width == upscaled {
                b.skip(1)?;
            }
        } else {
            if !integer {
                b.skip(1)?;
            }
            if !b.bit()? {
                b.skip(2)?;
            }
            b.skip(1)?;
            if !resilient && self.ref_mvs {
                b.skip(1)?;
            }
        }
        if !no_update {
            b.skip(1)?;
        }
        Grid::read(&mut b, width, height, self.sb)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Grid {
    count: usize,
    bits: usize,
    size_bytes: usize,
}
fn ceil_log(n: usize) -> usize {
    (usize::BITS - (n - 1).leading_zeros()) as usize
}
fn uniform(b: &mut Bits<'_>, total: usize, min: usize) -> Option<(usize, usize)> {
    let max = ceil_log(total.min(64));
    if min > max {
        return None;
    }
    let mut log = min;
    while log < max && b.bit()? {
        log += 1;
    }
    Some((total.div_ceil(total.div_ceil(1 << log)), log))
}
fn explicit(b: &mut Bits<'_>, mut left: usize, max: usize) -> Option<(usize, usize)> {
    let mut count = 0;
    let mut largest = 0;
    while left > 0 {
        if count >= 64 {
            return None;
        }
        let size = b.ns(left.min(max))? + 1;
        largest = largest.max(size);
        left -= size;
        count += 1;
    }
    Some((count, largest))
}
impl Grid {
    fn read(b: &mut Bits<'_>, width: usize, height: usize, sb: usize) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let x = width.div_ceil(sb);
        let y = height.div_ceil(sb);
        let wide = 4096 / sb;
        let area = 4096 * 2304 / (sb * sb);
        let min_x = ceil_log(x.div_ceil(wide));
        let min_tiles = min_x.max(ceil_log((x * y).div_ceil(area)));
        let (cols, rows, bits) = if b.bit()? {
            let (cols, c) = uniform(b, x, min_x)?;
            let (rows, r) = uniform(b, y, min_tiles.saturating_sub(c))?;
            (cols, rows, c + r)
        } else {
            let (cols, max_width) = explicit(b, x, wide)?;
            let cap = if min_tiles > 0 {
                (x * y) >> (min_tiles + 1)
            } else {
                x * y
            };
            let (rows, _) = explicit(b, y, (cap / max_width).max(1))?;
            (cols, rows, ceil_log(cols) + ceil_log(rows))
        };
        let count = cols * rows;
        let size_bytes = if bits > 0 {
            if b.read(bits)? >= count {
                return None;
            }
            b.read(2)? + 1
        } else {
            0
        };
        Some(Self {
            count,
            bits,
            size_bytes,
        })
    }
    pub(crate) fn check(self, payload: &[u8], next: usize) -> Result<usize> {
        let mut b = Bits::new(payload);
        let (start, end) = if self.count > 1 && b.bit().context("missing AV1 group flag")? {
            (
                b.read(self.bits).context("missing AV1 tile start")?,
                b.read(self.bits).context("missing AV1 tile end")?,
            )
        } else {
            (0, self.count - 1)
        };
        ensure!(
            start == next && start <= end && end < self.count,
            "invalid AV1 tile order"
        );
        let pad = (8 - b.pos % 8) % 8;
        ensure!(b.read(pad) == Some(0), "invalid AV1 group alignment");
        let mut rest = &payload[b.pos / 8..];
        for _ in start..end {
            let field = rest
                .get(..self.size_bytes)
                .context("truncated AV1 tile size")?;
            let mut size = [0; 4];
            size[..field.len()].copy_from_slice(field);
            let len = u32::from_le_bytes(size) as u64 + 1;
            rest = &rest[self.size_bytes..];
            ensure!(len < rest.len() as u64, "AV1 tile exceeds group");
            rest = &rest[len as usize..];
        }
        ensure!(!rest.is_empty(), "empty AV1 tile");
        Ok(end + 1)
    }
    pub(crate) fn complete(self, next: usize) -> bool {
        next == self.count
    }
}
/// Intel's complete-picture input can use one group covering both tiles.
/// Only adapt the exact two-group form after validating the signalled grid.
/// See AV1 section 5.11. The entropy payloads are never scanned or changed.
#[derive(Default)]
pub struct TileInput {
    sequence: Option<Sequence>,
}

impl TileInput {
    /// Write straight into the decoder's existing aligned compressed input.
    /// None means the caller must use the original bytes without modification.
    pub fn write_group(&mut self, picture: &[u8], dst: &mut [u8]) -> Option<usize> {
        let mut data = picture;
        let mut grid = None;
        for _ in 0..256 {
            let (&header, body) = data.split_first()?;
            if header & 0x87 != 2 {
                self.sequence = None;
                return None;
            }
            let (payload, tail) = super::sized_obu(body).ok()?;
            match header >> 3 {
                1 => {
                    self.sequence = Sequence::read(payload);
                    grid = None;
                }
                3 => grid = self.sequence?.grid(payload),
                4 => {
                    let layout = grid?;
                    if layout.count != 2 || layout.bits != 1 || layout.check(payload, 0).ok()? != 1
                    {
                        return None;
                    }
                    let (second, rest) = super::sized_obu(tail.strip_prefix(&[34])?).ok()?;
                    if !rest.is_empty() || layout.check(second, 1).ok()? != 2 {
                        return None;
                    }
                    // Both group headers occupy a single aligned byte.
                    return join_tiles(
                        &picture[..picture.len() - data.len()],
                        &payload[1..],
                        &second[1..],
                        layout.size_bytes,
                        dst,
                    );
                }
                2 | 5 | 15 => {}
                _ => return None,
            }
            data = tail;
        }
        None
    }
}

fn join_tiles(prefix: &[u8], a: &[u8], b: &[u8], width: usize, dst: &mut [u8]) -> Option<usize> {
    if !(1..=4).contains(&width) || b.is_empty() {
        return None;
    }
    let size = u32::try_from(a.len().checked_sub(1)?).ok()?;
    if u64::from(size) >= 1u64 << (width * 8) {
        return None;
    }
    let payload = 1 + width + a.len() + b.len();
    let mut remaining = payload;
    let mut header = [0u8; 10];
    header[0] = 34;
    let mut n = 1;
    loop {
        let byte = (remaining & 127) as u8;
        remaining >>= 7;
        *header.get_mut(n)? = byte | if remaining == 0 { 0 } else { 128 };
        n += 1;
        if remaining == 0 {
            break;
        }
    }
    let total = prefix.len() + n + payload;
    let mut out = dst.get_mut(..total)?;
    // Zero group flag and alignment, then tile_size_minus_1 in little endian.
    for part in [
        prefix,
        &header[..n],
        &[0],
        &size.to_le_bytes()[..width],
        a,
        b,
    ] {
        let (region, next) = out.split_at_mut(part.len());
        region.copy_from_slice(part);
        out = next;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::Av1Inspector;
    fn bits(s: &str) -> Vec<u8> {
        let mut v = vec![];
        for (i, c) in s.bytes().filter(|&b| b != b' ').enumerate() {
            if i % 8 == 0 {
                v.push(0);
            }
            v[i / 8] |= (c - b'0') << (7 - i % 8);
        }
        v
    }
    const SEQ: &str =
        "0000 0 0 0 00000 000000000000 00000 0111 0111 11111111 11111111 0 0 000000 0 00 0";
    const KEY: &str = "0 00 1 1 0 0 1 10 0 0 00";
    const DELTA: &str = "0 01 1 0 1 0 000 00000000 000000000000000000000 0 0 1 0 1 10 0 0 00";
    fn obu(header: u8, s: &str) -> Vec<u8> {
        let payload = bits(s);
        let mut out = vec![header, payload.len() as u8];
        out.extend(payload);
        out
    }
    #[test]
    fn intel_group_preserves_tiles_and_sequence_across_pictures() {
        let mut input = TileInput::default();
        let mut dst = [0u8; 512];
        let mut check = Av1Inspector::default();
        for prefix in [[obu(10, SEQ), obu(26, KEY)].concat(), obu(26, DELTA)] {
            let pic = [prefix.as_slice(), &[34, 2, 128, 9, 34, 2, 224, 7]].concat();
            let n = input.write_group(&pic, &mut dst).unwrap();
            assert_eq!(&dst[..prefix.len()], prefix.as_slice());
            assert_eq!(&dst[prefix.len()..n], &[34, 4, 0, 0, 9, 7]);
            assert!(check.inspect(&dst[..n]).is_ok());
            assert!(input.write_group(&pic, &mut [0; 2]).is_none());
        }
        for suffix in [
            &[34, 2, 128, 1][..],
            &[34, 2, 128, 1, 34, 2, 128, 2],
            &[34, 2, 128, 1, 34, 2, 224, 7, 122, 0],
            &[34, 4, 0, 0, 9, 7],
            &[50, 1, 16],
        ] {
            let pic = [obu(26, DELTA).as_slice(), suffix].concat();
            assert!(input.write_group(&pic, &mut dst).is_none());
        }
        assert!(input.write_group(&[14, 0, 1, 0], &mut dst).is_none());
        assert!(input.write_group(&obu(26, DELTA), &mut dst).is_none());
    }
    #[test]
    fn intel_group_respects_size_field_and_leb_boundaries() {
        let mut dst = [0u8; 512];
        assert_eq!(join_tiles(&[], &[9; 257], &[7], 1, &mut dst), None);
        assert_eq!(join_tiles(&[], &[9; 257], &[7], 2, &mut dst), Some(264));
        assert_eq!(&dst[..6], &[34, 133, 2, 0, 0, 1]);
        assert_eq!(dst[263], 7);
        assert!(join_tiles(&[], &[1], &[], 4, &mut dst).is_none());
        assert!(join_tiles(&[], &[1], &[1], 0, &mut dst).is_none());
    }

    #[test]
    fn inspect_grid_across_key_and_delta() {
        let seq = Sequence::read(&bits(SEQ)).unwrap();
        assert_eq!(seq.maximum, (256, 256));
        let layout = Grid {
            count: 2,
            bits: 1,
            size_bytes: 1,
        };
        assert_eq!(seq.grid(&bits(KEY)), Some(layout));
        assert_eq!(seq.grid(&bits(DELTA)), Some(layout));
        let mut inspector = Av1Inspector::default();
        let first = [obu(10, SEQ), obu(26, KEY), vec![34, 2, 128, 9]].concat();
        assert!(inspector.inspect(&first).is_err());
        let pic = [first, vec![34, 2, 224, 7]].concat();
        assert_eq!(inspector.inspect(&pic).unwrap(), (true, true));
        let delta = obu(26, DELTA);
        assert!(inspector
            .inspect(&[delta.clone(), vec![34, 2, 128, 3]].concat())
            .is_err());
        assert_eq!(
            inspector
                .inspect(&[delta, vec![34, 4, 0, 0, 9, 7]].concat())
                .unwrap(),
            (false, false)
        );
    }
    #[test]
    fn sizes_and_boundaries() {
        let g = Grid {
            count: 2,
            bits: 1,
            size_bytes: 2,
        };
        assert_eq!(g.check(&[0, 1, 0, 3, 4, 5], 0).unwrap(), 2);
        for bad in [
            &[][..],
            &[0],
            &[0, 1],
            &[0, 0, 1, 8, 7],
            &[0, 0, 0, 5],
            &[128],
            &[129, 8],
            &[224, 5],
        ] {
            assert!(g.check(bad, 0).is_err());
        }
        assert!(g.check(&[128, 9], 1).is_err());
        let one = Grid::read(&mut Bits::new(&[128]), 64, 64, 64).unwrap();
        assert!(one.complete(one.check(&[7], 0).unwrap()));
        assert!(one.check(&[], 0).is_err());
        assert!(Grid::read(&mut Bits::new(&[]), 0, 1, 64).is_none());
        let explicit_grid =
            Grid::read(&mut Bits::new(&bits("0 01 1 11 0 00")), 256, 256, 64).unwrap();
        assert_eq!(
            explicit_grid,
            Grid {
                count: 2,
                bits: 1,
                size_bytes: 1
            }
        );
        assert_eq!(Bits::new(&[192]).ns(3), Some(2));
        assert_eq!(Bits::new(&[0]).ns(0), None);
        assert_eq!(Bits::new(&[0]).read(17), None);
    }
    #[test]
    fn unknown_dimensions_never_guessed() {
        assert!(Sequence::read(&[]).is_none());
        assert!(Sequence::read(&[8]).is_none());
        let seq = Sequence::read(&bits(SEQ)).unwrap();
        assert!(seq.grid(&[128]).is_none());
        assert!(seq.grid(&[]).is_none());
        assert!(seq
            .grid(&bits(
                "0 01 1 0 1 1 000 00000000 000000000000000000000 1000000"
            ))
            .is_none());
        let mut b = Bits::new(&[128]);
        assert_eq!(b.choice(), Some(None));
        assert_eq!(b.resolve(None), Some(false));
    }
}
