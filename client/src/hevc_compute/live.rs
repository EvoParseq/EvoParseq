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

const STAGES: [&str; 12] = [
    "clear",
    "index",
    "entropy",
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
struct Timing {
    clock: ID3D11Query,
    stamps: Vec<ID3D11Query>,
    pending: Option<usize>,
    next: Instant,
    key: bool,
    output: bool,
    waits: u32,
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
            clock: gpu.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            stamps: (0..=STAGES.len())
                .map(|_| gpu.query(D3D11_QUERY_TIMESTAMP))
                .collect::<Result<_>>()?,
            pending: None,
            next: Instant::now(),
            key: false,
            output: false,
            waits: 0,
        })
    }
    fn begin(
        &mut self,
        ctx: &ID3D11DeviceContext,
        slot: usize,
        key: bool,
        output: bool,
        waited: bool,
    ) -> bool {
        self.waits += u32::from(waited);
        if self.pending == Some(slot) {
            self.log(ctx);
            self.pending = None;
        }
        let now = Instant::now();
        if self.pending.is_some() || now < self.next {
            return false;
        }
        self.pending = Some(slot);
        self.next = now + Duration::from_secs(1);
        self.key = key;
        self.output = output;
        // SAFETY: only one disjoint interval may be active on this context.
        unsafe {
            ctx.Begin(&self.clock);
            ctx.End(&self.stamps[0]);
        }
        true
    }
    fn log(&self, ctx: &ID3D11DeviceContext) {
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
                return;
            }
            for (q, v) in self.stamps.iter().zip(&mut ticks) {
                if ctx
                    .GetData(q, Some(std::ptr::from_mut(v).cast()), 8, flag)
                    .is_err()
                {
                    return;
                }
            }
        }
        if let Some(us) = intervals(&ticks, clock.Frequency) {
            let mut fields = serde_json::json!({"idr":self.key,"output":self.output,"total_us":us.iter().sum::<f64>(),"queue_waits":self.waits});
            for (name, t) in STAGES.iter().zip(us) {
                if (*name != "motion" || !self.key) && (*name != "display" || self.output) {
                    fields[*name] = serde_json::json!(t);
                }
            }
            crate::event_log::record("INFO", "evohevc_gpu_us", fields);
        }
    }
}
#[test]
fn gpu_intervals_reject_missing_or_reversed_ticks() {
    let mut ticks: [u64; 13] = std::array::from_fn(|i| 10 * (i as u64 + 1));
    assert_eq!(intervals(&ticks, 2_000_000).unwrap(), vec![5.0; 12]);
    assert!(intervals(&ticks, 0).is_none());
    assert!(intervals(&[], 1).is_none());
    ticks[5] = 1;
    assert!(intervals(&ticks, 1).is_none());
    ticks[0] = 0;
    assert!(intervals(&ticks, 1).is_none());
}

