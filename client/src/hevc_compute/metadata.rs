//! NVENC single-reference profile. Coordinates are 8x8 cells within a CTU.
//! All prediction reads CPU scratch. The mapped upload is strictly write-only.
use std::mem::MaybeUninit;

type Vector = [i16; 2];
const CELLS: usize = 16;
pub(super) const WORDS: usize = 49;
pub(super) const MAX_COLS: usize = 60;
const INTER: u16 = 1 << 12;
const SKIP: u16 = 2 << 12;
const ZERO: u16 = 1 << 14;

#[derive(Clone, Copy, Default)]
struct Cell {
    mv: Vector,
    // Four 4x4 segments, each storing left/top/coded in three bits.
    edges: u16,
    tag: u16,
}

impl Cell {
    fn inter(self) -> bool {
        self.tag & (INTER | SKIP) != 0
    }

    // Two 2-bit strengths per 8-pixel edge. Chroma uses only strong edges.
    fn strengths(self, other: Self, vertical: bool) -> u16 {
        let inter = self.inter();
        if inter != other.inter() {
            return 10;
        }
        if inter && (self.mv[0].abs_diff(other.mv[0]) >= 4 || self.mv[1].abs_diff(other.mv[1]) >= 4)
        {
            return 5;
        }
        let (step, neighbour, edge) = if vertical { (6, 3, 1) } else { (3, 6, 2) };
        let mut pair = 0;
        for half in 0..2 {
            let here = self.edges >> (half * step);
            let across = other.edges >> (half * step + neighbour);
            if here & edge != 0 {
                let strength = if inter {
                    u16::from((here | across) & 4 != 0)
                } else {
                    2
                };
                pair |= strength << (half * 2);
            }
        }
        pair
    }
}

// One strip per worker partition. Only the first four top tags of each
// first-row CTU need the preceding worker's last row after the normal join.
pub(super) struct Strip {
    top: [Cell; MAX_COLS * 4],
    bottom: [Cell; MAX_COLS * 4],
}

impl Default for Strip {
    fn default() -> Self {
        Self {
            top: [Cell::default(); MAX_COLS * 4],
            bottom: [Cell::default(); MAX_COLS * 4],
        }
    }
}

fn base(cols: usize, col: usize) -> usize {
    7 + cols * 8 + col * WORDS
}

