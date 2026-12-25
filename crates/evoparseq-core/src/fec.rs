//! Small systematic P/Q erasure code over GF(256), polynomial 0x11d.
//! Two parity rows recover any two erasures in a group of at most ten packets.
//! This is EvoParseq's packet format, not RFC 5510 wire compatibility.
use anyhow::{ensure, Result};
pub const GROUP: u16 = 10;
pub const OVERHEAD: usize = 4;
// Optional extension. The original packets stay in sequence order. Only
// the mapping of parity symbols changes, within a single transport unit.
pub(crate) const STRIPED: u8 = 0x80;
pub(crate) const BAND: u16 = 4 * GROUP;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stripe {
    pub start: u16,
    pub stride: u16,
    pub count: u16,
}

impl Stripe {
    // Keep the existing single unprotected remainder, so neither the
    // number of parity datagrams nor their maximum width increases.
    fn band(part: u16, parts: u16) -> Option<(u16, u16, u16)> {
        let start = part / BAND * BAND;
        let end = start
            .saturating_add(BAND)
            .min(parts - u16::from(parts % GROUP == 1));
        if part >= end {
            return None;
        }
        Some((start, end, (end - start).div_ceil(GROUP)))
    }

    fn lane(first: u16, end: u16, stride: u16) -> Self {
        Self {
            start: first,
            stride,
            count: (end - first).div_ceil(stride),
        }
    }

    pub fn end(self) -> u16 {
        self.start + (self.count - 1) * self.stride + 1
    }

    // Generate a row immediately after its last original was sent.
    pub fn finishing(sent: u16, parts: u16) -> Option<Self> {
        let last = sent.checked_sub(1)?;
        let (base, end, stride) = Self::band(last, parts)?;
        if sent <= end - stride {
            return None;
        }
        Some(Self::lane(base + (last - base) % stride, end, stride))
    }

