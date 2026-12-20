//! Hybrid entropy path: consume the NVENC EVH5 syntax through the CABAC termination
//! bit. Writes compact syntax into a dynamic D3D11 buffer, never pixels.
use anyhow::{ensure, Context, Result};
use std::io::{Read, Write};
use std::time::Instant;
use windows::Win32::{
    Foundation::FILETIME,
    System::Threading::{GetCurrentProcess, GetProcessTimes},
};

// H.265 section 9.3 tables, in the same context order as the GPU profile.
const LPS: [usize; 64] = [
    0xf0d0b080, 0xe3c5a780, 0xd8bb9e80, 0xcdb2967b, 0xc3a98e74, 0xb9a0876f, 0xaf988069, 0xa6907a64,
    0x9e89745f, 0x96826e5a, 0x8e7b6855, 0x87756351, 0x806f5e4d, 0x7a695949, 0x74645545, 0x6e5f5042,
    0x685a4c3e, 0x6356483b, 0x5e514538, 0x594d4135, 0x55493e33, 0x50453b30, 0x4c42382e, 0x483f352b,
    0x453b3229, 0x41383027, 0x3e362d25, 0x3b332b23, 0x38302921, 0x352e2720, 0x322b251e, 0x3029231d,
    0x2d27211b, 0x2b251f1a, 0x29231e18, 0x27211c17, 0x25201b16, 0x231e1a15, 0x211d1814, 0x1f1b1713,
    0x1e1a1612, 0x1c191511, 0x1b171410, 0x1916130f, 0x1815120e, 0x1714110e, 0x1613100d, 0x15120f0c,
    0x14110e0c, 0x13100e0b, 0x120f0d0b, 0x110f0c0a, 0x100e0c0a, 0x0f0d0b09, 0x0e0c0b09, 0x0e0c0a08,
    0x0d0b0908, 0x0c0b0907, 0x0c0a0907, 0x0b0a0807, 0x0b090806, 0x0a090706, 0x09080706, 0x02020202,
];
const NEXT: [usize; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];
const INIT_P: [usize; 147] = [
    153, 185, 107, 139, 126, 154, 154, 154, 152, 124, 138, 94, 149, 107, 167, 154, 154, 153, 111,
    154, 125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108, 125,
    110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108, 121, 140, 61,
    154, 155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183, 140,
    136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 123, 123, 107, 121, 107, 121, 167, 151,
    183, 140, 151, 183, 140, 154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121,
    136, 137, 169, 194, 166, 167, 154, 167, 137, 182, 107, 167, 91, 122, 107, 167, 139, 139, 197,
    185, 201, 149, 139, 154, 154, 110, 122, 140, 198, 168, 79,
];
const INIT_I: [usize; 134] = [
    153, 200, 139, 141, 157, 154, 184, 184, 63, 153, 138, 138, 94, 138, 182, 154, 154, 111, 141,
    154, 110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63, 91,
    171, 134, 141, 111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107,
    125, 141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152, 136,
    153, 136, 139, 111, 136, 139, 111, 140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92,
    139, 107, 122, 152, 140, 179, 166, 182, 140, 227, 122, 197, 138, 153, 136, 167, 152, 152, 139,
    139,
];
const ZIG: [usize; 85] = [
    0, 0, 8, 1, 9, 0, 8, 1, 16, 9, 2, 24, 17, 10, 3, 25, 18, 11, 26, 19, 27, 0, 8, 1, 16, 9, 2, 24,
    17, 10, 3, 32, 25, 18, 11, 4, 40, 33, 26, 19, 12, 5, 48, 41, 34, 27, 20, 13, 6, 56, 49, 42, 35,
    28, 21, 14, 7, 57, 50, 43, 36, 29, 22, 15, 58, 51, 44, 37, 30, 23, 59, 52, 45, 38, 31, 60, 53,
    46, 39, 61, 54, 47, 62, 55, 63,
];
const SIG: [usize; 16] = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8];

