//! D3D11 live path. No staging resource, read map or frame verification pass.
use super::Gpu;
use anyhow::{ensure, Context, Result};
use windows::Win32::Graphics::Direct3D11::*;

use std::time::{Duration, Instant};
use windows::{
    core::Interface,
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Graphics::Dxgi::IDXGIDevice2,
        System::Threading::{CreateEventW, WaitForSingleObject},
    },
};

// Limit outstanding compute batches independently of Present. Otherwise a
// busy swap chain can stop submitting presents while compute runs far ahead.
struct Completion(HANDLE);
impl Completion {
    fn new() -> Result<Self> {
        // SAFETY: private auto-reset event, initially available.
        Ok(Self(unsafe { CreateEventW(None, false, true, None)? }))
    }
    fn acquire(&self) -> Result<bool> {
        // SAFETY: owned for the entire wait on the decoder worker.
        unsafe {
            match WaitForSingleObject(self.0, 0) {
                WAIT_OBJECT_0 => Ok(false),
                WAIT_TIMEOUT if WaitForSingleObject(self.0, 2000) == WAIT_OBJECT_0 => Ok(true),
                _ => anyhow::bail!("EvoHEVC GPU completion unavailable"),
            }
        }
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

const STAGES: [&str; 14] = [
    "bind",
    "reset_metadata",
    "clear_picture",
    "unpack_rows",
    "unpack_blocks",
    "inverse",
    "motion",
    "predict",
    "vertical",
    "horizontal",
    "classify",
    "apply",
    "finish",
    "display",
];
// Reuse the two completion slots. Detailed samples use the existing
// stage timestamps. The other P pictures need just two timestamps.
struct Span {
    clock: ID3D11Query,
    start: ID3D11Query,
    end: ID3D11Query,
    active: bool,
}
impl Span {
    fn new(gpu: &Gpu) -> Result<Self> {
        Ok(Self {
            clock: gpu.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            start: gpu.query(D3D11_QUERY_TIMESTAMP)?,
            end: gpu.query(D3D11_QUERY_TIMESTAMP)?,
            active: false,
        })
    }
    fn take(&mut self, ctx: &ID3D11DeviceContext) -> Option<f64> {
        if !std::mem::take(&mut self.active) {
            return None;
        }
        let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let (mut a, mut b) = (0u64, 0u64);
        // SAFETY: the corresponding DXGI completion has already signalled.
        // Metadata only. Missing timestamps never trigger a poll, wait or flush.
        unsafe {
            let flag = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
            ctx.GetData(
                &self.clock,
                Some(std::ptr::from_mut(&mut clock).cast()),
                std::mem::size_of_val(&clock) as u32,
                flag,
            )
            .ok()?;
            if clock.Disjoint.as_bool() || clock.Frequency == 0 {
                return None;
            }
            ctx.GetData(
                &self.start,
                Some(std::ptr::from_mut(&mut a).cast()),
                8,
                flag,
            )
            .ok()?;
            ctx.GetData(&self.end, Some(std::ptr::from_mut(&mut b).cast()), 8, flag)
                .ok()?;
        }
        (a != 0 && b > a).then(|| (b - a) as f64 * 1e6 / clock.Frequency as f64)
    }
}
const WINDOW: usize = 120;
struct Tail {
    times: [u32; WINDOW],
    count: usize,
    missing: usize,
}
impl Tail {
    fn new() -> Self {
        Self {
            times: [0; WINDOW],
            count: 0,
            missing: 0,
        }
    }
    fn push(&mut self, value: Option<f64>) -> Option<serde_json::Value> {
        if let Some(us) = value.filter(|v| v.is_finite() && *v > 0.) {
            self.times[self.count] = us.round() as u32;
            self.count += 1;
        } else {
            self.missing += 1;
        }
        if self.count + self.missing < WINDOW {
            return None;
        }
        self.times[..self.count].sort_unstable();
        let at =
            |p: usize| (self.count != 0).then(|| self.times[(self.count * p).div_ceil(100) - 1]);
        let result = serde_json::json!({"samples":self.count,"missing":self.missing,"p50_us":at(50),"p95_us":at(95),"p99_us":at(99),"max_us":at(100)});
        self.count = 0;
        self.missing = 0;
        Some(result)
    }
}
#[test]
fn tails_keep_stalls_and_exclude_missing() {
    let mut t = Tail::new();
    for v in (2..=WINDOW).rev() {
        assert!(t.push(Some(v as f64)).is_none());
    }
    let r = t.push(Some(1.)).unwrap();
    assert_eq!(r["p50_us"], 60);
    assert_eq!(r["p95_us"], 114);
    assert_eq!(r["p99_us"], 119);
    assert_eq!(r["max_us"], 120);
    assert_eq!(r["missing"], 0);
    for _ in 1..WINDOW {
        assert!(t.push(None).is_none())
    }
    let missing = t.push(None).unwrap();
    assert_eq!(missing["missing"], WINDOW);
    assert!(missing["p99_us"].is_null());
    for _ in 1..WINDOW {
        assert!(t.push(None).is_none())
    }
    let partial = t.push(Some(87.)).unwrap();
    assert_eq!(partial["samples"], 1);
    assert_eq!(partial["p95_us"], 87);
    assert_eq!((t.count, t.missing), (0, 0));
}
// Conversion is ordered after the reconstruction event. Read metadata
// only after the *next* batch's event is acquired, never after the event
// that preceded the conversion. No extra event, flush or pixel readback.
#[derive(Default)]
struct OutputFence {
    next_batch: bool,
    waiting: Option<usize>,
}
impl OutputFence {
    fn acquired(&mut self, slot: usize) -> bool {
        if std::mem::take(&mut self.next_batch) {
            self.waiting = Some(slot);
            return false;
        }
        if self.waiting == Some(slot) {
            self.waiting = None;
            return true;
        }
        false
    }
}
#[test]
fn conversion_requires_a_later_reconstruction_fence() {
    for first in [0, 1] {
        let mut f = OutputFence::default();
        assert!(!f.acquired(first));
        f.next_batch = true;
        assert!(!f.acquired(first ^ 1));
        assert!(!f.acquired(first));
        assert!(f.acquired(first ^ 1));
        assert!(!f.acquired(first ^ 1));
    }
}
struct OutputTiming {
    span: Span,
    fence: OutputFence,
    next: Instant,
    size: (u32, u32),
}
impl OutputTiming {
    fn new(gpu: &Gpu) -> Result<Self> {
        Ok(Self {
            span: Span::new(gpu)?,
            fence: OutputFence::default(),
            next: Instant::now(),
            size: (0, 0),
        })
    }
    fn collect(&mut self, ctx: &ID3D11DeviceContext, slot: usize) {
        if self.fence.acquired(slot) {
            let elapsed = self.span.take(ctx);
            crate::event_log::record(
                "INFO",
                "evohevc_output_gpu_us",
                serde_json::json!({"conversion_us":elapsed,"width":self.size.0,"height":self.size.1}),
            );
        }
    }
}
// Offline only. Keep the 60 Hz and throughput benchmarks independent
// of the more intrusive per-stage timestamps.
#[derive(Default)]
struct Probe {
    window: Option<serde_json::Value>,
    stages: Option<Vec<Vec<f64>>>,
}
impl Probe {
    fn summary(&self) -> Option<serde_json::Value> {
        let rows = self.stages.as_ref()?;
        let mut report = serde_json::json!({});
        for (index, label) in STAGES.iter().enumerate() {
            report[*label] =
                super::movie::distribution(rows.iter().map(|row| row[index]).collect());
        }
        Some(report)
    }
}
#[test]
fn stage_summary_keeps_columns_and_reports_unavailable_samples() {
    let mut probe = Probe::default();
    assert!(probe.summary().is_none());
    probe.stages = Some(vec![]);
    assert!(probe.summary().unwrap()["motion"].is_null());
    probe.stages = Some(vec![
        (0..STAGES.len()).map(|i| i as f64).collect(),
        vec![20.; STAGES.len()],
    ]);
    let report = probe.summary().unwrap();
    assert_eq!(report["motion"]["p50_us"], 6.0);
    assert_eq!(report["predict"]["p50_us"], 7.0);
    assert_eq!(report["inverse"]["p95_us"], 20.0);
    assert_eq!(report["display"]["samples"], 2);
}
struct Timing {
    conversion: Option<OutputTiming>,
    spans: [Span; 2],
    tail: Tail,
    probe: Option<Box<Probe>>,
    clock: ID3D11Query,
    stamps: Vec<ID3D11Query>,
    pending: Option<usize>,
    next: Instant,
    key: bool,
    output: bool,
    waits: u32,
    picture_cleared: bool,
}
fn intervals(ticks: &[u64], frequency: u64) -> Option<Vec<f64>> {
    if frequency == 0 || ticks.len() != STAGES.len() + 1 || ticks[0] == 0 || !ticks.is_sorted() {
        return None;
    }
    Some(
        ticks
            .windows(2)
            .map(|p| (p[1] - p[0]) as f64 * 1e6 / frequency as f64)
            .collect(),
    )
}
impl Timing {
    fn new(gpu: &Gpu) -> Result<Self> {
        Ok(Self {
            spans: [Span::new(gpu)?, Span::new(gpu)?],
            tail: Tail::new(),
            conversion: None,
            probe: None,
            clock: gpu.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            stamps: (0..=STAGES.len())
                .map(|_| gpu.query(D3D11_QUERY_TIMESTAMP))
                .collect::<Result<_>>()?,
            pending: None,
            next: Instant::now(),
            key: false,
            output: false,
            waits: 0,
            picture_cleared: false,
        })
    }
    fn begin(
        &mut self,
        ctx: &ID3D11DeviceContext,
        slot: usize,
        key: bool,
        output: bool,
        waited: bool,
        picture_cleared: bool,
    ) -> bool {
        if let Some(conversion) = &mut self.conversion {
            conversion.collect(ctx, slot);
        }
        self.waits += u32::from(waited);
        if self.pending == Some(slot) {
            let total = self.log(ctx);
            if !self.key && (self.output || self.probe.is_none()) {
                self.observe(total);
            }
            self.pending = None;
        }
        if self.spans[slot].active {
            let total = self.spans[slot].take(ctx);
            self.observe(total);
        }
        let now = Instant::now();
        if self.pending.is_some() || now < self.next {
            return false;
        }
        self.pending = Some(slot);
        self.next = if self.probe.as_ref().is_some_and(|p| p.stages.is_some()) {
            now
        } else {
            now + Duration::from_secs(1)
        };
        self.key = key;
        self.picture_cleared = picture_cleared;
        self.output = output;
        // SAFETY: only one disjoint interval may be active on this context.
        unsafe {
            ctx.Begin(&self.clock);
            ctx.End(&self.stamps[0]);
        }
        true
    }
    fn observe(&mut self, total: Option<f64>) {
        if let Some(report) = self.tail.push(total) {
            if let Some(latest) = &mut self.probe {
                latest.window = Some(report)
            } else {
                crate::event_log::record("INFO", "evohevc_reconstruction_window", report);
            }
        }
    }
    fn log(&mut self, ctx: &ID3D11DeviceContext) -> Option<f64> {
        let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let mut ticks = [0u64; STAGES.len() + 1];
        // SAFETY: only timestamp metadata, after the corresponding DXGI
        // completion event. Never flush or block to obtain diagnostics.
        unsafe {
            let flag = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
            if ctx
                .GetData(
                    &self.clock,
                    Some(std::ptr::from_mut(&mut clock).cast()),
                    std::mem::size_of_val(&clock) as u32,
                    flag,
                )
                .is_err()
                || clock.Disjoint.as_bool()
                || clock.Frequency == 0
            {
                return None;
            }
            for (q, v) in self.stamps.iter().zip(&mut ticks) {
                if ctx
                    .GetData(q, Some(std::ptr::from_mut(v).cast()), 8, flag)
                    .is_err()
                {
                    return None;
                }
            }
        }
        if let Some(us) = intervals(&ticks, clock.Frequency) {
            let us_total = us.iter().sum::<f64>();
            if let Some(rows) = self.probe.as_mut().and_then(|p| p.stages.as_mut()) {
                if !self.key && self.output {
                    rows.push(us);
                }
                return Some(us_total);
            }
            let reconstruction_us = us[..STAGES.len() - 1].iter().sum::<f64>();
            let mut fields = serde_json::json!({"reconstruction_us":reconstruction_us,"idr":self.key,"output":self.output,"total_us":us_total,"queue_waits":self.waits,"picture_cleared":self.picture_cleared});
            for (name, t) in STAGES.iter().zip(&us) {
                if (*name != "clear_picture" || self.picture_cleared)
                    && (*name != "motion" || !self.key)
                    && (*name != "display" || self.output)
                {
                    fields[*name] = serde_json::json!(t);
                }
            }
            fields["unpack"] = serde_json::json!(us[3] + us[4]);
            crate::event_log::record("INFO", "evohevc_gpu_us", fields);
            return Some(us_total);
        }
        None
    }
}
#[test]
fn gpu_intervals_reject_missing_or_reversed_ticks() {
    let mut ticks: [u64; STAGES.len() + 1] = std::array::from_fn(|i| 10 * (i as u64 + 1));
    assert_eq!(
        intervals(&ticks, 2_000_000).unwrap(),
        vec![5.0; STAGES.len()]
    );
    assert!(intervals(&ticks, 0).is_none());
    assert!(intervals(&[], 1).is_none());
    ticks[5] = 1;
    assert!(intervals(&ticks, 1).is_none());
    ticks[0] = 0;
    assert!(intervals(&ticks, 1).is_none());
}

const MAX: usize = crate::video_output::MAX_BYTES;
type View = Option<ID3D11UnorderedAccessView>;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32_UINT,
};
fn compact_supported(device: &ID3D11Device) -> bool {
    let mut features = D3D11_FEATURE_DATA_D3D11_OPTIONS2::default();
    let mut support = D3D11_FEATURE_DATA_FORMAT_SUPPORT2 {
        InFormat: DXGI_FORMAT_R16_UINT,
        ..Default::default()
    };
    let mask =
        (D3D11_FORMAT_SUPPORT2_UAV_TYPED_LOAD.0 | D3D11_FORMAT_SUPPORT2_UAV_TYPED_STORE.0) as u32;
    // SAFETY: documented feature/structure pairs with exact sizes.
    unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D11_OPTIONS2,
                std::ptr::from_mut(&mut features).cast(),
                std::mem::size_of_val(&features) as u32,
            )
            .is_ok()
            && features.TypedUAVLoadAdditionalFormats.as_bool()
            && device
                .CheckFeatureSupport(
                    D3D11_FEATURE_FORMAT_SUPPORT2,
                    std::ptr::from_mut(&mut support).cast(),
                    std::mem::size_of_val(&support) as u32,
                )
                .is_ok()
            && support.OutFormatSupport2 & mask == mask
    }
}
pub(super) fn picture_view(
    device: &ID3D11Device,
    samples: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11UnorderedAccessView> {
    let mut buffer = None;
    let mut view = None;
    let bytes = if format == DXGI_FORMAT_R16_UINT { 2 } else { 4 };
    // SAFETY: each typed view spans one complete allocation. Width/height
    // were bounded before computing the padded 4:2:0 plane sizes.
    unsafe {
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: samples * bytes,
                BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut buffer),
        )?;
        let buffer = buffer.context("picture storage")?;
        device.CreateUnorderedAccessView(
            &buffer,
            Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_UAV {
                        NumElements: samples,
                        ..Default::default()
                    },
                },
            }),
            Some(&mut view),
        )?;
    }
    view.context("picture view")
}
#[derive(Debug)]
pub(super) enum CompactFailure {
    Unsupported,
    Allocation,
}
impl std::fmt::Display for CompactFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Unsupported => "r16_unsupported",
            Self::Allocation => "r16_allocation_failed",
        })
    }
}
impl std::error::Error for CompactFailure {}
fn references(
    device: &ID3D11Device,
    samples: u32,
    required_bits: Option<u32>,
) -> Result<([ID3D11UnorderedAccessView; 2], u32)> {
    let pair = |format| -> Result<_> {
        Ok([
            picture_view(device, samples, format)?,
            picture_view(device, samples, format)?,
        ])
    };
    if required_bits != Some(32) && compact_supported(device) {
        match pair(DXGI_FORMAT_R16_UINT) {
            Ok(views) => return Ok((views, 16)),
            Err(error) if required_bits == Some(16) => {
                return Err(error.context(CompactFailure::Allocation))
            }
            Err(_) => {}
        }
    }
    ensure!(
        required_bits.is_none_or(|bits| bits == 32),
        CompactFailure::Unsupported
    );
    Ok((pair(DXGI_FORMAT_R32_UINT)?, 32))
}
#[test]
fn prediction_edge_flags_leave_aligned_plane_origins_intact() {
    for x in (0u32..1920).step_by(4) {
        for flags in 0..8 {
            let descriptor = x
                | ((flags & 4) << 9)
                | (1076 << 11)
                | (26 << 22)
                | (2 << 28)
                | (2 << 30)
                | (flags & 3);
            assert_eq!(descriptor & 2044, x);
            assert_eq!((descriptor >> 11) & 2044, 1076);
            assert_eq!((descriptor >> 11) & 1, flags >> 2);
            assert_eq!((descriptor >> 22) & 63, 26);
            assert_eq!(descriptor & 3, flags & 3);
            for log in 2..=5 {
                let n = 1u32 << log;
                for axis in 0..=1 {
                    let extra = (descriptor >> axis) & 1;
                    let limit = (n - 1) | (extra << log);
                    assert_eq!(limit + 1, if flags & (1 << axis) == 0 { n } else { 2 * n });
                }
            }
        }
    }
}
#[test]
fn packed_filter_grid_and_indirect_lists_fit_every_profile() {
    for (width, height) in [
        (256u32, 128u32),
        (512, 288),
        (1024, 576),
        (1280, 720),
        (1920, 1080),
    ] {
        let cols = width / 32;
        let rows = height.div_ceil(32);
        for (maximum, chunk) in [(96, 64), (24, 16), (6, 4), (1, 1)] {
            let capacity = (96 * cols).div_ceil(64);
            let records = (maximum * cols).div_ceil(chunk);
            assert!(records <= capacity && records * rows <= 65535);
        }
        assert!(6 * rows * cols <= 65535);
        // Dense IDR and compact P lists must both fit a Y dispatch and
        // the low 16 bits of the CTU/strength record. The original packed
        // grid below is the baseline for per-plane edge coverage.
        let ctus = rows * cols;
        assert!(u16::try_from(ctus).is_ok());
        let packed = width + width / 2;
        let mut total = 0;
        for (sx, sy) in [(8, 4), (4, 8)] {
            assert_eq!(packed % (8 * sx), 0);
            let h = rows * 32;
            total += packed / (8 * sx) * h.div_ceil(8 * sy);
            let mut visits = [0u32; 3];
            for gy in 0..h.div_ceil(8 * sy) * 8 {
                for gx in 0..packed / sx {
                    let x = gx * sx;
                    let y = gy * sy;
                    if y >= h {
                        continue;
                    }
                    let plane = if x < width {
                        0
                    } else if y < h / 2 {
                        1
                    } else {
                        2
                    };
                    visits[plane] += 1;
                }
            }
            let y = width * h / (sx * sy);
            assert_eq!(visits, [y, y / 4, y / 4]);
            assert_eq!(visits, [32 * ctus, 8 * ctus, 8 * ctus]);
        }
        if width == 1920 {
            assert_eq!(total, 3060);
        }
    }
}
// Edge tags and motion vectors are followed by four transform lists,
// a fractional record per cell, six SAO records and one filter record per CTU.
pub(super) fn job_words(columns: u32, rows: u32) -> u32 {
    let chunks = (96 * columns).div_ceil(64);
    let per_ctu = 3 + 192 + 32 + 16 + 6 + 1;
    256 + rows * (per_ctu * columns + 4 * chunks)
}