static CPU_ENTROPY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
const MAX: usize = crate::video_output::MAX_BYTES;
type View = Option<ID3D11UnorderedAccessView>;
pub(crate) struct Decoder {
    dxgi: IDXGIDevice2,
    done: [Completion; 2],
    slot: Option<usize>,
    timing: Option<Timing>,
    gpu: Gpu,
    shaders: [ID3D11ComputeShader; 11],
    cpu: Option<(super::cpu_probe::Upload, ID3D11ComputeShader)>,
    data: ID3D11Buffer,
    args: ID3D11Buffer,
    work: View,
    limits: Option<ID3D11Buffer>,
    input: Option<ID3D11ShaderResourceView>,
    pub(super) views: [View; 5],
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
        Self::with_entropy(device, ctx, width, height, Self::cpu_requested())
    }
    pub(crate) fn configure_entropy(requested: bool) {
        CPU_ENTROPY.get_or_init(|| requested);
    }
    pub(crate) fn cpu_requested() -> bool {
        CPU_ENTROPY.get().copied().unwrap_or_default()
    }
    pub(super) fn with_entropy(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        hybrid: bool,
    ) -> Result<Self> {
        ensure!(
            matches!((width, height), (1280, 720) | (1920, 1080))
                || (cfg!(test) && (width, height) == (256, 128)),
            "unsupported EvoHEVC dimensions"
        );
        let gpu = Gpu {
            device: device.clone(),
            ctx: ctx.clone(),
            nv_entropy: Default::default(),
        };
        #[cfg(not(evohevc_embedded))]
        let source = format!(
            "{}\n{}\n{}",
            super::movie_kernel::LIVE,
            super::movie_kernel::SOURCE,
            super::movie_kernel::OUTPUT
        );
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
                    gpu.compile(
                        super::layouts(super::AMD)[0],
                        windows::core::s!($name),
                        &source,
                    )
                    .context($name)?
                }
            }};
        }
        let shaders = [
            kernel!("movieIndex"),
            if hybrid {
                kernel!("cpuRows")
            } else {
                kernel!("movieEntropy")
            },
            kernel!("movieInverse"),
            kernel!("movieMotion"),
            kernel!("moviePredict"),
            kernel!("movieVertical"),
            kernel!("movieHorizontal"),
            kernel!("movieClassify"),
            kernel!("movieApply"),
            kernel!("liveFinish"),
            kernel!("liveDisplay"),
        ];
        let rows = height.div_ceil(32);
        let cpu = if hybrid {
            Some((
                super::cpu_probe::Upload::new(&gpu, (width / 32 * rows * 2048) as usize)?,
                kernel!("cpuBlocks"),
            ))
        } else {
            None
        };
        let pixels = rows * 32 * width;
        let words = 5 + MAX / 4;
        let data = gpu.buffer(words as u32, Some(&vec![0; words]))?;
        let mut input = None;
        // SAFETY: the structured upload buffer is owned for the entire session.
        unsafe {
            device.CreateShaderResourceView(&data, None, Some(&mut input))?;
        }
        let mut args = None;
        let mut limits = None;
        // SAFETY: the four GPU-generated words are DispatchIndirect XYZ
        // and a uniform loop bound. Neither buffer is CPU accessible.
        unsafe {
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                    MiscFlags: D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut args),
            )?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut limits),
            )?;
        }
        let args = args.context("EvoHEVC dispatch arguments")?;
        let mut work = None;
        // SAFETY: four typed u32 entries span both ordinary 16-byte buffers.
        unsafe {
            device.CreateUnorderedAccessView(
                &args,
                Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                    ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D11_BUFFER_UAV {
                            NumElements: 4,
                            ..Default::default()
                        },
                    },
                }),
                Some(&mut work),
            )?;
        }
        let columns = width / 32;
        let chunks = (96 * columns).div_ceil(64);
        let view = |n| gpu.view(&gpu.buffer(n, None)?).map(Some);
        let views = [
            view(256 + rows * ((3 + 192 + 32) * columns + chunks))?,
            view(pixels * 3 / 2)?,
            view(257)?,
            view(pixels * 3 / 2)?,
            None,
        ];
        Ok(Self {
            dxgi: device.cast()?,
            done: [Completion::new()?, Completion::new()?],
            slot: Some(0),
            timing: None,
            gpu,
            shaders,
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
    pub(crate) fn enable_timing(&mut self) {
        if crate::event_log::enabled() {
            self.timing = Timing::new(&self.gpu).ok();
        }
    }
    fn upload(&self, offset: u32, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let region = D3D11_BOX {
            left: offset,
            top: 0,
            front: 0,
            right: offset + bytes.len() as u32,
            bottom: 1,
            back: 1,
        };
        // SAFETY: bounded word-aligned range in a default-usage buffer.
        unsafe {
            self.gpu.ctx.UpdateSubresource(
                &self.data,
                0,
                Some(&region),
                bytes.as_ptr().cast(),
                0,
                0,
            );
        }
    }
    fn dispatch(&self, stage: usize, x: u32, y: u32, z: u32) {
        // SAFETY: all stages share the same device, resource layout and owner thread.
        unsafe {
            self.gpu.ctx.CSSetShader(&self.shaders[stage], None);
            self.gpu.ctx.Dispatch(x, y, z);
        }
    }
    pub(crate) fn submit(
        &mut self,
        bytes: &[u8],
        idr: bool,
        output: Option<(&ID3D11Texture2D, (u32, u32))>,
    ) -> Result<()> {
        ensure!((8..=MAX).contains(&bytes.len()), "invalid EvoHEVC packet");
        let seq = sequence_after(self.sequence, idr)?;
        let w = self.width;
        let rows = self.height.div_ceil(32);
        let area = w * rows * 32;
        let ctx = &self.gpu.ctx;
        let header = [
            bytes.len() as u32,
            self.sequence.unwrap_or(0),
            seq,
            w,
            self.height,
        ];
        let cpu_sample = if let Some((upload, _)) = &mut self.cpu {
            let start = Instant::now();
            let packed = upload.prepare(&self.gpu, bytes, idr, (w / 32) as usize, rows as usize)?;
            Some((start.elapsed(), packed, upload.uma()))
        } else {
            None
        };
        let slot = self.slot.context("EvoHEVC completion queue lost")?;
        let mut target = None;
        // SAFETY: prepare the transient view before consuming any event.
        if let Some((back, _)) = output {
            unsafe {
                self.gpu
                    .device
                    .CreateUnorderedAccessView(back, None, Some(&mut target))?;
            }
        }
        let waited = self.done[slot].acquire()?;
        // Never reuse an unsignalled slot after a device/queue failure.
        self.slot = None;
        self.views[4] = target;
        self.upload(0, header.map(u32::to_le_bytes).as_flattened());
        let aligned = bytes.len() & !3;
        self.upload(20, &bytes[..aligned]);
        if aligned != bytes.len() {
            let mut end = [0; 4];
            end[..bytes.len() - aligned].copy_from_slice(&bytes[aligned..]);
            self.upload(20 + aligned as u32, &end);
        }
        let measure = self
            .timing
            .as_mut()
            .is_some_and(|t| t.begin(ctx, slot, idr, output.is_some(), waited));
        if measure {
            if let Some((elapsed, (packed, workers), uma)) = cpu_sample {
                crate::event_log::record(
                    "INFO",
                    "evohevc_cpu_cabac",
                    serde_json::json!({"uma":uma,"workers":workers,"packed_bytes":packed,"elapsed_us":elapsed.as_micros(),"idr":idr}),
                );
            }
        }
        let stamp = |i: usize| {
            if measure {
                // SAFETY: indices correspond to the twelve dispatch boundaries.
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
            ctx.CSSetUnorderedAccessViews(0, 5, Some(self.views.as_ptr()), None);
            ctx.ClearUnorderedAccessViewUint(self.views[0].as_ref().unwrap(), &[0; 4]);
            // The IDR and first P overwrite both destinations after any
            // malformed chain. Further valid pictures consume signed high
            // halves and leave reconstructed 8-bit samples in every slot.
            if initialize_destination(self.sequence, idr) {
                ctx.ClearUnorderedAccessViewUint(self.views[1].as_ref().unwrap(), &[0; 4]);
            }
        }
        stamp(1);
        self.dispatch(0, header[0].div_ceil(128), 1, 1);
        stamp(2);
        // SAFETY: the work UAV is unbound before indirect dispatch.
        // Only 16 bytes of scheduling metadata are copied on the GPU.
        unsafe {
            ctx.ClearUnorderedAccessViewUint(self.work.as_ref().unwrap(), &[0; 4]);
            ctx.CSSetUnorderedAccessViews(5, 1, Some(std::ptr::from_ref(&self.work)), None);
            if let Some((upload, _)) = &self.cpu {
                ctx.CSSetShaderResources(1, Some(std::slice::from_ref(&upload.view)));
            }
            self.dispatch(1, rows, 1, 1);
            if let Some((_, blocks)) = &self.cpu {
                ctx.CSSetShader(blocks, None);
                ctx.Dispatch(w.div_ceil(1024), rows, 1);
                ctx.CSSetShaderResources(1, Some(&[None]));
            }
            stamp(3);
            ctx.CSSetUnorderedAccessViews(5, 1, Some([None].as_ptr()), None);
            ctx.CopyResource(self.limits.as_ref().unwrap(), &self.args);
            ctx.CSSetConstantBuffers(0, Some(std::slice::from_ref(&self.limits)));
            // The same input SRV and frame UAVs stay bound across all stages.
            // X spans 64 TUs, Y enumerates only occupied chunks across all slices.
            ctx.CSSetShader(&self.shaders[2], None);
            ctx.DispatchIndirect(&self.args, 0);
            stamp(4);
        }
        if !idr {
            self.dispatch(3, w / 8, rows * 4, 1);
        }
        stamp(5);
        self.dispatch(4, rows, 1, 1);
        stamp(6);
        self.dispatch(5, w.div_ceil(64), rows, 3);
        stamp(7);
        self.dispatch(6, w / 32, rows.div_ceil(2), 3);
        stamp(8);
        self.dispatch(7, w.div_ceil(64), 4 * rows, 3);
        stamp(9);
        self.dispatch(8, (area * 3 / 2).div_ceil(1024), 1, 1);
        stamp(10);
        self.dispatch(9, 1, 1, 1);
        stamp(11);
        if let Some((_, (width, height))) = output {
            self.dispatch(10, width.div_ceil(16), height.div_ceil(8), 1);
        }
        stamp(12);
        if measure {
            // SAFETY: matches the single Begin for this batch.
            unsafe {
                ctx.End(&self.timing.as_ref().unwrap().clock);
            }
        }
        let empty: [View; 5] = Default::default();
        // SAFETY: release all bindings before another frame or swap-chain resize.
        unsafe {
            ctx.CSSetUnorderedAccessViews(0, 5, Some(empty.as_ptr()), None);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetConstantBuffers(0, Some(&[None]));
            ctx.CSSetShader(None, None);
        }
        self.views[4] = None;
        // SAFETY: completion covers compute commands, not scanout or Present.
        if let Err(error) = unsafe { self.dxgi.EnqueueSetEvent(self.done[slot].0) } {
            // The interval is closed, but completion cannot be proven.
            // Retire this decoder; a CPU signal would permit unsafe reuse.
            self.timing = None;
            self.sequence = None;
            return Err(error.into());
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
    assert!(timer.begin(&gpu.ctx, 0, false, true, false));
    // SAFETY: close an isolated interval with the real timestamp layout.
    unsafe {
        for stamp in &timer.stamps[1..] {
            gpu.ctx.End(stamp);
        }
        gpu.ctx.End(&timer.clock);
        dxgi.EnqueueSetEvent(event.0)?;
    }
    assert!(!timer.begin(&gpu.ctx, 1, false, true, false));
    assert_eq!(timer.pending, Some(0));
    let waited = event.acquire()?;
    timer.next = Instant::now() + Duration::from_secs(60);
    assert!(!timer.begin(&gpu.ctx, 0, false, true, waited));
    assert!(timer.pending.is_none());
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