struct Reader<'a> {
    out: &'a mut [MaybeUninit<u16>],
    used: usize,
    buf: &'a [u8],
    cache: u32,
    left: u32,
    zeros: u32,
    span: usize,
    offset: usize,
    ctx: [u8; 147],
    bins: usize,
    ctu: super::metadata::Ctu,
    intra: [usize; 2],
    coded: [usize; 4],
    delta_seen: bool,
    modes: [usize; 16],
    skip: [bool; 16],
}
impl<'a> Reader<'a> {
    fn new(buf: &'a [u8], out: &'a mut [MaybeUninit<u16>]) -> Self {
        Self {
            out,
            used: 0,
            buf,
            cache: 0,
            left: 0,
            zeros: 0,
            span: 510,
            offset: 0,
            ctx: [0; 147],
            bins: 0,
            ctu: Default::default(),
            intra: [0; 2],
            coded: [0; 4],
            delta_seen: false,
            modes: [0; 16],
            skip: [false; 16],
        }
    }
    #[inline]
    fn take(&mut self, n: u32) -> Option<usize> {
        while self.left < n {
            let (&mut_byte, tail) = self.buf.split_first()?;
            self.buf = tail;
            let mut b = mut_byte;
            if self.zeros == 2 && b == 3 {
                let (&v, t) = self.buf.split_first()?;
                if v > 3 {
                    return None;
                }
                b = v;
                self.buf = t;
                self.zeros = 0;
            }
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            self.cache = (self.cache << 8) | u32::from(b);
            self.left += 8;
        }
        self.left -= n;
        Some(((self.cache >> self.left) & ((1 << n) - 1)) as usize)
    }
    fn emit(&mut self, v: usize) -> Option<()> {
        self.out.get_mut(self.used)?.write(v as u16);
        self.used += 1;
        Some(())
    }
    fn ue(&mut self) -> Option<usize> {
        let mut n = 0;
        while self.take(1)? == 0 {
            n += 1;
            if n > 15 {
                return None;
            }
        }
        Some((1 << n) - 1 + self.take(n)?)
    }
    #[inline]
    fn bin(&mut self, k: usize) -> Option<usize> {
        let st = usize::from(*self.ctx.get(k)?);
        let state = st & 63;
        let r = (LPS[state] >> ((self.span >> 3) & 24)) & 255;
        self.span -= r;
        let rare = self.offset >= self.span;
        let next = if rare {
            self.offset -= self.span;
            self.span = r;
            ((st & 64) ^ if state == 0 { 64 } else { 0 }) | NEXT[state]
        } else {
            (st & 64) | (state + 1).min(62)
        };
        self.ctx[k] = next as u8;
        self.bins += 1;
        if self.span < 256 {
            let shift = 8 - self.span.ilog2();
            self.span <<= shift;
            self.offset = (self.offset << shift) | self.take(shift)?;
        }
        Some((st >> 6) ^ usize::from(rare))
    }
    #[inline]
    fn bypass(&mut self, n: u32) -> Option<usize> {
        self.bins += n as usize;
        let v = (self.offset << n) | self.take(n)?;
        self.offset = v % self.span;
        Some(v / self.span)
    }
    fn prefix(&mut self, l: usize, chroma: bool, start: usize) -> Option<usize> {
        let base = if chroma {
            15
        } else {
            3 * (l - 2) + ((l - 1) >> 2)
        };
        let shift = if chroma { l - 2 } else { (l + 1) >> 2 };
        let mut p = 0;
        while p < 2 * l - 1 && self.bin(start + base + (p >> shift))? != 0 {
            p += 1;
        }
        Some(p)
    }
    fn pos(&mut self, p: usize) -> Option<usize> {
        if p < 4 {
            return Some(p);
        }
        let n = (p >> 1) as u32 - 1;
        Some(((2 + (p & 1)) << n) + self.bypass(n)?)
    }
    fn rice(&mut self, k: u32) -> Option<usize> {
        let mut p = 0u32;
        while self.bypass(1)? != 0 {
            p += 1;
            if p >= 18 {
                return None;
            }
        }
        let ext = p.saturating_sub(3);
        let base = if p < 3 { p as usize } else { 2 + (1 << ext) };
        Some((base << k) + self.bypass(k + ext)?)
    }
    fn levels(&mut self, n: usize, set: usize, chroma: bool) -> Option<usize> {
        let mut val = [1usize; 16];
        let mut first = 16;
        let mut one = 1;
        for (j, v) in val.iter_mut().take(n.min(8)).enumerate() {
            if self.bin(102 + 16 * usize::from(chroma) + 4 * set + one)? != 0 {
                *v = 2;
                first = first.min(j);
                one = 0;
            } else if one != 0 {
                one = (one + 1).min(3);
            }
        }
        if first < 8 {
            val[first] += self.bin(126 + 4 * usize::from(chroma) + set)?;
        }
        let signs = self.bypass(n as u32)?;
        let mut k = 0;
        for (j, v) in val.iter_mut().take(n).enumerate() {
            let limit = if j >= 8 {
                1
            } else if j == first {
                3
            } else {
                2
            };
            if *v == limit {
                *v += self.rice(k)?;
                if *v > (3 << k) {
                    k = (k + 1).min(4);
                }
            }
            if *v > 32767 {
                return None;
            }
            let sign = (signs >> (n - 1 - j)) & 1;
            self.out.get_mut(self.used)?.write(if sign == 0 {
                *v as u16
            } else {
                0u16.wrapping_sub(*v as u16)
            });
            self.used += 1;
        }
        Some(one)
    }
    fn residual(&mut self, l: usize, chroma: bool, mode: usize) -> Option<()> {
        let mut order = 0;
        if l <= if chroma { 2 } else { 3 } {
            if (6..=14).contains(&mode) {
                order = 2;
            } else if (22..=30).contains(&mode) {
                order = 1;
            }
        }
        let x = self.prefix(l, chroma, 20)?;
        let y = self.prefix(l, chroma, 38)?;
        let (mut x, mut y) = (self.pos(x)?, self.pos(y)?);
        if order == 2 {
            std::mem::swap(&mut x, &mut y);
        }
        let side = 1 << (l - 2);
        let high = rank(x >> 2, y >> 2, side, order);
        let tail = rank(x & 3, y & 3, 4, order);
        let mut one = 1;
        let mut cg = [0usize; 64];
        for g in (0..=high).rev() {
            let (gx, gy) = coord(g, side, order);
            let k = gy * side + gx;
            let mut mask = 0;
            if gx + 1 < side {
                mask = cg[k + 1];
            }
            if gy + 1 < side {
                mask += 2 * cg[k + side];
            }
            if g != 0
                && g != high
                && self.bin(56 + 2 * usize::from(chroma) + usize::from(mask != 0))? == 0
            {
                continue;
            }
            cg[k] = 1;
            let mut n = 0;
            let mut map = 0u16;
            for s in (0..=if g == high { tail } else { 15 }).rev() {
                let infer = (g == high && s == tail) || (s == 0 && g != 0 && g != high && n == 0);
                if infer || self.bin(60 + sig(l, chroma, order, g, mask, coord(s, 4, order)))? != 0
                {
                    n += 1;
                    map |= 1 << s;
                }
            }
            // Only materialize nonempty groups. g=0 always terminates this TU.
            if n != 0 || g == 0 {
                self.emit(g)?;
                self.emit(map as usize)?;
            }
            if n != 0 {
                let set = usize::from(one == 0) + 2 * usize::from(g > 0 && !chroma);
                one = self.levels(n, set, chroma)?;
            }
        }
        Some(())
    }
    fn intra(&mut self, ox: usize, oy: usize, size: usize, nx: bool, col: usize) -> Option<usize> {
        let count = if nx { 4 } else { 1 };
        let step = if nx { 1 } else { size };
        let mut flags = 0;
        for j in 0..count {
            flags |= self.bin(7)? << j;
        }
        for j in 0..count {
            let x = ox + (j & 1) * step;
            let y = oy + (j >> 1) * step;
            let a = if x + col != 0 {
                self.modes[y * 4 + ((x + 3) & 3)]
            } else {
                1
            };
            let b = if y != 0 {
                self.modes[(y - 1) * 4 + x]
            } else {
                1
            };
            let mut list = if a == b {
                if a < 2 {
                    [0, 1, 26]
                } else {
                    [a, 2 + (a + 29) % 32, 2 + (a - 1) % 32]
                }
            } else if a == 0 || b == 0 {
                [a, b, if a == 1 || b == 1 { 26 } else { 1 }]
            } else {
                [a, b, 0]
            };
            let mode = if flags & (1 << j) != 0 {
                if self.bypass(1)? == 0 {
                    list[0]
                } else {
                    list[1 + self.bypass(1)?]
                }
            } else {
                let mut v = self.bypass(5)?;
                list.sort_unstable();
                for m in list {
                    v += usize::from(v >= m);
                }
                v
            };
            for row in y..y + step {
                self.modes[4 * row + x..4 * row + x + step].fill(mode);
            }
        }
        let first = self.modes[oy * 4 + ox];
        if self.bin(8)? == 0 {
            return Some(first);
        }
        let mc = [0, 26, 10, 1][self.bypass(2)?];
        Some(if mc == first { 34 } else { mc })
    }
    fn tree(
        &mut self,
        origin: (usize, usize),
        root: usize,
        nx: bool,
        mc: usize,
        inter: bool,
    ) -> Option<()> {
        let mut l = root;
        let mut z = 0usize;
        let total = 1 << (2 * (root - 2));
        let mut cb = [3; 5];
        while z < total {
            let depth = root - l;
            let split = (nx && depth == 0)
                || (l > 2 && depth < 3 + usize::from(nx) && self.bin(14 - l)? != 0);
            let mut bits = if depth == 0 { 3 } else { cb[depth - 1] };
            if l > 2 {
                let mut child = 0;
                for c in 0..2 {
                    if bits & (1 << c) != 0 {
                        child |= self.bin(12 + depth)? << c;
                    }
                }
                bits = child;
            }
            cb[depth] = bits;
            if split {
                l -= 1;
                continue;
            }
            let lum = if !inter || depth != 0 || bits != 0 {
                self.bin(if depth == 0 { 18 } else { 17 })?
            } else {
                1
            };
            if !self.delta_seen && (bits | lum) != 0 {
                if self.bin(19)? != 0 {
                    return None;
                }
                self.delta_seen = true;
            }
            let compact = |v: usize| (v & 1) | ((v >> 1) & 2) | ((v >> 2) & 4);
            let x = origin.0 + 4 * compact(z);
            let y = origin.1 + 4 * compact(z >> 1);
            for c in 0..3 {
                if c != 0 && l == 2 && z & 3 != 3 {
                    break;
                }
                let coded = (lum | (bits << 1)) & (1 << c) != 0;
                // Uncoded luma TUs still delimit deblocking segments when a
                // neighbouring inter block carries a nonzero residual.
                if inter && !coded && c != 0 {
                    continue;
                }
                let chroma = c != 0;
                let log = (l - usize::from(chroma)).max(2);
                let skip = if coded && log == 2 {
                    self.bin(132 + usize::from(chroma))?
                } else {
                    0
                };
                let mode = if chroma {
                    mc
                } else {
                    self.modes[(y / 8) * 4 + x / 8]
                };
                // Slice-local 32-bit TU descriptor: position, component, log size,
                // intra mode (35 means inter), transform skip and coded flag.
                if !chroma {
                    self.ctu.transform(x, y, log, inter && coded);
                }
                self.emit(x + (y << 5))?;
                // The two chroma planes have identical intra partitions.
                if !inter && c < 2 {
                    self.intra[c] += 1;
                }
                self.coded[log - 2] += usize::from(coded);
                self.emit(
                    c | ((log - 2) << 2)
                        | ((if inter { 35 } else { mode }) << 4)
                        | (skip << 10)
                        | (usize::from(coded) << 11),
                )?;
                if coded {
                    self.residual(log, chroma, mode)?;
                }
            }
            z += 1usize << (2 * (l - 2));
            l = 2 + z.trailing_zeros() as usize / 2;
        }
        Some(())
    }
    fn motion(&mut self, skipped: bool, size: usize, x: usize, y: usize) -> Option<bool> {
        let mut parts = 1;
        let mut horizontal = false;
        let mut first = size;
        if !skipped && self.bin(6)? == 0 {
            parts = 2;
            first = size / 2;
            horizontal = self.bin(138)? != 0;
            if size == 2 {
                if !horizontal && self.bin(139)? == 0 {
                    parts = 4;
                }
            } else if self.bin(140)? == 0 {
                first = if self.bypass(1)? == 0 { 1 } else { 3 };
            }
        }
        let mut merged = false;
        for part in 0..parts {
            let (mut a, mut b, mut w, mut h, mut exclude) = (x, y, size, size, 0);
            if parts == 4 {
                a += (part & 1) * first;
                b += (part >> 1) * first;
                w = first;
                h = first;
            } else if parts == 2 {
                let n = if part == 0 { first } else { size - first };
                if horizontal {
                    b += part * first;
                    h = n;
                } else {
                    a += part * first;
                    w = n;
                }
                if part == 1 {
                    exclude = if horizontal { 1 } else { 2 };
                }
            }
            merged = skipped || self.bin(141)? != 0;
            let mut idx;
            let mut delta = [0usize; 2];
            if merged {
                idx = self.bin(142)?;
                if idx != 0 {
                    while idx < 4 && self.bypass(1)? != 0 {
                        idx += 1;
                    }
                }
            } else {
                delta = [self.bin(143)?, self.bin(143)?];
                for d in &mut delta {
                    if *d != 0 {
                        *d += self.bin(144)?;
                    }
                }
                for d in &mut delta {
                    if *d == 2 {
                        let mut k = 1;
                        while self.bypass(1)? != 0 {
                            *d += 1 << k;
                            k += 1;
                            if k >= 16 {
                                return None;
                            }
                        }
                        *d += self.bypass(k)?;
                    }
                    if *d != 0 && self.bypass(1)? != 0 {
                        *d = d.wrapping_neg();
                    }
                }
                idx = self.bin(145)?;
            }
            self.ctu.motion(
                [a, b, w, h],
                idx,
                exclude,
                (!merged).then(|| delta.map(|v| v as i16)),
                skipped,
            )?;
        }
        Some(!skipped && ((parts == 1 && merged) || self.bin(146)? != 0))
    }
    fn sao(&mut self) -> Option<[usize; 3]> {
        let mut params = [0; 3];
        for plane in 0..2 {
            if self.bin(1)? == 0 {
                continue;
            }
            let edge = self.bypass(1)? != 0;
            let mut kind = 0;
            for j in 0..=plane {
                let mut offsets = 0;
                for i in 0..4 {
                    let mut mag = 0;
                    while mag < 7 && self.bypass(1)? != 0 {
                        mag += 1;
                    }
                    offsets |= mag << (4 * i);
                }
                for i in 0..4 {
                    if (offsets >> (4 * i)) & 7 != 0
                        && (if edge { i >= 2 } else { self.bypass(1)? != 0 })
                    {
                        offsets |= 8 << (4 * i);
                    }
                }
                if !edge {
                    kind = 1 + self.bypass(5)?;
                } else if j == 0 {
                    kind = 33 + self.bypass(2)?;
                }
                params[plane + j] = offsets | (kind << 16);
            }
        }
        Some(params)
    }
    fn row(
        &mut self,
        cols: usize,
        rows: usize,
        row: usize,
        poc: Option<u8>,
        strip: &mut super::metadata::Strip,
        defer_top: bool,
    ) -> Option<usize> {
        let p = poc.is_some();
        if self.take(1)? != usize::from(row == 0) {
            return None;
        }
        if !p {
            self.take(1)?;
        }
        if self.ue()? != 0 {
            return None;
        }
        if row != 0 && self.take((cols * rows - 1).ilog2() + 1)? != row * cols {
            return None;
        }
        if self.ue()? != if p { 1 } else { 2 } {
            return None;
        }
        if let Some(expected) = poc {
            if self.take(8)? != usize::from(expected) {
                return None;
            }
            if self.take(6)? != 57 {
                return None;
            }
        } else if self.take(2)? != 3 {
            return None;
        }
        let s = self.ue()? as i32;
        let qp = 26 + if s & 1 == 1 { (s + 1) / 2 } else { -s / 2 };
        // NVENC compute profile uses QP 19/24 (see compute_hevc_has_one_reference_and_one_slice_per_ctu_row).
        // Above 29, chroma inverse quantization needs a different QP mapping.
        if !(0..=29).contains(&qp) || self.take(2)? != 3 || self.take(self.left)? != 0 {
            return None;
        }
        self.offset = self.take(9)?;
        if self.offset >= 510 {
            return None;
        }
        let table: &[usize] = if p { &INIT_P } else { &INIT_I };
        for (v, &m) in self.ctx.iter_mut().zip(table) {
            let m = m as i32;
            let pre = ((((m / 16 * 5 - 45) * qp) >> 4) + 8 * (m % 16) - 16).clamp(1, 126);
            *v = if pre >= 64 { pre } else { 63 - pre } as u8;
        }
        let mut split = 0;
        let mut sao = [0; 3];

        // Row header: Y/UV intra counts, QP, four transform counts.
        if cols == 0 || cols > super::metadata::MAX_COLS {
            return None;
        }
        self.used = 7 + cols * (8 + super::metadata::WORDS);
        let mut fractional = 0;
        let mut metadata_words = 0;
        for col in 0..cols {
            let at = 7 + 8 * col;
            for (dst, value) in self.out.get_mut(at..at + 8)?.iter_mut().zip([
                self.used,
                // The row slab fits 17 address bits. Pack the CTU's
                // fractional motion prefix into the spare high bits.
                (self.used >> 16) | (fractional << 1),
                self.intra[0],
                self.intra[1],
                self.coded[0],
                self.coded[1],
                self.coded[2],
                self.coded[3],
            ]) {
                dst.write(value as u16);
            }
            if col == 0 || self.bin(0)? == 0 {
                sao = self.sao()?;
            }
            for v in sao {
                self.emit(v)?;
                self.emit(v >> 16)?;
            }
            // One QP delta per 32x32 quantization group, even after CU splits.
            self.delta_seen = false;
            split = self.bin(2 + split)?;
            for j in 0..if split == 0 { 1 } else { 4 } {
                let (x, y) = ((j & 1) * 2, (j >> 1) * 2);
                let size = 4 >> split;
                let prev = (col + x != 0 && self.skip[4 * y + ((x + 3) & 3)]) as usize;
                let top = (y > 0 && self.skip[4 * (y - 1) + x]) as usize;
                let skipped = p && self.bin(134 + prev + top)? != 0;
                let inter = p && (skipped || self.bin(137)? == 0);
                for r in y..y + size {
                    self.skip[r * 4 + x..r * 4 + x + size].fill(skipped);
                    if inter {
                        self.modes[r * 4 + x..r * 4 + x + size].fill(1);
                    }
                }
                if inter && !self.motion(skipped, size, x, y)? {
                    self.ctu.transform(x * 8, y * 8, 5 - split, false);
                    continue;
                }
                let nx = !inter && split != 0 && self.bin(6)? == 0;
                let mc = if inter {
                    1
                } else {
                    self.intra(x, y, size, nx, col)?
                };
                self.tree((x * 8, y * 8), 5 - split, nx, mc, inter)?;
            }
            self.emit(0xffff)?;
            let (count, words) = self.ctu.write(self.out, strip, cols, col, defer_top)?;
            fractional += count;
            metadata_words += words;
            self.ctu.advance();
            self.span -= 2;
            if (self.offset >= self.span) != (col + 1 == cols) {
                return None;
            }
            if self.span < 256 && col + 1 != cols {
                self.span *= 2;
                self.offset = self.offset * 2 + self.take(1)?;
            }
        }
        if self.intra[0] > 64 * cols
            || self.intra[1] > 16 * cols
            || self.coded.iter().sum::<usize>() > 96 * cols
        {
            return None;
        }
        self.out[0].write(self.intra[0] as u16);
        self.out[1].write(self.intra[1] as u16);
        for (dst, n) in self.out[3..7].iter_mut().zip(self.coded) {
            dst.write(n as u16);
        }
        self.out[2].write(qp as u16 | ((fractional as u16) << 5));
        self.used -= cols * super::metadata::WORDS - metadata_words;
        Some(self.bins)
    }
}
fn rank(x: usize, y: usize, n: usize, order: usize) -> usize {
    if order == 1 {
        return y * n + x;
    }
    if order == 2 {
        return x * n + y;
    }
    let d = x + y;
    if d < n {
        return d * (d + 1) / 2 + x;
    }
    let k = 2 * (n - 1) - d;
    n * n - n - k * (k + 1) / 2 + x
}
fn coord(r: usize, n: usize, order: usize) -> (usize, usize) {
    if order == 1 {
        return (r % n, r / n);
    }
    if order == 2 {
        return (r / n, r % n);
    }
    let v = ZIG[(n * n - 1) / 3 + r];
    (v & 7, v >> 3)
}
fn sig(l: usize, c: bool, order: usize, g: usize, mask: usize, (x, y): (usize, usize)) -> usize {
    let mut off = if c { 27 } else { 0 };
    if l == 2 {
        return off + SIG[x + 4 * y];
    }
    if g == 0 && x + y == 0 {
        return off;
    }
    off += match (c, l, order) {
        (true, 3, _) => 9,
        (true, _, _) => 12,
        (false, 3, 0) => 9,
        (false, 3, _) => 15,
        _ => 21,
    };
    if !c && g != 0 {
        off += 3;
    }
    off + match mask {
        0 => match x + y {
            0 => 2,
            1..=2 => 1,
            _ => 0,
        },
        3 => 2,
        1 => 2usize.saturating_sub(y),
        _ => 2usize.saturating_sub(x),
    }
}
fn cpu_ticks() -> Result<u64> {
    let mut file = [FILETIME::default(); 4];
    let [a, b, c, d] = &mut file;
    // SAFETY: pseudo-handle for our own process and four independent time outputs.
    unsafe {
        GetProcessTimes(GetCurrentProcess(), a, b, c, d)?;
    }
    let ticks = |t: &FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(ticks(c) + ticks(d))
}
// Validate the NVENC subset with the same bounded RBSP reader as the slices.
fn sps(bytes: &[u8], width: usize, height: usize) -> Option<()> {
    let r = &mut Reader::new(bytes, &mut []);
    if r.take(8)? != 1 {
        return None;
    }
    for _ in 0..6 {
        r.take(16)?;
    }
    let padded = height.next_multiple_of(32);
    if r.ue()? != 0 || r.ue()? != 1 || r.ue()? != width || r.ue()? != padded {
        return None;
    }
    let crop = if r.take(1)? != 0 {
        if r.ue()? != 0 || r.ue()? != 0 || r.ue()? != 0 {
            return None;
        }
        2 * r.ue()?
    } else {
        0
    };
    if crop != padded - height || r.take(2)? != 3 || r.ue()? != 4 {
        return None;
    }
    r.take(1)?;
    for _ in 0..3 {
        r.ue()?;
    }
    if r.take(6)? != 18 {
        return None;
    }
    for expected in [0, 3, 3, 3] {
        if r.ue()? != expected {
            return None;
        }
    }
    if r.take(4)? != 6 || r.ue()? != 1 || r.ue()? != 1 || r.ue()? != 0 || r.take(5)? != 24 {
        return None;
    }
    Some(())
}
fn slices(bytes: &[u8], width: usize, height: usize) -> Result<(bool, Vec<&[u8]>)> {
    let rows = height.div_ceil(32);
    let mut out = Vec::with_capacity(rows);
    let mut key = None;
    let mut seen_sps = false;
    let mut seen_pps = false;
    let mut starts = bytes
        .windows(3)
        .enumerate()
        .filter_map(|(i, w)| (w == [0, 0, 1]).then_some(i))
        .peekable();
    while let Some(i) = starts.next() {
        let end = starts.peek().copied().unwrap_or(bytes.len());
        let [kind, 1, payload @ ..] = &bytes[i + 3..end] else {
            anyhow::bail!("invalid HEVC NAL header")
        };
        let kind = *kind;
        ensure!(kind & 128 == 0, "forbidden HEVC bit");
        match kind {
            2 | 38 => {
                ensure!(out.len() < rows, "too many slices");
                let idr = kind == 38;
                ensure!(*key.get_or_insert(idr) == idr, "mixed slices");
                out.push(payload);
            }
            66 => {
                ensure!(
                    !seen_sps && sps(payload, width, height).is_some(),
                    "unsupported EvoHEVC SPS"
                );
                seen_sps = true;
            }
            68 => {
                ensure!(
                    !seen_pps && payload.starts_with(&[0xc0, 0xf7, 0xc0, 0xcc, 0x90]),
                    "unsupported EvoHEVC PPS"
                );
                seen_pps = true;
            }
            _ => ensure!(kind >= 64, "unsupported VCL"),
        }
    }
    ensure!(out.len() == rows, "missing slices");
    let key = key.context("no picture")?;
    ensure!(seen_sps == key && seen_pps == key, "EvoHEVC parameter sets");
    Ok((key, out))
}
use std::mem::MaybeUninit;
use windows::Win32::Graphics::Direct3D11::*;
struct Mapped<'a>(&'a super::Gpu, &'a ID3D11Buffer);
impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        // SAFETY: created only after a successful map, on the context owner.
        unsafe {
            self.0.ctx.Unmap(self.1, 0);
        }
    }
}
pub(super) struct Upload {
    pub(super) view: Option<ID3D11ShaderResourceView>,
    buf: ID3D11Buffer,
    words: usize,
    uma: Option<bool>,
    pool: Vec<Worker>,
}
fn live_workers(bytes: usize, parallelism: usize) -> usize {
    // At most one worker per 8 KiB of compressed data. This is a work
    // estimate, never a quality or bitrate adjustment.
    bytes.div_ceil(8192).clamp(1, parallelism.clamp(1, 4))
}
#[test]
fn entropy_worker_budget() {
    assert_eq!(live_workers(100, 16), 1);
    assert_eq!(live_workers(8192, 16), 1);
    assert_eq!(live_workers(8193, 16), 2);
    assert_eq!(live_workers(65536, 2), 2);
    assert_eq!(live_workers(65536, 16), 4);
}
impl Upload {
    pub(super) fn new(gpu: &super::Gpu, words: usize) -> Result<Self> {
        let mut opts = D3D11_FEATURE_DATA_D3D11_OPTIONS2::default();
        let mut buf = None;
        // SAFETY: feature-specific output and bounded, write-only upload storage.
        let uma = unsafe {
            gpu.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: u32::try_from(words * 2)?,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut buf),
            )?;
            gpu.device
                .CheckFeatureSupport(
                    D3D11_FEATURE_D3D11_OPTIONS2,
                    std::ptr::from_mut(&mut opts).cast(),
                    std::mem::size_of_val(&opts) as u32,
                )
                .ok()
                .map(|_| opts.UnifiedMemoryArchitecture.as_bool())
        };
        let buf = buf.context("upload buffer")?;
        let mut view = None;
        // SAFETY: R16_UINT is the exact unsigned syntax-word layout.
        unsafe {
            gpu.device.CreateShaderResourceView(
                &buf,
                Some(&D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16_UINT,
                    ViewDimension: windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_BUFFER,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D11_BUFFER_SRV {
                            Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 },
                            Anonymous2: D3D11_BUFFER_SRV_1 {
                                NumElements: words as u32,
                            },
                        },
                    },
                }),
                Some(&mut view),
            )?;
        }
        Ok(Self {
            view,
            buf,
            words,
            uma,
            pool: (1..std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(4))
                .filter_map(|_| Worker::new())
                .collect(),
        })
    }
    pub(super) fn prepare(
        &mut self,
        gpu: &super::Gpu,
        bytes: &[u8],
        sequence: u32,
        width: usize,
        height: usize,
    ) -> Result<(usize, usize)> {
        let (key, parts) = slices(bytes, width, height)?;
        let cols = width / 32;
        ensure!(key == (sequence == 0), "EvoHEVC IDR mismatch");
        let workers = live_workers(bytes.len(), self.pool.len() + 1);
        let (_, words) = self.fill(gpu, |out, pool| {
            decode(
                &parts,
                (!key).then_some(sequence as u8),
                cols,
                &mut pool[..workers - 1],
                cols * 2048,
                out,
            )
        })?;
        Ok((words * 2, workers))
    }
    pub(super) fn uma(&self) -> Option<bool> {
        self.uma
    }
    fn fill(
        &mut self,
        gpu: &super::Gpu,
        write: impl FnOnce(&mut [MaybeUninit<u16>], &mut [Worker]) -> Result<(usize, usize)>,
    ) -> Result<(usize, usize)> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: discard map is write-only. Workers receive disjoint slices,
        // join before unmapping, and never touch the immediate context.
        unsafe {
            gpu.ctx
                .Map(&self.buf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            let _mapping = Mapped(gpu, &self.buf);
            write(
                std::slice::from_raw_parts_mut(mapped.pData.cast(), self.words),
                &mut self.pool,
            )
        }
    }
}
type Counts = Result<(usize, usize)>;
struct Partition<'a> {
    slices: &'a [&'a [u8]],
    dst: &'a mut [MaybeUninit<u16>],
    first: usize,
    count: usize,
    cols: usize,
    stride: usize,
    poc: Option<u8>,
    result: Option<Counts>,
    strip: super::metadata::Strip,
}
impl Partition<'_> {
    fn execute(&mut self) -> Counts {
        let mut bins = 0;
        let mut written = 0;
        for (j, (slice, buf)) in self
            .slices
            .iter()
            .zip(self.dst.chunks_mut(self.stride))
            .enumerate()
        {
            let row = self.first + j;
            let mut r = Reader::new(slice, buf);
            bins += r
                .row(
                    self.cols,
                    self.count,
                    row,
                    self.poc,
                    &mut self.strip,
                    j == 0 && row != 0,
                )
                .with_context(|| {
                    format!(
                        "invalid entropy row {row} bins={} bytes_left={} words={}",
                        r.bins,
                        r.buf.len(),
                        r.used
                    )
                })?;
            written += r.used;
        }
        Ok((bins, written))
    }
}
use std::sync::atomic::{AtomicPtr, Ordering};
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWork, CreateThreadpoolWork, SubmitThreadpoolWork,
    WaitForThreadpoolWorkCallbacks, PTP_CALLBACK_INSTANCE, PTP_WORK,
};
struct Worker {
    handle: PTP_WORK,
    slot: std::sync::Arc<AtomicPtr<()>>,
}
unsafe extern "system" fn entropy_callback(
    _: PTP_CALLBACK_INSTANCE,
    ctx: *mut std::ffi::c_void,
    _: PTP_WORK,
) {
    // SAFETY: the owner keeps the shared slot alive until CloseThreadpoolWork.
    // Each invocation has exclusive access to one partition until the join.
    let slot = unsafe { &*ctx.cast::<AtomicPtr<()>>() };
    let ptr = slot.load(Ordering::Acquire);
    if ptr.is_null() {
        return;
    }
    // SAFETY: decode publishes a unique, stable element before submitting,
    // then drains every submitted callback before releasing any borrowed data.
    let part = unsafe { &mut *ptr.cast::<Partition<'_>>() };
    part.result = Some(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| part.execute()))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("CABAC worker panicked"))),
    );
    slot.store(std::ptr::null_mut(), Ordering::Release);
}
impl Worker {
    fn new() -> Option<Self> {
        let slot = std::sync::Arc::new(AtomicPtr::<()>::new(std::ptr::null_mut()));
        // SAFETY: stable shared callback context, default Windows thread pool.
        let handle = unsafe {
            CreateThreadpoolWork(
                Some(entropy_callback),
                std::sync::Arc::as_ptr(&slot).cast_mut().cast(),
                std::ptr::null(),
            )
        };
        if handle == 0 {
            return None;
        }
        Some(Self { handle, slot })
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // SAFETY: a worker is never released until its batch has drained.
        unsafe { CloseThreadpoolWork(self.handle) }
    }
}
struct Batch<'a>(&'a [Worker]);
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        for worker in self.0 {
            // SAFETY: wait even during unwinding. No callback disassociates.
            unsafe { WaitForThreadpoolWorkCallbacks(worker.handle, 0) }
        }
    }
}
fn execute_batch(parts: &mut [Partition<'_>], pool: &mut [Worker]) -> Result<()> {
    let (last, parallel) = parts.split_last_mut().context("missing CABAC partition")?;
    let batch = Batch(
        pool.get(..parallel.len())
            .context("missing CABAC workers")?,
    );
    for (worker, part) in batch.0.iter().zip(parallel.iter_mut()) {
        worker
            .slot
            .store(std::ptr::from_mut(part).cast(), Ordering::Release);
        // SAFETY: the private batch guard always joins before parts is used
        // again or dropped. Each partition owns a separate mapped output slab.
        unsafe { SubmitThreadpoolWork(worker.handle) }
    }
    last.result = Some(last.execute());
    drop(batch);
    ensure!(
        pool.iter()
            .all(|w| w.slot.load(Ordering::Acquire).is_null()),
        "CABAC callback did not finish"
    );
    Ok(())
}
fn decode(
    rows: &[&[u8]],
    poc: Option<u8>,
    cols: usize,
    pool: &mut [Worker],
    stride: usize,
    out: &mut [MaybeUninit<u16>],
) -> Counts {
    let count = rows.len();
    ensure!(
        count > 0 && stride > 0 && out.len() / stride >= count,
        "invalid CABAC partition"
    );
    let chunk = count.div_ceil(pool.len() + 1);
    if pool.is_empty() {
        return Partition {
            slices: rows,
            dst: out,
            first: 0,
            count,
            cols,
            stride,
            poc,
            strip: Default::default(),
            result: None,
        }
        .execute();
    }
    let mut parts: Vec<_> = rows
        .chunks(chunk)
        .zip(out.chunks_mut(chunk * stride))
        .enumerate()
        .map(|(i, (slices, dst))| Partition {
            slices,
            dst,
            first: i * chunk,
            count,
            cols,
            stride,
            poc,
            strip: Default::default(),
            result: None,
        })
        .collect();
    execute_batch(&mut parts, pool)?;
    let mut total = (0, 0);
    for part in &mut parts {
        let (bins, words) = part.result.take().context("missing CABAC result")??;
        total.0 += bins;
        total.1 += words;
    }
    // Complete only the seams spanning different workers after their
    // existing join. Never read a mapped write-combined upload.
    for i in 1..parts.len() {
        let (done, rest) = parts.split_at_mut(i);
        let part = &mut rest[0];
        part.strip.join(&done[i - 1].strip, cols, part.dst);
    }
    Ok(total)
}
pub(super) fn run(gpu: &super::Gpu, input: &mut dyn Read, log: &mut dyn Write) -> Result<()> {
    use super::movie::{distribution, packet, size};
    let (w, h, profile) = size(input)?;
    ensure!(profile == b'5', "CPU entropy requires EVH5");
    let cols = w as usize / 32;
    let rows = (h as usize).div_ceil(32);
    // At most one descriptor, group index, mask and 16 levels per 4x4.
    let stride = cols * 2048;
    let mut upload = Upload::new(gpu, rows * stride)?;
    let mut payload = vec![0u32; 5 + crate::video_output::MAX_BYTES / 4];
    let mut frames = Vec::new();
    let mut size = 0;
    while packet(input, &mut payload, frames.len())? {
        let n = payload[0] as usize;
        size += n;
        ensure!(size <= 64 * 1024 * 1024, "CPU probe limit");
        // SAFETY: packet checked the length in bytes against the initialized buffer.
        frames.push(
            unsafe { std::slice::from_raw_parts(payload[5..].as_ptr().cast::<u8>(), n) }.to_vec(),
        );
    }
    ensure!(!frames.is_empty(), "empty sample");
    let logical = std::thread::available_parallelism()?.get();
    for requested in [1, 2, 4] {
        let workers = requested.min(upload.pool.len() + 1);
        let mut p = Vec::new();
        let mut keys = Vec::new();
        let mut bins = 0;
        let mut bytes = 0;
        let cpu = cpu_ticks()?;
        let mut poc = 0u8;
        for frame in &frames {
            let start = Instant::now();
            let (key, s) = slices(frame, w as usize, h as usize)?;
            poc = if key { 0 } else { poc.wrapping_add(1) };
            let (n, w) = upload.fill(gpu, |out, pool| {
                decode(
                    &s,
                    (!key).then_some(poc),
                    cols,
                    &mut pool[..workers - 1],
                    stride,
                    out,
                )
            })?;
            bins += n;
            bytes += 2 * w;
            let elapsed = start.elapsed().as_secs_f64() * 1e6;
            if key {
                keys.push(elapsed);
            } else {
                p.push(elapsed);
            }
        }
        let cpu_us = (cpu_ticks()? - cpu) as f64 / 10.0 / frames.len() as f64;
        writeln!(
            log,
            "{}",
            serde_json::json!({"stage":"cpu_cabac_probe","workers":workers,"frames":frames.len(),"logical":logical,"uma":upload.uma,"bins":bins,"packed_tu_bytes":bytes,"cpu_us_per_frame":cpu_us,"ideal_cpu_percent_at_60":cpu_us*0.006/logical as f64,"p":distribution(p),"idr":distribution(keys)})
        )?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn syntax_and_termination() -> Result<()> {
        for side in [1, 2, 4, 8] {
            for order in 0..3 {
                for r in 0..side * side {
                    let (x, y) = coord(r, side, order);
                    assert_eq!(rank(x, y, side, order), r);
                }
            }
        }
        let mut pool = [Worker::new().context("test worker")?];
        let mut input = &include_bytes!("fixtures/motion_qp.evh")[..];
        let (w, h, profile) = super::super::movie::size(&mut input)?;
        assert_eq!((w, h, profile), (256, 128, b'5'));
        let mut payload = vec![0; 65536];
        let stride = 8 * 2048;
        let mut out = vec![MaybeUninit::new(0u16); 4 * stride];
        let mut parallel = out.clone();
        for index in 0..6 {
            out.fill(MaybeUninit::new(0));
            parallel.fill(MaybeUninit::new(0));
            assert!(super::super::movie::packet(
                &mut input,
                &mut payload,
                index
            )?);
            let b: Vec<_> = payload[5..]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .take(payload[0] as usize)
                .collect();
            let (key, s) = slices(&b, 256, 128)?;
            assert_eq!(key, index == 0);
            let serial = decode(
                &s,
                (!key).then_some(index as u8),
                8,
                &mut [],
                stride,
                &mut out,
            )?;
            assert!(serial.0 > 0);
            for row in out.chunks_exact(stride) {
                // SAFETY: successful row termination initialized the seven
                // header words and all eight CTU prefix records.
                let word = |i: usize| unsafe { row[i].assume_init() } as usize;
                assert!(word(0) <= 64 * 8 && word(1) <= 16 * 8);
                assert!((3..7).map(word).sum::<usize>() <= 96 * 8);
                for (field, total) in [0, 1, 3, 4, 5, 6].into_iter().enumerate() {
                    let prefix = |col: usize| word(7 + 8 * col + 2 + field);
                    assert_eq!(prefix(0), 0);
                    assert!((0..8).map(prefix).is_sorted());
                    assert!(prefix(7) <= word(total));
                }
            }
            assert_eq!(
                serial,
                decode(
                    &s,
                    (!key).then_some(index as u8),
                    8,
                    &mut pool,
                    stride,
                    &mut parallel
                )?
            );
            // SAFETY: both offline buffers were initialized before decode,
            // including the unused entries in sparse motion tables.
            assert!(out
                .iter()
                .zip(&parallel)
                .all(|(a, b)| unsafe { a.assume_init() == b.assume_init() }));
            assert!(slices(&b[..8], 256, 128).is_err());
            assert!(Reader::new(&s[0][..2], &mut out)
                .row(
                    8,
                    4,
                    0,
                    (!key).then_some(index as u8),
                    &mut Default::default(),
                    false
                )
                .is_none());
        }
        Ok(())
    }
    #[test]
    fn rejects_bad_parameter_sets_and_drains_failed_workers() -> Result<()> {
        let mut input = &include_bytes!("fixtures/motion_qp.evh")[12..];
        let mut payload = vec![0; 65536];
        let mut pool = [Worker::new().context("test worker")?];
        let stride = 8 * 2048;
        let mut out = vec![MaybeUninit::uninit(); 4 * stride];
        for i in 0..2 {
            assert!(super::super::movie::packet(&mut input, &mut payload, i)?);
            let b: Vec<_> = payload[5..]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .take(payload[0] as usize)
                .collect();
            if i == 0 {
                assert!(slices(&b, 512, 128).is_err());
                assert!(slices(&b, 256, 127).is_err());
                for kind in [66, 68] {
                    let mut bad = b.clone();
                    let offset = bad
                        .windows(5)
                        .position(|w| w == [0, 0, 1, kind, 1])
                        .unwrap();
                    bad[offset + 5] ^= 1;
                    assert!(slices(&bad, 256, 128).is_err());
                    bad[offset + 4] = 0;
                    assert!(slices(&bad, 256, 128).is_err());
                    bad[offset + 3] = kind | 128;
                    bad[offset + 4] = 1;
                    assert!(slices(&bad, 256, 128).is_err());
                }
            }
            let (_, mut parts) = slices(&b, 256, 128)?;
            let poc = (i == 1).then_some(1);
            if i == 1 {
                assert!(decode(&parts, Some(2), 8, &mut pool, stride, &mut out).is_err());
            }
            parts.swap(0, 1);
            assert!(decode(&parts, poc, 8, &mut pool, stride, &mut out).is_err());
            parts.swap(0, 1);
            assert!(decode(&parts, poc, 8, &mut pool, stride, &mut out).is_ok());
            assert!(decode(&parts, poc, 8, &mut pool, stride, &mut out[..stride]).is_err());
        }
        Ok(())
    }
    #[test]
    fn callback_panics_and_inline_unwind_drain_before_reuse() -> Result<()> {
        let mut pool = [Worker::new().context("test worker")?];
        let mut slabs = [MaybeUninit::uninit(); 8];
        let (a, b) = slabs.split_at_mut(4);
        // Deliberately invalid internal strides exercise panic containment
        // independently of the untrusted syntax checks in decode().
        let mut parts = [a, b].map(|dst| Partition {
            slices: &[],
            dst,
            first: 0,
            count: 0,
            cols: 0,
            stride: 1,
            poc: None,
            strip: Default::default(),
            result: None,
        });
        parts[0].stride = 0;
        execute_batch(&mut parts, &mut pool)?;
        assert_eq!(
            parts[0].result.take().unwrap().unwrap_err().to_string(),
            "CABAC worker panicked"
        );
        parts[0].stride = 1;
        parts[1].stride = 0;
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_batch(&mut parts, &mut pool)
        }));
        assert!(panic.is_err());
        assert!(pool[0].slot.load(Ordering::Acquire).is_null());
        assert_eq!(parts[0].result.take().unwrap()?, (0, 0));
        parts[1].stride = 1;
        execute_batch(&mut parts, &mut pool)?;
        assert!(parts.iter().all(|p| matches!(&p.result, Some(Ok((0, 0))))));
        Ok(())
    }
    #[test]
    fn cpu_upload_probe() -> Result<()> {
        let gpu = super::super::Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let mut log = Vec::new();
        run(
            &gpu,
            &mut &include_bytes!("fixtures/motion_qp.evh")[..],
            &mut log,
        )?;
        assert_eq!(String::from_utf8(log)?.lines().count(), 3);
        Ok(())
    }
}
