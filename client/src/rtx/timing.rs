//! One outstanding timestamp interval, never a queue of frames.
use super::*;

const WINDOW: usize = 120;
#[derive(Default)]
struct History {
    values: Vec<u32>,
    next: usize,
}
impl History {
    fn record(&mut self, us: u32, report: &mut RtxReport) {
        if self.values.len() < WINDOW {
            self.values.push(us);
        } else {
            self.values[self.next] = us;
        }
        self.next = (self.next + 1) % WINDOW;
        report.samples = self.values.len() as u32;
        let mut sorted = [0; WINDOW];
        let sorted = &mut sorted[..self.values.len()];
        sorted.copy_from_slice(&self.values);
        sorted.sort_unstable();
        report.gpu_us_p50_p95_p99 =
            Some([50, 95, 99].map(|p| sorted[(sorted.len() * p).div_ceil(100) - 1]));
    }
}
pub(super) struct Clock {
    frequency: ID3D11Query,
    start: ID3D11Query,
    finish: ID3D11Query,
    pending: bool,
    stale: bool,
    history: History,
}
impl Clock {
    pub(super) unsafe fn new(device: &ID3D11Device) -> windows::core::Result<Self> {
        let query = |kind| {
            let mut out = None;
            device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: kind,
                    MiscFlags: 0,
                },
                Some(&mut out),
            )?;
            out.ok_or_else(windows::core::Error::from_thread)
        };
        Ok(Self {
            frequency: query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            start: query(D3D11_QUERY_TIMESTAMP)?,
            finish: query(D3D11_QUERY_TIMESTAMP)?,
            pending: false,
            stale: false,
            history: History::default(),
        })
    }
    #[cfg(test)]
    pub(super) fn discarding_sample(&self) -> bool {
        self.pending && self.stale
    }
    pub(super) fn reset(&mut self) {
        self.stale = self.pending;
        self.history.values.clear();
        self.history.next = 0;
    }
    // Read only query metadata. Preserve S_FALSE, which Result<()> would
    // collapse into success. Never loop, wait, map a texture or force a flush.
    unsafe fn poll(&self, ctx: &ID3D11DeviceContext) -> Option<Option<u32>> {
        let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let (mut a, mut b) = (0u64, 0u64);
        let read = |q: &ID3D11Query, ptr, len| {
            (ctx.vtable().GetData)(
                ctx.as_raw(),
                q.as_raw(),
                ptr,
                len,
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
            )
        };
        for (q, ptr, len) in [
            (
                &self.frequency,
                std::ptr::from_mut(&mut clock).cast(),
                std::mem::size_of_val(&clock) as u32,
            ),
            (&self.start, std::ptr::from_mut(&mut a).cast(), 8),
            (&self.finish, std::ptr::from_mut(&mut b).cast(), 8),
        ] {
            let status = read(q, ptr, len);
            if status == windows::Win32::Foundation::S_FALSE {
                return None;
            }
            if status.is_err() {
                return Some(None);
            }
        }
        Some(duration(clock, a, b))
    }
    pub(super) unsafe fn begin(
        &mut self,
        ctx: &ID3D11DeviceContext,
        report: &mut RtxReport,
    ) -> bool {
        if self.pending {
            let Some(sample) = self.poll(ctx) else {
                return false;
            };
            self.pending = false;
            if let Some(us) = sample.filter(|_| !self.stale) {
                self.history.record(us, report);
            }
            self.stale = false;
        }
        if !report.evaluated.is_multiple_of(4) {
            return false;
        }
        ctx.Begin(&self.frequency);
        ctx.End(&self.start);
        true
    }
    pub(super) unsafe fn end(&mut self, ctx: &ID3D11DeviceContext) {
        ctx.End(&self.finish);
        ctx.End(&self.frequency);
        self.pending = true;
    }
}
fn duration(clock: D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, a: u64, b: u64) -> Option<u32> {
    if clock.Disjoint.as_bool() || clock.Frequency == 0 || b <= a {
        return None;
    }
    u32::try_from(u128::from(b - a) * 1_000_000 / u128::from(clock.Frequency)).ok()
}
#[test]
fn rejects_disjoint_and_orders_the_latest_samples() {
    let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
    assert_eq!(duration(clock, 1, 2), None);
    clock.Frequency = 10_000_000;
    assert_eq!(duration(clock, 100, 10_100), Some(1000));
    assert_eq!(duration(clock, 2, 1), None);
    clock.Disjoint = true.into();
    assert_eq!(duration(clock, 1, 2), None);
    let mut history = History::default();
    let mut report = RtxReport::default();
    for us in 1..=140 {
        history.record(us, &mut report);
    }
    assert_eq!(report.samples, 120);
    assert_eq!(report.gpu_us_p50_p95_p99, Some([80, 134, 139]));
}
