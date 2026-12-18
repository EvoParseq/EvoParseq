//! EvoHEVC synthetic HEVC compute conformance probe. No session inputs or decoder fallback.
//! The GPU verifies synthetic samples. Only a status word per test leaves the device.
mod kernel;
mod movie;
mod movie_kernel;
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{io::Write, path::PathBuf};
use windows::{
    core::{s, Interface, PCSTR},
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{Fxc::D3DCompile, *},
            Direct3D11::*,
            Dxgi::IDXGIAdapter,
        },
    },
};

const INTEL: u32 = 0x8086;
const AMD: u32 = 0x1002;
const BATCH: u32 = 64;
const PIXELS: u32 = 32 * 32;

// One independent 32x32 IDR per vector. Locally generated with libx265,
// decoded independently by FFmpeg. The GPU gets only Annex B bytes.
const VECTORS:[&[u8];7]=[
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9f\xa8\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9f\xa8\x00\x00\x03\x00\x00\x1e\xa0\x42\x08\x59\x6e\xae\x4c\x2b\x01\x68\x08\x00\x00\x03\x00\x08\x00\x00\x03\x00\x08\x40\x00\x00\x00\x01\x44\x01\xc0\x71\x81\xa4\x80\x00\x00\x01\x28\x01\xac\x7c\xe4\x4f\xff\xd2\x51\x47\xfc\x88\x8e\x5e\xee\xe3\x80",
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9d\xa8\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9d\xa8\x00\x00\x03\x00\x00\x1e\xa0\x42\x08\x4d\x96\xea\xe4\xc2\xb0\x16\x80\x80\x00\x00\x03\x00\x80\x00\x00\x03\x00\x84\x00\x00\x00\x01\x44\x01\xc0\x71\x81\xa4\x80\x00\x00\x01\x28\x01\xac\x7c\xe4\x4e\x8d\xeb\x0b\x1b\x90",
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9e\x28\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9e\x28\x00\x00\x03\x00\x00\x1e\x90\x08\x41\x0b\x2d\xd5\xc9\x85\x60\x2d\x01\x00\x00\x03\x00\x01\x00\x00\x03\x00\x01\x08\x00\x00\x00\x01\x44\x01\xc0\x70\x30\x60\x1a\x48\x00\x00\x01\x28\x01\xac\x7c\xe4\x4f\xff\xe6\xe9\xbd\xfe\xe3\xc9\x7f\x8a\x16",
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9f\xa8\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9f\xa8\x00\x00\x03\x00\x00\x1e\xa0\x42\x08\x59\x6e\xae\x4c\x2b\x01\x68\x08\x00\x00\x03\x00\x08\x00\x00\x03\x00\x08\x40\x00\x00\x00\x01\x44\x01\xc0\x71\x81\xa4\x80\x00\x00\x01\x28\x01\xac\x7c\xe9\xa7\xff\xfa\xe6\xe1",
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9d\xa8\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9d\xa8\x00\x00\x03\x00\x00\x1e\xa0\x42\x08\x4d\x96\xea\xe4\xc2\xb0\x16\xa1\x22\x01\x20\x80\x00\x00\x03\x00\x80\x00\x00\x03\x00\x84\x00\x00\x00\x01\x44\x01\xc0\x71\x81\xa4\x80\x00\x00\x01\x28\x01\xac\x7c\xe4\x4f\xff\xd1\xf4\xc7\xfc\x7e\x8e\x5e\xf0\xb1\x80",
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9c\x28\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9c\x28\x00\x00\x03\x00\x00\x1e\x90\x08\x41\x09\xb2\xdd\x5c\x98\x56\x02\xd4\x24\x40\x24\x10\x00\x00\x03\x00\x10\x00\x00\x03\x00\x10\x80\x00\x00\x00\x01\x44\x01\xc0\x70\x30\x60\x1a\x48\x00\x00\x01\x28\x01\xac\x7c\xe4\x4f\xff\xe6\xe9\xbd\xfe\xe5\xa9\x7f\x8a\x16",
b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x04\x08\x00\x00\x03\x00\x9f\xa8\x00\x00\x03\x00\x00\x1e\xba\x02\x40\x00\x00\x00\x01\x42\x01\x01\x04\x08\x00\x00\x03\x00\x9f\xa8\x00\x00\x03\x00\x00\x1e\xa0\x42\x08\x59\x6e\xae\x4c\x2b\x01\x68\x08\x00\x00\x03\x00\x08\x00\x00\x03\x00\xc8\x40\x00\x00\x00\x01\x44\x01\xc0\x71\x81\xa4\x80\x00\x00\x01\x28\x01\xac\x7c\xe9\x86\xa5\x48\x95\xc0",
];
const LABELS: [&str; 8] = [
    "420_red",
    "420_10_white",
    "444_blue",
    "420_black",
    "420_10_pq_red",
    "444_10_pq_blue",
    "420_ac",
    "truncated",
];
fn fixture_batch() -> Vec<u32> {
    let mut batch = vec![0; BATCH as usize * 64];
    for (i, slot) in batch.as_chunks_mut::<64>().0.iter_mut().enumerate() {
        let bytes = VECTORS.get(i % 8).copied().unwrap_or(&VECTORS[0][..50]);
        slot[0] = bytes.len() as u32;
        for (n, byte) in bytes.iter().enumerate() {
            slot[1 + n / 4] |= u32::from(*byte) << (8 * (n % 4));
        }
    }
    batch
}