    pub fn parse(payload: &[u8], start: u16, parts: u16, enabled: bool) -> Result<(Self, usize)> {
        if payload.get(1).is_none_or(|b| b & STRIPED == 0) {
            let (count, row) = validate(payload, start, parts)?;
            return Ok((
                Self {
                    start,
                    stride: 1,
                    count,
                },
                row,
            ));
        }
        ensure!(
            enabled
                && parts >= 12
                && payload.len() > OVERHEAD
                && payload.len() <= crate::protocol::MAX_PAYLOAD,
            "invalid striped FEC payload"
        );
        let (base, end, stride) =
            Self::band(start, parts).ok_or_else(|| anyhow::anyhow!("invalid FEC band"))?;
        let lane = Self::lane(start, end, stride);
        let row = payload[1] ^ STRIPED;
        ensure!(
            row < 2
                && start - base < stride
                && (2..=GROUP).contains(&lane.count)
                && lane.count == u16::from(payload[0]),
            "invalid FEC lane"
        );
        Ok((lane, usize::from(row)))
    }
}
const fn tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0; 512];
    let mut log = [0; 256];
    let mut value = 1u16;
    let mut i = 0;
    while i < 255 {
        exp[i] = value as u8;
        log[value as usize] = i as u8;
        value <<= 1;
        if value & 256 != 0 {
            value ^= 0x11d;
        }
        i += 1;
    }
    while i < 512 {
        exp[i] = exp[i - 255];
        i += 1;
    }
    (exp, log)
}
const TABLES: ([u8; 512], [u8; 256]) = tables();
fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        TABLES.0[usize::from(TABLES.1[a as usize]) + usize::from(TABLES.1[b as usize])]
    }
}
fn divide(a: u8, b: u8) -> u8 {
    debug_assert_ne!(b, 0);
    if a == 0 {
        0
    } else {
        TABLES.0[usize::from(TABLES.1[a as usize]) + 255 - usize::from(TABLES.1[b as usize])]
    }
}
fn subtract(symbol: &mut [u8], bytes: &[u8], coefficient: u8) -> Result<()> {
    ensure!(
        bytes.len() + 2 <= symbol.len(),
        "FEC source wider than parity"
    );
    let length = (bytes.len() as u16).to_be_bytes();
    for (dst, src) in symbol.iter_mut().zip(length.iter().chain(bytes)) {
        *dst ^= if coefficient == 1 {
            *src
        } else {
            mul(*src, coefficient)
        };
    }
    Ok(())
}
pub fn encode_into<'a>(
    count: u16,
    row: u8,
    width: usize,
    source: impl Fn(u16) -> &'a [u8],
    out: &mut [u8],
) -> Result<()> {
    ensure!(
        (2..=GROUP).contains(&count)
            && row < 2
            && width > 0
            && width + OVERHEAD <= crate::protocol::MAX_PAYLOAD
            && out.len() == width + OVERHEAD,
        "invalid FEC dimensions"
    );
    out.fill(0);
    out[0] = count as u8;
    out[1] = row;
    for i in 0..count {
        subtract(
            &mut out[2..],
            source(i),
            if row == 0 { 1 } else { (i + 1) as u8 },
        )?;
    }
    Ok(())
}
pub fn encode<'a>(
    count: u16,
    row: u8,
    width: usize,
    source: impl Fn(u16) -> &'a [u8],
) -> Result<Vec<u8>> {
    ensure!(
        width <= crate::protocol::MAX_PAYLOAD,
        "FEC width exceeds packet limit"
    );
    let mut out = vec![0; width + OVERHEAD];
    encode_into(count, row, width, source, &mut out)?;
    Ok(out)
}
/// Exact parity wire cost for the existing fragment boundaries; no padding
/// to the negotiated maximum when all members of a group are shorter.
pub fn wire_cost(parts: u16, rows: u8, width: impl Fn(u16) -> usize) -> usize {
    if rows == 0 {
        return 0;
    }
    let mut total = 0;
    for start in (0..parts).step_by(usize::from(GROUP)) {
        let end = start.saturating_add(GROUP).min(parts);
        if end - start < 2 {
            continue;
        }
        let largest = (start..end).map(&width).max().unwrap_or(0);
        total += (largest + OVERHEAD + crate::protocol::HEADER + 64) * usize::from(rows.min(2));
    }
    total
}
pub fn validate(payload: &[u8], start: u16, parts: u16) -> Result<(u16, usize)> {
    ensure!(
        payload.len() > OVERHEAD && payload.len() <= crate::protocol::MAX_PAYLOAD,
        "invalid FEC payload"
    );
    let count = u16::from(payload[0]);
    ensure!(
        (2..=GROUP).contains(&count)
            && payload[1] < 2
            && start.is_multiple_of(GROUP)
            && start
                .checked_add(count)
                .is_some_and(|end| end <= parts && (count == GROUP || end == parts)),
        "invalid FEC group"
    );
    Ok((count, payload[1] as usize))
}
fn trim(mut symbol: Vec<u8>) -> Result<Vec<u8>> {
    let len = usize::from(u16::from_be_bytes([symbol[0], symbol[1]]));
    ensure!(
        len > 0 && len <= symbol.len() - 2,
        "invalid recovered FEC length"
    );
    symbol.copy_within(2..2 + len, 0);
    symbol.truncate(len);
    Ok(symbol)
}
pub fn recover<'a>(
    count: u16,
    rows: &[Option<Vec<u8>>; 2],
    source: impl Fn(u16) -> Option<&'a [u8]>,
) -> Result<Vec<(u16, Vec<u8>)>> {
    ensure!((2..=GROUP).contains(&count), "invalid FEC recovery count");
    let mut absent = [0; 2];
    let mut missing = 0;
    for i in 0..count {
        if source(i).is_none() {
            if missing == 2 {
                return Ok(Vec::new());
            }
            absent[missing] = i;
            missing += 1;
        }
    }
    if missing == 0 || (missing == 2 && rows.iter().any(Option::is_none)) {
        return Ok(Vec::new());
    }
    let Some(row) = rows.iter().position(Option::is_some) else {
        return Ok(Vec::new());
    };
    let parity = rows[row].as_ref().unwrap();
    ensure!(
        parity.len() > OVERHEAD && parity[0] == count as u8 && parity[1] == row as u8,
        "inconsistent FEC row"
    );
    let mut p = parity[2..].to_vec();
    for i in 0..count {
        if let Some(bytes) = source(i) {
            subtract(&mut p, bytes, if row == 0 { 1 } else { (i + 1) as u8 })?;
        }
    }
    if missing == 1 {
        if row == 1 {
            for byte in &mut p {
                *byte = divide(*byte, (absent[0] + 1) as u8);
            }
        }
        return Ok(vec![(absent[0], trim(p)?)]);
    }
    let second = rows[1].as_ref().unwrap();
    ensure!(
        row == 0 && second.len() == parity.len() && second[0] == parity[0] && second[1] == 1,
        "inconsistent FEC row pair"
    );
    let mut q = second[2..].to_vec();
    for i in 0..count {
        if let Some(bytes) = source(i) {
            subtract(&mut q, bytes, (i + 1) as u8)?;
        }
    }
    let a = (absent[0] + 1) as u8;
    let b = (absent[1] + 1) as u8;
    for (sum, weighted) in p.iter_mut().zip(&mut q) {
        let first = divide(*weighted ^ mul(b, *sum), a ^ b);
        *weighted = *sum ^ first;
        *sum = first;
    }
    Ok(vec![(absent[0], trim(p)?), (absent[1], trim(q)?)])
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stripe_partition_preserves_the_parity_budget_for_every_tail() {
        for parts in 12..=161u16 {
            let mut visits = vec![0; usize::from(parts)];
            let mut rows = 0;
            for sent in 1..=parts {
                let Some(lane) = Stripe::finishing(sent, parts) else {
                    continue;
                };
                assert_eq!(sent, lane.end());
                for i in 0..lane.count {
                    visits[usize::from(lane.start + i * lane.stride)] += 1;
                }
                for row in 0..2 {
                    let payload = [lane.count as u8, STRIPED | row, 0, 1, 7];
                    assert_eq!(
                        Stripe::parse(&payload, lane.start, parts, true).unwrap(),
                        (lane, row as usize)
                    );
                    assert!(Stripe::parse(&payload, lane.start, parts, false).is_err());
                }
                rows += 1;
            }
            if parts % GROUP == 1 {
                assert_eq!(visits.pop(), Some(0));
            }
            assert!(visits.iter().all(|&n| n == 1));
            let row_bytes = crate::protocol::HEADER + 64 + OVERHEAD + 1064;
            assert_eq!(wire_cost(parts, 2, |_| 1064), rows * 2 * row_bytes);
        }
        assert!(Stripe::finishing(0, 40).is_none());
        for (start, parts, count, row) in [
            (0, 40, 9, 0),
            (0, 40, 10, 2),
            (4, 40, 9, 1),
            (40, 41, 2, 0),
            (0, 11, 10, 0),
            (1, 12, 7, 0),
        ] {
            assert!(Stripe::parse(&[count, STRIPED | row, 0, 0, 1], start, parts, true).is_err());
        }
    }
    #[test]
    fn field_tables_match_polynomial_arithmetic() {
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                let (mut x, mut y, mut expected) = (u16::from(a), b, 0);
                while y != 0 {
                    if y & 1 != 0 {
                        expected ^= x as u8;
                    }
                    x <<= 1;
                    if x & 256 != 0 {
                        x ^= 0x11d;
                    }
                    y >>= 1;
                }
                assert_eq!(mul(a, b), expected);
                if b != 0 {
                    assert_eq!(divide(mul(a, b), b), a);
                }
            }
        }
        assert_eq!(mul(0x80, 2), 0x1d);
    }
    #[test]
    fn every_single_and_double_erasure_recovers_variable_packet_lengths() {
        let data: Vec<Vec<u8>> = (0..10)
            .map(|i| (0..i * 17 + 1).map(|j| (i * 37 + j) as u8).collect())
            .collect();
        let rows = [
            Some(encode(10, 0, 160, |i| &data[i as usize]).unwrap()),
            Some(encode(10, 1, 160, |i| &data[i as usize]).unwrap()),
        ];
        for first in 0..10 {
            for second in first..10 {
                for only_q in [false, true] {
                    if only_q && first != second {
                        continue;
                    }
                    let selected = if only_q {
                        [None, rows[1].clone()]
                    } else {
                        rows.clone()
                    };
                    let fixed = recover(10, &selected, |i| {
                        if i == first || i == second {
                            None
                        } else {
                            Some(&data[i as usize])
                        }
                    })
                    .unwrap();
                    assert_eq!(fixed.len(), if first == second { 1 } else { 2 });
                    for (i, bytes) in fixed {
                        assert_eq!(bytes, data[i as usize]);
                    }
                }
            }
        }
        assert!(recover(10, &rows, |i| if i < 3 {
            None
        } else {
            Some(&data[i as usize])
        })
        .unwrap()
        .is_empty());
        assert!(recover(10, &rows, |i| Some(&data[i as usize]))
            .unwrap()
            .is_empty());
        assert!(recover(10, &[None, None], |_| None).unwrap().is_empty());
        assert!(recover(10, &[rows[0].clone(), None], |i| if i < 2 {
            None
        } else {
            Some(&data[i as usize])
        })
        .unwrap()
        .is_empty());
    }
    #[test]
    fn malformed_groups_lengths_and_rows_are_rejected() {
        assert!(encode(1, 0, 3, |_| b"a").is_err());
        assert!(encode(2, 2, 3, |_| b"a").is_err());
        assert!(encode(2, 0, 1, |_| b"long").is_err());
        for (payload, start, parts) in [
            (&[0, 0, 0, 0, 1][..], 0, 10),
            (&[2, 2, 0, 0, 1], 0, 2),
            (&[2, 0, 0, 0, 1], 1, 3),
            (&[2, 0, 0, 0, 1], 0, 3),
            (&[2, 0, 0], 0, 2),
        ] {
            assert!(validate(payload, start, parts).is_err());
        }
        let good = encode(2, 0, 3, |_| b"abc").unwrap();
        assert_eq!(validate(&good, 0, 2).unwrap(), (2, 0));
        let mut bad = good.clone();
        bad[2..].fill(0);
        assert!(recover(2, &[Some(bad), None], |i| if i == 0 {
            None
        } else {
            Some(&b"abc"[..])
        })
        .is_ok()); // zero parity recovers the other identical symbol
        let mut bad = good.clone();
        bad[2] = 255;
        assert!(recover(2, &[Some(bad), None], |i| if i == 0 {
            None
        } else {
            Some(&b"abc"[..])
        })
        .is_err());
        assert!(recover(2, &[Some(good), Some(vec![2, 1, 0, 0, 0])], |_| None).is_err());
    }
    #[test]
    fn parity_wire_budget_tracks_actual_short_group_width_without_extra_padding() {
        assert_eq!(
            wire_cost(10, 0, |_| panic!("clean mode must not scan fragments")),
            0
        );
        assert_eq!(wire_cost(1, 2, |_| 3), 0);
        assert_eq!(
            wire_cost(10, 2, |_| 100),
            2 * (100 + OVERHEAD + crate::protocol::HEADER + 64)
        );
        assert_eq!(
            wire_cost(12, 1, |i| if i < 10 { 100 } else { 3 }),
            100 + 3 + 2 * (OVERHEAD + crate::protocol::HEADER + 64)
        );
    }
}