#[test]
fn filter_groups_cover_ctu_edges_once_on_both_profiles() {
    for xe in [true, false] {
        for vertical in [true, false] {
            let mut visits = std::collections::BTreeSet::new();
            for lane in 0usize..if xe { 32 } else { 64 } {
                if lane < 32 {
                    let (x, y) = if vertical {
                        ((lane & 3) * 8, (lane >> 2) * 4)
                    } else {
                        ((lane & 7) * 4, (lane >> 3) * 8)
                    };
                    assert!(x < 32 && y < 32 && visits.insert((0, x, y)));
                }
                let uv = if xe { lane } else { lane.wrapping_sub(32) };
                if uv < 16 {
                    let i = uv & 7;
                    let (x, y) = if vertical {
                        ((i & 1) * 8, (i >> 1) * 4)
                    } else {
                        ((i & 3) * 4, (i >> 2) * 8)
                    };
                    assert!(x < 16 && y < 16 && visits.insert((1 + (uv >> 3), x, y)));
                }
            }
            assert_eq!(visits.len(), 48);
        }
    }
}

#[test]
fn active_sao_regions_cover_exactly_the_enabled_planes() {
    for active in 0u32..8 {
        let mut seen = [false; 192];
        let count = 4 * (active & 1) + (active >> 1).count_ones();
        for part in 0usize..6 {
            let plane = part.saturating_sub(3);
            if active & (1 << plane) == 0 {
                continue;
            }
            for lane in 0..32 {
                let x = if plane == 0 { (part & 1) * 2 } else { 0 } + (lane & 1);
                let y = ((part & 2) << 3) + (lane >> 1);
                let loc = [0, 128, 160][plane] + y * [4, 2, 2][plane] + x;
                assert!(!std::mem::replace(&mut seen[loc], true));
            }
        }
        assert_eq!(seen.iter().filter(|v| **v).count(), count as usize * 32);
        for (i, v) in seen.into_iter().enumerate() {
            assert_eq!(v, active & (1 << (i / 128 + i / 160)) != 0);
        }
    }
}