#[derive(Clone, Copy)]
struct Layout {
    lanes: u32,
    x: u32,
    y: u32,
}
fn layouts(vendor: u32) -> [Layout; 2] {
    let common = Layout {
        lanes: 32,
        x: 16,
        y: 8,
    };
    if vendor == AMD {
        [
            common,
            Layout {
                lanes: 64,
                x: 32,
                y: 4,
            },
        ]
    } else {
        [
            Layout {
                lanes: 16,
                x: 8,
                y: 8,
            },
            common,
        ]
    }
}
struct Sequence {
    label: &'static str,
    bytes: &'static [u8],
    width: u32,
    height: u32,
    depth: u32,
    chroma: u32,
    golden: [u32; 4],
    frames: u32,
    change_at: u32,
}
const fn yuv(y: u32, u: u32, v: u32) -> u32 {
    y | (u << 10) | (v << 20)
}
const RED: u32 = yuv(81, 90, 240);
const BLUE: u32 = yuv(41, 240, 110);
const PQ_RED: u32 = yuv(327, 362, 963);
const SEQUENCES: &[Sequence] = &[
    Sequence {
        label: "main",
        bytes: include_bytes!("fixtures/main.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [RED, BLUE, RED, BLUE],
    },
    Sequence {
        label: "main10-pq",
        bytes: include_bytes!("fixtures/main10-pq.hevc"),
        width: 256,
        height: 128,
        depth: 10,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [PQ_RED, PQ_RED, PQ_RED, PQ_RED],
    },
    Sequence {
        label: "rext444",
        bytes: include_bytes!("fixtures/rext444.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 3,
        frames: 2,
        change_at: 1,
        golden: [RED, BLUE, RED, BLUE],
    },
    Sequence {
        label: "change",
        bytes: include_bytes!("fixtures/change.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [RED, RED, BLUE, BLUE],
    },
    Sequence {
        label: "change444",
        bytes: include_bytes!("fixtures/change444.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 3,
        frames: 2,
        change_at: 1,
        golden: [RED, RED, BLUE, BLUE],
    },
    Sequence {
        label: "fhd",
        bytes: include_bytes!("fixtures/fhd.hevc"),
        width: 1920,
        height: 1080,
        depth: 8,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [RED, RED, RED, RED],
    },
    Sequence {
        label: "vertical",
        bytes: include_bytes!("fixtures/vertical.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [RED, BLUE, RED, BLUE],
    },
    Sequence {
        label: "qhd",
        bytes: include_bytes!("fixtures/qhd.hevc"),
        width: 2560,
        height: 1440,
        depth: 8,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [yuv(126, 128, 128); 4],
    },
    Sequence {
        label: "slide60",
        bytes: include_bytes!("fixtures/slide60.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 1,
        frames: 60,
        change_at: 1,
        golden: [RED, BLUE, RED, BLUE],
    },
    Sequence {
        label: "boundary",
        bytes: include_bytes!("fixtures/boundary.hevc"),
        width: 256,
        height: 128,
        depth: 8,
        chroma: 1,
        frames: 2,
        change_at: 1,
        golden: [RED, BLUE, RED, BLUE],
    },
];
impl Sequence {
    fn upload(&self) -> Vec<u32> {
        // Only container bounds and test oracles. All NAL and CABAC work
        // belongs to the entropy shader. Only the verifier uses golden values.
        let mut words = vec![
            self.bytes.len() as u32,
            self.width,
            self.height,
            self.depth * 16
                + self.chroma
                + match self.label {
                    "vertical" => 256,
                    "slide60" => 768,
                    "boundary" => 2048,
                    _ => 0,
                },
        ];
        words.extend(self.golden);
        words.push(self.change_at);
        words.extend([yuv(81, 91, 239), yuv(41, 239, 111)]);
        words.extend(self.bytes.chunks(4).map(|part| {
            let mut word = [0; 4];
            word[..part.len()].copy_from_slice(part);
            u32::from_le_bytes(word)
        }));
        words
    }
}
const MAX_PACKET: usize = 8192;

// Only transport framing gets read here. NAL and slice parsing remain on the GPU.
fn read_packet(reader: &mut dyn std::io::Read, words: &mut [u32]) -> Result<()> {
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix)?;
    let len = u32::from_le_bytes(prefix) as usize;
    ensure!(
        (1..=MAX_PACKET).contains(&len) && words.len() == 11 + MAX_PACKET / 4,
        "invalid probe packet"
    );
    words[0] = len as u32;
    // SAFETY: u32 accepts any bit pattern. The exclusive byte view is
    // bounded by the payload capacity and ends before the D3D11 upload.
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(words[11..].as_mut_ptr().cast::<u8>(), len) };
    reader.read_exact(bytes)?;
    Ok(())
}
const HOST_SAMPLE: Sequence = Sequence {
    label: "host_nvenc",
    bytes: &[],
    width: 256,
    height: 128,
    depth: 8,
    chroma: 1,
    frames: 60,
    change_at: 30,
    golden: [RED, RED, BLUE, BLUE],
};
struct Kernels {
    entropy: ID3D11ComputeShader,
    reconstruct: ID3D11ComputeShader,
    verifier: ID3D11ComputeShader,
}
struct Gpu {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    nv_entropy: std::cell::OnceCell<ID3D11ComputeShader>,
}
impl Gpu {
    fn new(adapter: Option<&IDXGIAdapter>, kind: D3D_DRIVER_TYPE) -> Result<Self> {
        let mut device = None;
        let mut ctx = None;
        // SAFETY: explicit feature level and live COM output slots.
        unsafe {
            D3D11CreateDevice(
                adapter,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?;
        }
        Ok(Self {
            device: device.context("device")?,
            ctx: ctx.context("context")?,
            nv_entropy: std::cell::OnceCell::new(),
        })
    }
    fn shader(&self, layout: Layout, entry: PCSTR) -> Result<ID3D11ComputeShader> {
        self.compile(layout, entry, "")
    }
    fn compile(&self, layout: Layout, entry: PCSTR, extra: &str) -> Result<ID3D11ComputeShader> {
        let Layout { lanes, x, y } = layout;
        let src = format!(
            "#define GROUP_X {x}\n#define GROUP_Y {y}\n#define GROUP_LANES {lanes}\n{}\n{extra}",
            kernel::SOURCE
        );
        let mut blob = None;
        let mut diagnostic = None;
        let mut shader = None;
        // SAFETY: source is compiled from static program text and bounded
        // layouts, without a filesystem include handler or remote input.
        unsafe {
            let result = D3DCompile(
                src.as_ptr().cast(),
                src.len(),
                PCSTR::null(),
                None,
                None,
                entry,
                s!("cs_5_0"),
                if extra.is_empty() {
                    0
                } else {
                    windows::Win32::Graphics::Direct3D::Fxc::D3DCOMPILE_OPTIMIZATION_LEVEL0
                },
                0,
                &mut blob,
                Some(&mut diagnostic),
            );
            #[cfg(test)]
            if let Some(log) = diagnostic {
                eprintln!(
                    "{}",
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        log.GetBufferPointer().cast(),
                        log.GetBufferSize()
                    ))
                );
            }
            result?;
            let b = blob.context("bytecode")?;
            self.device.CreateComputeShader(
                std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize()),
                None,
                Some(&mut shader),
            )?;
        }
        shader.context("shader")
    }
    fn buffer(&self, words: u32, input: Option<&[u32]>) -> Result<ID3D11Buffer> {
        let mut out = None;
        ensure!(
            input.is_none_or(|v| v.len() == words as usize),
            "fixture size"
        );
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: words * 4,
            BindFlags: if input.is_some() {
                D3D11_BIND_SHADER_RESOURCE
            } else {
                D3D11_BIND_UNORDERED_ACCESS
            }
            .0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
            StructureByteStride: 4,
            ..Default::default()
        };
        let data = input.map(|v| D3D11_SUBRESOURCE_DATA {
            pSysMem: v.as_ptr().cast(),
            ..Default::default()
        });
        // SAFETY: the slice size matches ByteWidth for the synchronous upload.
        unsafe {
            self.device.CreateBuffer(
                &desc,
                data.as_ref().map(std::ptr::from_ref),
                Some(&mut out),
            )?;
        }
        out.context("buffer")
    }
    fn view(&self, buffer: &ID3D11Buffer) -> Result<ID3D11UnorderedAccessView> {
        let mut view = None;
        unsafe {
            self.device
                .CreateUnorderedAccessView(buffer, None, Some(&mut view))?;
        }
        view.context("view")
    }
    fn query(&self, kind: D3D11_QUERY) -> Result<ID3D11Query> {
        let mut out = None;
        unsafe {
            self.device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: kind,
                    MiscFlags: 0,
                },
                Some(&mut out),
            )?;
        }
        out.context("query")
    }
    fn nv_kernels(&self, layout: Layout) -> Result<Kernels> {
        if self.nv_entropy.get().is_none() {
            #[cfg(evohevc_embedded)]
            let entropy = {
                let mut shader = None;
                // SAFETY: build.rs emits the immutable cs_5_0 blob for this entry point.
                unsafe {
                    self.device.CreateComputeShader(
                        include_bytes!(concat!(env!("OUT_DIR"), "/nvEntropy.dxbc")),
                        None,
                        Some(&mut shader),
                    )?;
                }
                shader.context("embedded nv entropy")?
            };
            #[cfg(not(evohevc_embedded))]
            let entropy = self.shader(layout, s!("nvEntropy")).context("nv entropy")?;
            self.nv_entropy
                .set(entropy)
                .map_err(|_| anyhow::anyhow!("duplicate entropy shader"))?;
        }
        Ok(Kernels {
            entropy: self
                .nv_entropy
                .get()
                .context("missing entropy shader")?
                .clone(),
            reconstruct: self
                .shader(layout, s!("nvReconstruct"))
                .context("nv reconstruction")?,
            verifier: self
                .shader(layout, s!("nvVerify"))
                .context("nv verification")?,
        })
    }
    fn verify(&self, layout: Layout, log: &mut dyn Write) -> Result<()> {
        writeln!(log, "{}", json!({"stage":"prepare_intra_kernels"}))?;
        let baseline = Kernels {
            entropy: self.shader(layout, s!("entropy"))?,
            reconstruct: self.shader(layout, s!("reconstruct"))?,
            verifier: self.shader(layout, s!("verify"))?,
        };
        self.dispatch(layout, &baseline, None, None, log)?;
        writeln!(log, "{}", json!({"stage":"prepare_nvenc_kernels"}))?;
        let nv = self.nv_kernels(layout)?;
        let mut failures = 0;
        for seq in SEQUENCES {
            writeln!(
                log,
                "{}",
                json!({"nvenc_stream":seq.label,"pictures":seq.frames,"width":seq.width,"height":seq.height,"depth":seq.depth,"chroma":seq.chroma,"slices_per_picture":2})
            )?;
            if let Err(e) = self.dispatch(layout, &nv, Some(seq), None, log) {
                failures += 1;
                let hr = e
                    .downcast_ref::<windows::core::Error>()
                    .map(|error| error.code().0);
                writeln!(log, "{}", json!({"nvenc_failed":seq.label,"hresult":hr}))?;
            }
        }
        let mut fixture = &include_bytes!("fixtures/run60.au")[..];
        self.stream(layout, &nv, &mut fixture, log)?;
        ensure!(fixture.is_empty(), "unused packets");
        ensure!(failures == 0, "NVENC sequence verification failed");
        Ok(())
    }
    fn stream(
        &self,
        layout: Layout,
        nv: &Kernels,
        reader: &mut dyn std::io::Read,
        log: &mut dyn Write,
    ) -> Result<()> {
        writeln!(
            log,
            "{}",
            json!({"nvenc_stream":HOST_SAMPLE.label,"pictures":HOST_SAMPLE.frames,"packet_input":true})
        )?;
        self.dispatch(layout, nv, Some(&HOST_SAMPLE), Some(reader), log)
    }
    fn dispatch(
        &self,
        layout: Layout,
        program: &Kernels,
        seq: Option<&Sequence>,
        mut packets: Option<&mut dyn std::io::Read>,
        log: &mut dyn Write,
    ) -> Result<()> {
        let mut data = seq.map_or_else(fixture_batch, Sequence::upload);
        if packets.is_some() {
            data[3] |= 1024;
            data.resize(11 + MAX_PACKET / 4, 0);
        }
        let input = self.buffer(data.len() as u32, Some(&data))?;
        let jobs = self.buffer(
            seq.map_or(BATCH * 11, |s| {
                44 + s.width.div_ceil(32) * s.height.div_ceil(32)
            }),
            None,
        )?;
        let picture = self.buffer(seq.map_or(BATCH * PIXELS, |s| 2 * s.width * s.height), None)?;
        let names: &[&str] = if seq.is_some() {
            &["idr_top", "idr_bottom", "p_top", "p_bottom"]
        } else {
            &LABELS
        };
        let report = self.buffer(BATCH, None)?;
        let views = [
            Some(self.view(&jobs)?),
            Some(self.view(&picture)?),
            Some(self.view(&report)?),
        ];
        let timer = self.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
        let frames = seq.map_or(1, |s| s.frames);
        let times = (0..frames)
            .map(|_| -> Result<_> {
                Ok([
                    self.query(D3D11_QUERY_TIMESTAMP)?,
                    self.query(D3D11_QUERY_TIMESTAMP)?,
                    self.query(D3D11_QUERY_TIMESTAMP)?,
                ])
            })
            .collect::<Result<Vec<_>>>()?;
        let mut stamps = vec![[0u64; 3]; frames as usize];
        let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let mut failures = 0;
        // SAFETY: the diagnostic context is private, with three UAV slots.
        // Each entry point covers exactly the allocated records and pixels.
        unsafe {
            let mut srv = None;
            self.device
                .CreateShaderResourceView(&input, None, Some(&mut srv))?;
            let mut stage = None;
            let size = BATCH * 4;
            self.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut stage),
            )?;
            let stage = stage.context("synthetic output")?;
            let c = &self.ctx;
            c.CSSetShaderResources(0, Some(&[srv]));
            c.CSSetUnorderedAccessViews(0, 3, Some(views.as_ptr()), None);
            if let Some(view) = &views[0] {
                c.ClearUnorderedAccessViewUint(view, &[0; 4]);
            }
            c.Begin(&timer);
            for [start, middle, end] in &times {
                if let Some(reader) = packets.as_mut() {
                    if let Err(e) = read_packet(*reader, &mut data) {
                        c.End(&timer);
                        c.ClearState();
                        return Err(e);
                    }
                    // SAFETY: default structured buffer exactly matches data.
                    c.UpdateSubresource(&input, 0, None, data.as_ptr().cast(), 0, 0);
                }
                c.End(start);
                c.CSSetShader(&program.entropy, None);
                c.Dispatch(
                    if seq.is_some() {
                        2
                    } else {
                        BATCH / layout.lanes
                    },
                    1,
                    1,
                );
                c.End(middle);
                c.CSSetShader(&program.reconstruct, None);
                if let Some(s) = seq {
                    c.Dispatch(s.width.div_ceil(layout.x), s.height.div_ceil(layout.y), 1);
                } else {
                    c.Dispatch(32 / layout.x, 32 / layout.y, BATCH);
                }
                c.End(end);
                c.CSSetShader(&program.verifier, None);
                c.Dispatch(if seq.is_some() { 1 } else { BATCH / 32 }, 1, 1);
            }
            c.End(&timer);
            c.ClearState();
            c.CopyResource(&stage, &report);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(&stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let records = std::slice::from_raw_parts(mapped.pData.cast::<u32>(), BATCH as usize);
            let mut summary = [(0usize, 0u32); 8];
            for (i, &record) in records.iter().enumerate() {
                let entry = &mut summary[i % names.len()];
                entry.1 |= (record >> 16) & 0x7fff;
                entry.0 += if record >> 31 == 0 {
                    PIXELS as usize
                } else {
                    (record & 0xffff) as usize
                };
            }
            c.Unmap(&stage, 0);
            for (i, (errors, status)) in summary.into_iter().take(names.len()).enumerate() {
                failures += errors + usize::from(seq.is_some() && status != 0);
                writeln!(
                    log,
                    "{}",
                    json!({"case":names[i],"stage_code":status,"mismatches":errors})
                )?;
            }
            // Staging synchronization above follows all timestamp writes.
            c.GetData(
                &timer,
                Some(std::ptr::from_mut(&mut clock).cast()),
                std::mem::size_of_val(&clock) as u32,
                0,
            )?;
            for (set, values) in times.iter().zip(&mut stamps) {
                for (q, v) in set.iter().zip(values) {
                    c.GetData(q, Some(std::ptr::from_mut(v).cast()), 8, 0)?;
                }
            }
        }
        let micros = |i: usize| {
            let ticks = stamps.iter().try_fold(0u64, |sum, t| {
                (t[i] > 0).then_some(())?;
                sum.checked_add(t[i + 1].checked_sub(t[i])?)
            })?;
            (clock.Frequency > 0 && !clock.Disjoint.as_bool())
                .then(|| ticks as f64 * 1e6 / clock.Frequency as f64)
        };
        writeln!(
            log,
            "{}",
            json!({"batch":if seq.is_some(){frames}else{BATCH},"entropy_us":micros(0),"reconstruct_us":micros(1),"mismatches":failures})
        )?;
        ensure!(failures == 0, "HEVC synthetic pixel mismatch");
        Ok(())
    }
}