impl Strip {
    pub(super) fn join(&self, above: &Self, cols: usize, out: &mut [MaybeUninit<u16>]) {
        for col in 0..cols {
            for x in 0..4 {
                let i = col * 4 + x;
                let top = self.top[i];
                out[base(cols, col) + x]
                    .write(top.tag | (top.strengths(above.bottom[i], false) << 4));
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Ctu {
    cells: [Cell; CELLS],
    left: [Cell; 4],
}

impl Ctu {
    pub(super) fn advance(&mut self) {
        for y in 0..4 {
            self.left[y] = self.cells[y * 4 + 3];
        }
        self.cells.fill(Cell::default());
    }

    fn candidate(&self, x: i32, y: i32) -> Option<Vector> {
        if !(0..4).contains(&y) {
            return None;
        }
        let cell = match x {
            -1 => self.left[y as usize],
            0..=3 => self.cells[y as usize * 4 + x as usize],
            _ => return None,
        };
        cell.inter().then_some(cell.mv)
    }

    fn predictor(&self, rect: [usize; 4], index: usize, merge: bool, exclude: usize) -> Vector {
        let [x, y, w, h] = rect.map(|n| n as i32);
        let a1 = self.candidate(x - 1, y + h - 1);
        if h == 4 {
            return if index == 0 && (!merge || exclude != 2) {
                a1.unwrap_or_default()
            } else {
                [0; 2]
            };
        }
        let a0 = self.candidate(x - 1, y + h);
        let b1 = self.candidate(x + w - 1, y - 1);
        let b0 = self.candidate(x + w, y - 1);
        let corner = self.candidate(x - 1, y - 1);
        if !merge {
            let a = a0.or(a1);
            let b = b0.or(b1).or(corner).filter(|v| Some(*v) != a);
            return if index == 0 {
                a.or(b)
            } else if a.is_some() {
                b
            } else {
                None
            }
            .unwrap_or_default();
        }
        let left = a1.filter(|_| exclude != 2);
        let top = b1.filter(|_| exclude != 1);
        let list = [
            left,
            top.filter(|_| top != left),
            b0.filter(|_| b0 != top),
            a0.filter(|_| a0 != left),
        ];
        let mut count = 0;
        for mv in list.into_iter().flatten() {
            if index == count {
                return mv;
            }
            count += 1;
        }
        if count == index && count < 4 && corner != left && corner != top {
            return corner.unwrap_or_default();
        }
        [0; 2]
    }

    pub(super) fn motion(
        &mut self,
        rect: [usize; 4],
        index: usize,
        exclude: usize,
        delta: Option<Vector>,
        skipped: bool,
    ) -> Option<()> {
        let [x, y, w, h] = rect;
        if x + w > 4 || y + h > 4 || w == 0 || h == 0 {
            return None;
        }
        let pred = self.predictor(rect, index, delta.is_none(), exclude);
        let d = delta.unwrap_or_default();
        let mv = [pred[0].wrapping_add(d[0]), pred[1].wrapping_add(d[1])];
        if mv == [i16::MIN; 2] {
            return None;
        }
        let mut tag = if skipped { SKIP } else { INTER };
        tag |= ((y * 4 + x) as u16) << 8;
        if mv == [0; 2] {
            tag |= ZERO;
        }
        for r in y..y + h {
            self.cells[4 * r + x..4 * r + x + w].fill(Cell { mv, tag, edges: 0 });
        }
        Some(())
    }

    pub(super) fn transform(&mut self, x: usize, y: usize, log: usize, coded_inter: bool) {
        let at = (y / 8) * 4 + x / 8;
        if log == 2 {
            let shift = ((y & 4) * 2 + (x & 4)) * 3 / 4;
            self.cells[at].edges |= (3 | (u16::from(coded_inter) << 2)) << shift;
            return;
        }
        let size = 1 << (log - 3);
        for j in 0..size {
            self.cells[at + 4 * j].edges |= 65;
            self.cells[at + j].edges |= 18;
            if coded_inter {
                for cell in &mut self.cells[at + 4 * j..at + 4 * j + size] {
                    cell.edges |= 2340;
                }
            }
        }
    }

    // Existing 49-word reservation: 16 descriptors, one fractional mask,
    // one signed vector pair per nonzero partition, indexed by its origin.
    pub(super) fn write(
        &self,
        dst: &mut [MaybeUninit<u16>],
        strip: &mut Strip,
        cols: usize,
        col: usize,
        defer_top: bool,
    ) -> Option<(usize, usize)> {
        let at = base(cols, col);
        let out = dst.get_mut(at..at + WORDS)?;
        let mut words = 17;
        let mut mask = 0u16;
        for (i, &cell) in self.cells.iter().enumerate() {
            let x = i % 4;
            let y = i / 4;
            let k = 4 * col + x;
            let left = if x == 0 {
                self.left[y]
            } else {
                self.cells[i - 1]
            };
            let tag = cell.tag | cell.strengths(left, true);
            if y == 0 && defer_top {
                strip.top[k] = Cell { tag, ..cell };
            } else {
                let top = if y == 0 {
                    strip.bottom[k]
                } else {
                    self.cells[i - 4]
                };
                out[i].write(tag | (cell.strengths(top, false) << 4));
            }
            if y == 3 {
                strip.bottom[k] = cell;
            }
            if cell.mv[0] & 7 != 0 && cell.mv[1] & 7 != 0 {
                mask |= 1 << i;
            }
            if cell.mv != [0; 2] && usize::from((tag >> 8) & 15) == i {
                out[17 + 2 * i].write(cell.mv[0] as u16);
                out[18 + 2 * i].write(cell.mv[1] as u16);
                words += 2;
            }
        }
        out[16].write(mask);
        Some((mask.count_ones() as usize, words))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_order_exclusion_and_wrapping_deltas() {
        let mut c = Ctu::default();
        for (x, y, v) in [(0, 1, 1), (0, 2, 2), (1, 0, 3), (2, 0, 4), (0, 0, 5)] {
            c.motion([x, y, 1, 1], 1, 0, Some([0, 0]), false).unwrap();
            c.cells[y * 4 + x].mv = [v, 0];
        }
        let rect = [1, 1, 1, 1];
        for (exclude, expected) in [
            (0, [1, 3, 4, 2, 0]),
            (1, [1, 4, 2, 5, 0]),
            (2, [3, 4, 2, 5, 0]),
        ] {
            for (i, v) in expected.into_iter().enumerate() {
                assert_eq!(c.predictor(rect, i, true, exclude), [v, 0]);
            }
        }
        assert_eq!(c.predictor(rect, 0, false, 0), [2, 0]);
        assert_eq!(c.predictor(rect, 1, false, 0), [4, 0]);
        c.cells[2].mv = [2, 0];
        assert_eq!(c.predictor(rect, 1, false, 0), [0, 0]);
        c.cells[0].mv = [1, 0];
        c.cells[8].mv = [1, 0];
        c.cells[2].mv = [3, 0];
        assert_eq!(c.predictor(rect, 2, true, 0), [0, 0]);
        let mut left = Ctu::default();
        left.motion([0, 0, 4, 4], 0, 0, Some([32767, -5]), false)
            .unwrap();
        left.advance();
        assert_eq!(left.predictor([0, 0, 4, 4], 0, true, 0), [32767, -5]);
        assert_eq!(left.predictor([0, 0, 4, 4], 0, true, 2), [0, 0]);
        left.motion([0, 0, 4, 4], 0, 0, Some([1, 4]), false)
            .unwrap();
        assert_eq!(left.cells[15].mv, [i16::MIN, -1]);
        assert!(left.motion([3, 0, 2, 1], 0, 0, None, true).is_none());
        assert!(Ctu::default()
            .motion(rect, 0, 0, Some([i16::MIN; 2]), false)
            .is_none());
    }

    #[test]
    fn strengths_match_independent_segment_rules() {
        for vertical in [true, false] {
            for inter in [false, true] {
                for neighbour in [false, true] {
                    for d in [0, 3, 4, 32767] {
                        for bits in 0..64u16 {
                            let mut a = Cell {
                                tag: if inter { SKIP } else { 0 },
                                ..Default::default()
                            };
                            let mut b = Cell {
                                tag: if neighbour { INTER } else { 0 },
                                mv: [0, d],
                                ..Default::default()
                            };
                            let mut expected = 0;
                            for half in 0..2 {
                                let segment = (bits >> (3 * half)) & 7;
                                let (q, p) = if vertical {
                                    (half * 6, 3 + half * 6)
                                } else {
                                    (half * 3, 6 + half * 3)
                                };
                                if segment & 1 != 0 {
                                    a.edges |= if vertical { 1 << q } else { 2 << q };
                                }
                                if segment & 2 != 0 {
                                    a.edges |= 4 << q;
                                }
                                if segment & 4 != 0 {
                                    b.edges |= 4 << p;
                                }
                                let strength = if inter != neighbour || (!inter && segment & 1 != 0)
                                {
                                    2
                                } else if inter
                                    && (d >= 4 || (segment & 1 != 0 && segment & 6 != 0))
                                {
                                    1
                                } else {
                                    0
                                };
                                expected |= strength << (half * 2);
                            }
                            assert_eq!(a.strengths(b, vertical), expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn packed_vectors_and_worker_seams_use_the_same_tags() {
        let mut upper = Ctu::default();
        upper
            .motion([0, 0, 4, 4], 0, 0, Some([3, -5]), false)
            .unwrap();
        upper.transform(0, 0, 5, true);
        let mut lower = Ctu::default();
        lower
            .motion([0, 0, 4, 4], 0, 0, Some([3, -5]), false)
            .unwrap();
        lower.transform(0, 0, 2, false);
        lower.transform(4, 0, 2, false);
        let mut strip = Strip::default();
        let mut serial = [MaybeUninit::new(0u16); 64];
        assert_eq!(
            upper.write(&mut serial, &mut strip, 1, 0, false),
            Some((16, 19))
        );
        let mut parallel = [MaybeUninit::new(0u16); 64];
        let mut second = Strip::default();
        lower.write(&mut parallel, &mut second, 1, 0, true).unwrap();
        second.join(&strip, 1, &mut parallel);
        lower.write(&mut serial, &mut strip, 1, 0, false).unwrap();
        // SAFETY: every word of both synthetic arrays was initialized to zero.
        let read = |v: MaybeUninit<u16>| unsafe { v.assume_init() };
        assert_eq!(serial.map(read), parallel.map(read));
        let words = serial.map(read);
        assert_eq!(words[15] & 0xf0, 0x50);
        assert_eq!(&words[31..34], &[65535, 3, (-5i16) as u16]);
        assert!(lower.write(&mut [], &mut second, 1, 0, true).is_none());
    }
}