#[test]
fn xe_sparse_pairs_match_descending_level_order() {
    for mask in 0u32..=65535 {
        let mut rest = mask;
        let mut head = 0;
        let mut tail = mask.count_ones();
        while rest != 0 {
            let high = 31 - rest.leading_zeros();
            assert_eq!(head, (mask >> (high + 1)).count_ones());
            rest ^= 1 << high;
            head += 1;
            if rest != 0 {
                let low = rest.trailing_zeros();
                tail -= 1;
                assert_eq!(tail, (mask >> (low + 1)).count_ones());
                rest &= rest - 1;
            }
        }
        assert_eq!(head, tail);
    }
}
#[test]
fn full_partition_expansion_matches_scalar_addresses() {
    for width in [256usize, 512, 1024, 1280, 1920] {
        let stride = width / 8;
        let mut visited = vec![false; stride * 4];
        for i in 0..stride * 4 {
            let col = (i % stride) >> 2;
            let local = 4 * (i / stride) + (i & 3);
            let record = 16 * col + local;
            assert_eq!(record / 16, col);
            assert_eq!(4 * col + local % 4 + stride * (local / 4), i);
            assert!(!std::mem::replace(&mut visited[record], true));
            assert!(record + 1 < 4096);
        }
        assert!(visited.into_iter().all(|v| v));
    }
}
#[test]
fn interpolation_tiles_respect_visible_and_padded_extents() {
    for (width, height) in [(1920i32, 1080), (1280, 720), (256, 128)] {
        let area = width * ((height + 31) & !31);
        for (shift, w, h) in [(0, 17, 9), (1, 10, 6)] {
            let pitch = width >> shift;
            let rows = height >> shift;
            for x in [-1, 0, pitch - w, pitch - w + 1] {
                for y in [-1, 0, rows - h, rows - h + 1] {
                    let inside = x >= 0 && y >= 0 && x + w <= pitch && y + h <= rows;
                    for k in 0..w * h {
                        let xx = x + k % w;
                        let yy = y + k / w;
                        let expected = yy.clamp(0, rows - 1) * pitch + xx.clamp(0, pitch - 1);
                        let actual = if inside { yy * pitch + xx } else { expected };
                        assert_eq!(actual, expected);
                        if shift == 1 {
                            assert!(actual + area + area / 4 < area * 3 / 2);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn integer_motion_keeps_each_chroma_plane_inside_its_own_extent() {
    for width in [1280i32, 1920] {
        let height = if width == 1280 { 736 } else { 1088 };
        for x in [0, width - 8] {
            for y in [0, height - 8] {
                for dx in [-8, 0, 8] {
                    for dy in [-8, 0, 8] {
                        let fits = |x: i32, y: i32, w: i32, h: i32, n: i32| {
                            x >= 0 && y >= 0 && x + n <= w && y + n <= h
                        };
                        let inside = fits(x + dx, y + dy, width, height, 8);
                        assert_eq!(
                            inside,
                            fits((x + dx) / 2, (y + dy) / 2, width / 2, height / 2, 4)
                        );
                        if inside {
                            let delta = dy / 2 * (width / 2) + dx / 2;
                            for plane in [0, 1] {
                                let size = width * height / 4;
                                let base = width * height + plane * size;
                                let first = base + y / 2 * (width / 2) + x / 2 + delta;
                                assert!(first >= base && first + 3 * (width / 2) + 3 < base + size);
                            }
                        }
                    }
                }
            }
        }
    }
}
#[test]
fn nested_even_stages_preserve_sparse_integer_dot_products() {
    fn weight(k: usize, p: usize, n: usize) -> i32 {
        if k == 0 {
            return 64;
        }
        let basis = [
            90, 90, 90, 90, 89, 88, 87, 85, 83, 82, 80, 78, 75, 73, 70, 67, 64, 61, 57, 54, 50, 46,
            43, 38, 36, 31, 25, 22, 18, 13, 9, 4, 0,
        ];
        let angle = (k * (2 * p + 1) * (32 / n)) % 128;
        let a = angle.min(128 - angle);
        if a > 32 {
            -basis[64 - a]
        } else {
            basis[a]
        }
    }
    for n in [8usize, 16, 32] {
        for freq in [2, 4, 8, 16, 32].into_iter().filter(|v| *v <= n) {
            for bias in [64, 2048] {
                let term = |k: usize, p: usize| {
                    weight(k, p, n) * (if k.is_multiple_of(3) { -32768 } else { 32767 })
                };
                let mut out = [0; 32];
                let coeff = |k: usize| {
                    if k >= freq {
                        0
                    } else if k.is_multiple_of(3) {
                        -32768
                    } else {
                        32767
                    }
                };
                let dc = bias + term(0, 0);
                let a = coeff(n / 4);
                let b = 64 * coeff(n / 2);
                let c = coeff(3 * n / 4);
                let (o0, o1) = (83 * a + 36 * c, 36 * a - 83 * c);
                out[..4].copy_from_slice(&[dc + b + o0, dc - b + o1, dc - b - o1, dc + b - o0]);
                let mut width = 8;
                if n >= 16 {
                    let step = n / 8;
                    let [a, b, c, d] = [1, 3, 5, 7].map(|i| coeff(i * step));
                    let odds = [
                        89 * a + 75 * b + 50 * c + 18 * d,
                        75 * a - 18 * b - 89 * c - 50 * d,
                        50 * a - 89 * b + 18 * c + 75 * d,
                        18 * a - 50 * b + 75 * c - 89 * d,
                    ];
                    for (pos, odd) in odds.into_iter().enumerate() {
                        out[7 - pos] = out[pos] - odd;
                        out[pos] += odd;
                    }
                    width = 16;
                }
                while width <= n {
                    let step = n / width;
                    for p in 0..width / 2 {
                        let odd = (step..freq)
                            .step_by(2 * step)
                            .map(|k| term(k, p))
                            .sum::<i32>();
                        out[width - 1 - p] = out[p] - odd;
                        out[p] += odd;
                    }
                    width *= 2;
                }
                for (p, value) in out[..n].iter().enumerate() {
                    assert_eq!(*value, bias + (0..freq).map(|k| term(k, p)).sum::<i32>());
                }
            }
        }
    }
}

#[test]
fn gains_and_dc_match_both_integer_rounding_steps() {
    let table = super::kernel::SOURCE
        .split_once("inverseGain[30]={")
        .unwrap()
        .1
        .split_once('}')
        .unwrap()
        .0;
    let gains: Vec<i32> = table.split(',').map(|v| v.parse().unwrap()).collect();
    assert_eq!(gains.len(), 30);
    for (q, gain) in gains.into_iter().enumerate() {
        assert_eq!(gain, [40, 45, 51, 57, 64, 72][q % 6] * (16 << (q / 6)));
    }
    for value in -32768i32..=32767 {
        let vertical = ((64 + 64 * value) >> 7).clamp(-32768, 32767);
        assert_eq!(
            (2048 + 64 * vertical) >> 12,
            (2048 + 64 * ((64 + 64 * value) >> 7)) >> 12
        );
    }
}
#[test]
fn compact_coefficients_preserve_inverse_quantization() {
    for q in 0usize..=29 {
        let scale = [40i32, 45, 51, 57, 64, 72][q % 6] * (16i32 << (q / 6));
        for shift in 5u32..=8 {
            let inverse = |x: i32| ((x * scale + (1 << (shift - 1))) >> shift).clamp(-32768, 32767);
            for level in [-32767i32, -16385, -16384, 16383, 16384, 32767] {
                let stored = level.clamp(-16384, 16383) + 32768;
                assert!((256..=65535).contains(&stored));
                assert_eq!(inverse(level), inverse(stored - 32768));
            }
        }
    }
}

// Scalar submission metadata only. CABAC has already unmapped the existing
// upload resource. The previous GPU reference remains current until dispatch.
pub(crate) struct Prepared {
    header: [u32; 5],
    idr: bool,
    elapsed: Duration,
    packed: usize,
    workers: usize,
}

pub(crate) struct Decoder {
    pub(super) reference_bits: u32,
    dxgi: IDXGIDevice2,
    done: [Completion; 2],
    slot: Option<usize>,
    timing: Option<Timing>,
    gpu: Gpu,
    block_lanes: u32,
    shaders: [ID3D11ComputeShader; 18],
    cpu: super::cpu_probe::Upload,
    data: ID3D11Buffer,
    args: ID3D11Buffer,
    work: View,
    limits: Option<ID3D11Buffer>,
    input: Option<ID3D11ShaderResourceView>,
    pub(super) views: [View; 4],
    width: u32,
    height: u32,
    sequence: Option<u32>,
}

fn initialize_destination(last: Option<u32>, idr: bool) -> bool {
    idr || last == Some(0)
}

#[test]
fn reset_both_destinations_once_per_reference_chain() {
    assert!(initialize_destination(None, true));
    assert!(initialize_destination(Some(0), false));
    for seq in 1..=256 {
        assert!(!initialize_destination(Some(seq), false));
        assert!(initialize_destination(Some(seq), true));
    }
}

fn sequence_after(last: Option<u32>, idr: bool) -> Result<u32> {
    if idr {
        return Ok(0);
    }
    Ok(last.context("EvoHEVC needs an IDR")? % 256 + 1)
}

impl Decoder {
    pub(crate) fn new(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        ensure!(
            matches!((width, height), (1280, 720) | (1920, 1080)),
            "unsupported EvoHEVC dimensions"
        );
        Self::create(device, ctx, width, height, None)
    }
    pub(super) fn create(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        required_bits: Option<u32>,
    ) -> Result<Self> {
        Self::create_profile(
            device,
            ctx,
            width,
            height,
            required_bits,
            #[cfg(test)]
            false,
        )
    }
    pub(super) fn create_profile(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        required_bits: Option<u32>,
        #[cfg(test)] force_xe: bool,
    ) -> Result<Self> {
        ensure!(
            matches!(
                (width, height),
                (256, 128) | (512, 288) | (1024, 576) | (1280, 720) | (1920, 1080)
            ),
            "unsupported EvoHEVC dimensions"
        );
        let gpu = Gpu {
            device: device.clone(),
            ctx: ctx.clone(),
        };

        macro_rules! kernel {
            ($name:literal) => {{
                #[cfg(evohevc_embedded)]
                {
                    let mut shader = None;
                    // SAFETY: immutable bytecode generated by the Windows release build.
                    unsafe {
                        device.CreateComputeShader(
                            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".dxbc")),
                            None,
                            Some(&mut shader),
                        )?;
                    }
                    shader.context($name)?
                }
                #[cfg(not(evohevc_embedded))]
                {
                    gpu.compile(windows::core::s!($name)).context($name)?
                }
            }};
        }
        let dxgi: IDXGIDevice2 = device.cast()?;
        // SAFETY: query only the adapter belonging to this decoder device.
        let vendor =
            unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }.map_or(0, |d| d.VendorId);
        #[cfg(test)]
        let vendor = if force_xe { super::INTEL } else { vendor };
        let shaders = [
            kernel!("resetFrame"),
            kernel!("cpuRows"),
            kernel!("inverse4"),
            if vendor == super::INTEL {
                kernel!("movieMotionXe")
            } else {
                kernel!("movieMotion")
            },
            if vendor == super::INTEL {
                kernel!("moviePredictXe")
            } else {
                kernel!("moviePredict")
            },
            if vendor == super::INTEL {
                kernel!("movieVerticalXe")
            } else {
                kernel!("movieVertical")
            },
            if vendor == super::INTEL {
                kernel!("movieHorizontalXe")
            } else {
                kernel!("movieHorizontal")
            },
            kernel!("movieClassify"),
            kernel!("movieApply"),
            kernel!("liveFinish"),
            kernel!("liveDisplay"),
            if vendor == super::INTEL {
                kernel!("cpuBlocksXe")
            } else {
                kernel!("cpuBlocks")
            },
            if vendor == super::INTEL {
                kernel!("inverse8Xe")
            } else {
                kernel!("inverse8")
            },
            if vendor == super::INTEL {
                kernel!("inverse16Xe")
            } else {
                kernel!("inverse16")
            },
            if vendor == super::INTEL {
                kernel!("inverse32Xe")
            } else {
                kernel!("inverse32")
            },
            kernel!("nativeDisplay"),
            kernel!("fractionalMotion"),
            kernel!("upscaleDisplay"),
        ];
        let rows = height.div_ceil(32);
        let cpu = super::cpu_probe::Upload::new(&gpu, (width / 32 * rows * 2048) as usize)?;
        let pixels = rows * 32 * width;
        let data = gpu.buffer(5, Some(&[0; 5]))?;
        let mut input = None;
        // SAFETY: the structured upload buffer is owned for the entire session.
        unsafe {
            device.CreateShaderResourceView(&data, None, Some(&mut input))?;
        }
        let mut args = None;
        let mut limits = None;
        // SAFETY: the GPU-generated records are DispatchIndirect XYZ
        // and per-row uniform loop bounds. Neither buffer is CPU accessible.
        unsafe {
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 256,
                    BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                    MiscFlags: D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut args),
            )?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 256,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut limits),
            )?;
        }
        let args = args.context("EvoHEVC dispatch arguments")?;
        let mut work = None;
        // SAFETY: 64 typed u32 entries span both 256-byte buffers.
        unsafe {
            device.CreateUnorderedAccessView(
                &args,
                Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                    ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D11_BUFFER_UAV {
                            NumElements: 64,
                            ..Default::default()
                        },
                    },
                }),
                Some(&mut work),
            )?;
        }
        let columns = width / 32;
        let view = |n| gpu.view(&gpu.buffer(n, None)?).map(Some);
        let ([picture, prior], reference_bits) = references(device, pixels * 3 / 2, required_bits)?;
        let views = [
            view(job_words(columns, rows))?,
            Some(picture),
            view(257)?,
            Some(prior),
        ];
        Ok(Self {
            dxgi,
            reference_bits,
            done: [Completion::new()?, Completion::new()?],
            slot: Some(0),
            timing: None,
            gpu,
            shaders,
            block_lanes: if vendor == super::INTEL { 16 } else { 32 },
            cpu,
            args,
            work,
            limits,
            data,
            input,
            views,
            width,
            height,
            sequence: None,
        })
    }
    pub(super) fn measure_probe(&mut self, stages: bool) -> Result<()> {
        let mut timer = Timing::new(&self.gpu)?;
        timer.probe = Some(Box::new(Probe {
            window: None,
            stages: stages.then(Vec::new),
        }));
        self.timing = Some(timer);
        Ok(())
    }
    pub(super) fn probe_window(&mut self) -> Option<serde_json::Value> {
        self.timing.as_mut()?.probe.as_mut()?.window.take()
    }
    pub(super) fn finish_probe(mut self) -> Result<Option<serde_json::Value>> {
        // Consume the decoder so these auto-reset events cannot be reused.
        for slot in &self.done {
            slot.acquire()?;
        }
        if let Some(timer) = &mut self.timing {
            if timer.pending.is_some() && timer.probe.as_ref().is_some_and(|p| p.stages.is_some()) {
                timer.log(&self.gpu.ctx);
            }
            return Ok(timer.probe.as_ref().and_then(|p| p.summary()));
        }
        Ok(None)
    }
    pub(crate) fn enable_timing(&mut self) {
        if cfg!(test) || crate::event_log::enabled() {
            self.timing = Timing::new(&self.gpu).ok().map(|mut timer| {
                timer.conversion = OutputTiming::new(&self.gpu).ok();
                timer
            });
        }
    }
    fn dispatch(&self, stage: usize, x: u32, y: u32, z: u32) {
        // SAFETY: all stages share the same device, resource layout and owner thread.
        unsafe {
            self.gpu.ctx.CSSetShader(&self.shaders[stage], None);
            self.gpu.ctx.Dispatch(x, y, z);
        }
    }
    fn output_stage(&self, size: (u32, u32)) -> usize {
        if size == (self.width, self.height) {
            15
        } else if size.0 >= self.width && size.1 >= self.height {
            17
        } else {
            10
        }
    }
    // Same immediate context, ordered after reconstruction and before any
    // further reference rotation. No saved texture or extra picture queue.
    pub(crate) fn display_latest(
        &mut self,
        back: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<()> {
        ensure!(self.sequence.is_some(), "missing reconstructed picture");
        let ctx = &self.gpu.ctx;
        let mut target = None;
        // SAFETY: the decoder owns t0 and u1/u2 and the caller owns the
        // current output buffer. Release every binding before Present.
        unsafe {
            self.gpu
                .device
                .CreateUnorderedAccessView(back, None, Some(&mut target))?;
            let stage = self.output_stage(size);
            let capture = self
                .timing
                .as_mut()
                .and_then(|timer| timer.conversion.as_mut())
                .filter(|t| !t.span.active && Instant::now() >= t.next);
            if let Some(t) = capture.as_deref() {
                ctx.Begin(&t.span.clock);
                ctx.End(&t.span.start);
            }
            ctx.CSSetShaderResources(0, Some(std::slice::from_ref(&self.input)));
            ctx.CSSetUnorderedAccessViews(1, 2, Some(self.views[1..3].as_ptr()), None);
            ctx.CSSetUnorderedAccessViews(4, 1, Some(std::ptr::from_ref(&target)), None);
            ctx.CSSetShader(&self.shaders[stage], None);
            ctx.Dispatch(size.0.div_ceil(16), size.1.div_ceil(8), 1);
            if let Some(t) = capture {
                ctx.End(&t.span.end);
                ctx.End(&t.span.clock);
                t.span.active = true;
                t.fence.next_batch = true;
                t.size = size;
                t.next = Instant::now() + Duration::from_secs(1);
            }
            let empty: [View; 4] = Default::default();
            ctx.CSSetUnorderedAccessViews(1, 4, Some(empty.as_ptr()), None);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetShader(None, None);
        }
        Ok(())
    }
    pub(super) fn submit(
        &mut self,
        bytes: &[u8],
        idr: bool,
        output: Option<(&ID3D11Texture2D, (u32, u32))>,
        window: Option<(bool, (u32, u32))>,
    ) -> Result<()> {
        let prepared = self.prepare_picture(bytes, idr)?;
        self.submit_prepared(prepared, output, window)
    }
    pub(crate) fn prepare_picture(&mut self, bytes: &[u8], idr: bool) -> Result<Prepared> {
        ensure!((8..=MAX).contains(&bytes.len()), "invalid EvoHEVC packet");
        let seq = sequence_after(self.sequence, idr)?;
        let w = self.width;
        let header = [
            bytes.len() as u32,
            self.sequence.unwrap_or(0),
            seq,
            w,
            self.height,
        ];
        let start = Instant::now();
        let (packed, workers) =
            self.cpu
                .prepare(&self.gpu, bytes, seq, w as usize, self.height as usize)?;
        Ok(Prepared {
            header,
            idr,
            elapsed: start.elapsed(),
            packed,
            workers,
        })
    }
    pub(crate) fn submit_prepared(
        &mut self,
        prepared: Prepared,
        output: Option<(&ID3D11Texture2D, (u32, u32))>,
        window: Option<(bool, (u32, u32))>,
    ) -> Result<()> {
        let Prepared {
            header,
            idr,
            elapsed,
            packed,
            workers,
        } = prepared;
        let seq = header[2];
        let w = self.width;
        let rows = self.height.div_ceil(32);
        let ctx = &self.gpu.ctx;
        let slot = self.slot.context("EvoHEVC completion queue lost")?;
        let reset_picture = initialize_destination(self.sequence, idr);
        let mut target = None;
        // SAFETY: prepare the transient view before consuming any event.
        if let Some((back, _)) = output {
            unsafe {
                self.gpu
                    .device
                    .CreateUnorderedAccessView(back, None, Some(&mut target))?;
            }
        }
        let wait_start = Instant::now();
        let waited = self.done[slot].acquire()?;
        let wait_us = wait_start.elapsed().as_micros();
        // Never reuse an unsignalled slot after a device/queue failure.
        self.slot = None;

        // SAFETY: the five-word metadata buffer exactly matches this header.
        unsafe {
            ctx.UpdateSubresource(&self.data, 0, None, header.as_ptr().cast(), 0, 0);
        }
        let measure = self
            .timing
            .as_mut()
            .is_some_and(|t| t.begin(ctx, slot, idr, output.is_some(), waited, reset_picture));

        let brief =
            !measure && !idr && self.timing.is_some() && (output.is_some() || window.is_some());
        if brief {
            let span = &mut self.timing.as_mut().unwrap().spans[slot];
            // SAFETY: disjoint from the detailed interval and the prior slot use.
            unsafe {
                ctx.Begin(&span.clock);
                ctx.End(&span.start);
            }
            span.active = true;
        }
        let stamp = |i: usize| {
            if measure {
                // SAFETY: indices correspond to the sampled stage boundaries.
                unsafe {
                    ctx.End(&self.timing.as_ref().unwrap().stamps[i]);
                }
            }
        };
        if !idr {
            self.views.swap(1, 3);
        }
        // SAFETY: every UAV is a different buffer. No staging or CPU access flags.
        unsafe {
            ctx.CSSetShaderResources(0, Some(std::slice::from_ref(&self.input)));
            ctx.CSSetUnorderedAccessViews(0, 4, Some(self.views.as_ptr()), None);
            ctx.CSSetUnorderedAccessViews(5, 1, Some(std::ptr::from_ref(&self.work)), None);
            stamp(1);
            self.dispatch(0, 1, 1, 1);
            stamp(2);
            // The IDR and first P overwrite both destinations after any
            // malformed chain. Further valid pictures consume the tagged
            // residuals and leave reconstructed 8-bit samples in every slot.
            if reset_picture {
                ctx.ClearUnorderedAccessViewUint(self.views[1].as_ref().unwrap(), &[0; 4]);
            }
        }
        stamp(3);
        // SAFETY: the work UAV is unbound before indirect dispatch.
        // Only 256 bytes of scheduling metadata are copied on the GPU.
        unsafe {
            ctx.CSSetShaderResources(1, Some(std::slice::from_ref(&self.cpu.view)));
            self.dispatch(1, rows, 1, 1);
            stamp(4);
            self.dispatch(11, (w / 32).div_ceil(self.block_lanes), rows, 1);
            ctx.CSSetShaderResources(1, Some(&[None]));
            stamp(5);
            ctx.CSSetUnorderedAccessViews(5, 1, Some([None].as_ptr()), None);
            ctx.CopyResource(self.limits.as_ref().unwrap(), &self.args);
            ctx.CSSetConstantBuffers(0, Some(std::slice::from_ref(&self.limits)));
            // The same input SRV and frame UAVs stay bound across all stages.
            // Each Y record covers 64/16/4/1 TUs by size. Four 4x4 TUs share a group.
            for (size, stage) in [2, 12, 13, 14].into_iter().enumerate() {
                ctx.CSSetShader(&self.shaders[stage], None);
                ctx.DispatchIndirect(&self.args, (size * 16) as u32);
            }
            stamp(6);
        }
        if !idr {
            self.dispatch(3, w / 8, rows * 4, 1);
            // SAFETY: fifth indirect record, no bound work UAV.
            unsafe {
                ctx.CSSetShader(&self.shaders[16], None);
                ctx.DispatchIndirect(&self.args, 64);
            }
        }
        stamp(7);
        self.dispatch(4, rows, 2, 1);
        stamp(8);
        // Keep the two edge directions ordered. P pictures share one
        // compact CTU list, IDR has high density and uses a direct grid.
        for stage in [5, 6] {
            if idr {
                self.dispatch(stage, 1, (w / 32) * rows, 1);
            } else {
                // SAFETY: words 60..62 are the seventh unbound XYZ record.
                unsafe {
                    ctx.CSSetShader(&self.shaders[stage], None);
                    ctx.DispatchIndirect(&self.args, 60 * 4);
                }
            }
            stamp(stage + 4);
        }
        // SAFETY: the unbound work UAV holds a sixth XYZ record at word
        // 56. Both stages visit exactly the same active SAO regions.
        unsafe {
            for stage in [7, 8] {
                ctx.CSSetShader(&self.shaders[stage], None);
                ctx.DispatchIndirect(&self.args, 56 * 4);
                if stage == 7 {
                    stamp(11);
                }
            }
        }
        stamp(12);
        self.dispatch(9, 1, 1, 1);
        stamp(13);
        if let Some((_, (width, height))) = output {
            // Bind the swap-chain buffer only at final conversion.
            unsafe {
                ctx.CSSetUnorderedAccessViews(4, 1, Some(std::ptr::from_ref(&target)), None);
            }
            self.dispatch(
                self.output_stage((width, height)),
                width.div_ceil(16),
                height.div_ceil(8),
                1,
            );
        }
        stamp(14);
        if brief {
            let span = &self.timing.as_ref().unwrap().spans[slot];
            // SAFETY: exact pair for the short interval above.
            unsafe {
                ctx.End(&span.end);
                ctx.End(&span.clock);
            }
        }
        if measure {
            // SAFETY: matches the single Begin for this batch.
            unsafe {
                ctx.End(&self.timing.as_ref().unwrap().clock);
            }
        }
        // Slot 5 was explicitly unbound before CopyResource and DispatchIndirect.
        let empty: [View; 5] = Default::default();
        // SAFETY: release all bindings before another frame or swap-chain resize.
        unsafe {
            ctx.CSSetUnorderedAccessViews(0, 5, Some(empty.as_ptr()), None);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetConstantBuffers(0, Some(&[None]));
            ctx.CSSetShader(None, None);
        }

        // SAFETY: completion covers compute commands, not scanout or Present.
        if let Err(error) = unsafe { self.dxgi.EnqueueSetEvent(self.done[slot].0) } {
            // The interval is closed, but completion cannot be proven.
            // Retire this decoder; a CPU signal would permit unsafe reuse.
            self.timing = None;
            self.sequence = None;
            return Err(error.into());
        }
        if measure {
            let fullscreen = window.map(|v| v.0);
            let size = window
                .map(|v| v.1)
                .filter(|s| s.0 > 0 && s.1 > 0)
                .or_else(|| output.map(|v| v.1));
            crate::event_log::record(
                "INFO",
                "evohevc_cpu_cabac",
                serde_json::json!({"uma":self.cpu.uma(),"workers":workers,"packed_bytes":packed,"elapsed_us":elapsed.as_micros(),"gpu_slot_wait_us":wait_us,"picture_cleared":reset_picture,"reference_bits":self.reference_bits,"fullscreen":fullscreen,"output_width":size.map(|s|s.0),"output_height":size.map(|s|s.1),"native_output":size.map(|s|s==(w,self.height)),"idr":idr}),
            );
        }
        self.slot = Some(slot ^ 1);
        self.sequence = Some(seq);
        Ok(())
    }
}
#[test]
fn gpu_timing_waits_for_the_original_slot() -> Result<()> {
    let gpu = Gpu::new(
        None,
        windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
    )?;
    let dxgi: IDXGIDevice2 = gpu.device.cast()?;
    let event = Completion::new()?;
    assert!(!event.acquire()?);
    let mut timer = Timing::new(&gpu)?;
    assert!(timer.begin(&gpu.ctx, 0, false, true, false, false));
    // SAFETY: close an isolated interval with the real timestamp layout.
    unsafe {
        for stamp in &timer.stamps[1..] {
            gpu.ctx.End(stamp);
        }
        gpu.ctx.End(&timer.clock);
        dxgi.EnqueueSetEvent(event.0)?;
    }
    assert!(!timer.begin(&gpu.ctx, 1, false, true, false, false));
    assert_eq!(timer.pending, Some(0));
    let waited = event.acquire()?;
    timer.next = Instant::now() + Duration::from_secs(60);
    assert!(!timer.begin(&gpu.ctx, 0, false, true, waited, true));
    assert!(timer.pending.is_none());
    assert!(!timer.picture_cleared);
    let span = &mut timer.spans[1];
    // SAFETY: exercise the short timestamps in isolation, using the same
    // completion event as the renderer. No pixel resource is involved.
    unsafe {
        gpu.ctx.Begin(&span.clock);
        gpu.ctx.End(&span.start);
        gpu.ctx.End(&span.end);
        gpu.ctx.End(&span.clock);
        dxgi.EnqueueSetEvent(event.0)?;
    }
    span.active = true;
    let waited = event.acquire()?;
    assert!(!timer.begin(&gpu.ctx, 1, false, true, waited, false));
    assert!(!timer.spans[1].active);
    assert_eq!(timer.tail.count + timer.tail.missing, 2);
    picture_view(&gpu.device, 256 * 128, DXGI_FORMAT_R32_UINT)?;
    Ok(())
}
#[test]
fn live_reference_chain_wraps_without_aliasing_idr() {
    assert!(sequence_after(None, false).is_err());
    let mut last = sequence_after(None, true).unwrap();
    for i in 1..=768 {
        let next = sequence_after(Some(last), false).unwrap();
        assert_ne!(next, last);
        assert_ne!(next, 0);
        assert_eq!(next & 255, i & 255);
        last = next;
    }
    assert_eq!(sequence_after(Some(last), true).unwrap(), 0);
}