fn run_probe(
    log: &mut dyn Write,
    requested: &str,
    packets: Option<&mut dyn std::io::Read>,
) -> Result<()> {
    ensure!(
        matches!(requested, "intel" | "amd" | "all"),
        "Use intel, amd or all"
    );
    let mut found = 0;
    let mut failed = 0;
    for gpu in crate::gpu_windows::enumerate()? {
        let v = gpu.preference.vendor_id;
        let vendor = match v {
            INTEL => "intel",
            AMD => "amd",
            _ => continue,
        };
        if requested != "all" && requested != vendor {
            continue;
        }
        found += 1;
        writeln!(
            log,
            "{}",
            json!({"backend":"d3d11-compute","vendor":vendor,"adapter_index":found,"synthetic":true})
        )?;
        let a: IDXGIAdapter = gpu.handle.cast()?;
        let gpu = Gpu::new(Some(&a), D3D_DRIVER_TYPE_UNKNOWN)?;
        if let Some(reader) = packets {
            let layout = layouts(v)[0];
            writeln!(
                log,
                "{}",
                json!({"stage":"prepare_host_stream","x":layout.x,"y":layout.y})
            )?;
            let kernels = gpu.nv_kernels(layout)?;
            return gpu.stream(layout, &kernels, reader, log);
        }
        for layout in layouts(v) {
            writeln!(
                log,
                "{}",
                json!({"entropy_group":layout.lanes,"reconstruction_group":[layout.x,layout.y]})
            )?;
            if let Err(e) = gpu.verify(layout, log) {
                failed += 1;
                let hr = e
                    .downcast_ref::<windows::core::Error>()
                    .map(|error| error.code().0);
                writeln!(log, "{}", json!({"failed":true,"hresult":hr}))?;
            }
        }
    }
    ensure!(found > 0, "No matching hardware adapter");
    ensure!(failed == 0, "HEVC compute check failed");
    Ok(())
}
pub fn probe(requested: &str, source: Option<std::ffi::OsString>) -> Result<()> {
    diagnostic(requested, source, false)
}
pub fn video_probe(requested: &str, path: std::ffi::OsString) -> Result<()> {
    diagnostic(requested, Some(path), true)
}
fn diagnostic(requested: &str, source: Option<std::ffi::OsString>, video: bool) -> Result<()> {
    let dir =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Local app data unavailable")?)
            .join("EvoParseq");
    std::fs::create_dir_all(&dir)?;
    // Let a reader watch progress, but never truncate another running probe.
    use std::os::windows::fs::OpenOptionsExt;
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .share_mode(1 /* FILE_SHARE_READ */)
        .open(dir.join("evohevc.jsonl"))?;
    writeln!(
        log,
        "{}",
        json!({"backend":"EvoHEVC","probe_revision":2,"version":env!("CARGO_PKG_VERSION")})
    )?;
    let result = if video {
        std::fs::File::open(source.context("missing input")?)
            .map_err(anyhow::Error::from)
            .and_then(|mut file| movie::run(&mut log, requested, &mut file))
    } else {
        match source {
            None => run_probe(&mut log, requested, None),
            Some(path) if path == "-" => {
                run_probe(&mut log, requested, Some(&mut std::io::stdin().lock()))
            }
            Some(path) => std::fs::File::open(path)
                .map_err(anyhow::Error::from)
                .and_then(|mut file| run_probe(&mut log, requested, Some(&mut file))),
        }
    };
    writeln!(log, "{}", json!({"complete":true,"success":result.is_ok()}))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_packet_input() {
        let mut words = vec![0; 11 + MAX_PACKET / 4];
        for len in [0u32, 1, 8193, u32::MAX] {
            assert!(read_packet(&mut &len.to_le_bytes()[..], &mut words).is_err());
        }
        let mut packet = (MAX_PACKET as u32).to_le_bytes().to_vec();
        packet.resize(MAX_PACKET + 4, 0xab);
        read_packet(&mut packet.as_slice(), &mut words).unwrap();
        assert_eq!(words[0], 8192);
        assert_eq!(words.last(), Some(&0xabababab));
    }
    #[test]
    fn warp_reference_vectors() -> Result<()> {
        // CI software rasterizer only. Never used by probe() or live sessions.
        let gpu = Gpu::new(None, D3D_DRIVER_TYPE_WARP)?;
        let mut bytes = Vec::new();
        for layout in [layouts(INTEL)[0], layouts(INTEL)[1], layouts(AMD)[1]] {
            let r = gpu.verify(layout, &mut bytes);
            eprintln!("{}", String::from_utf8_lossy(&bytes));
            r?;
            bytes.clear();
        }
        assert!(run_probe(&mut bytes, "warp", None).is_err());
        Ok(())
    }
}
