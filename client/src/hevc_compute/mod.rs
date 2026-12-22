//! Hybrid HEVC decoder. Offline verification and staging are isolated from live sessions.
mod cpu_probe;
mod live;
mod metadata;
pub(crate) use live::{Decoder, Prepared};
mod kernel;
mod movie;
mod movie_kernel;
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{io::Write, path::PathBuf};
use windows::{
    core::{s, PCSTR},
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
struct Gpu {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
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
        })
    }
    fn compile(&self, entry: PCSTR) -> Result<ID3D11ComputeShader> {
        let src = format!("{}\n{}", kernel::SOURCE, movie_kernel::SOURCE);
        #[cfg(test)]
        let src = format!("{src}\n{}", movie_kernel::SAO_TEST);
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
                0,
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
        json!({"backend":"EvoHEVC","probe_revision":3,"version":env!("CARGO_PKG_VERSION")})
    )?;
    let result = if video {
        std::fs::File::open(source.context("missing input")?)
            .map_err(anyhow::Error::from)
            .and_then(|mut file| movie::run(&mut log, requested, &mut file))
    } else {
        match source {
            None => {
                let targets: &[&str] = if requested == "all" {
                    &["intel", "amd"]
                } else {
                    &[requested]
                };
                let mut ran = false;
                for target in targets {
                    if requested == "all"
                        && !crate::gpu_windows::enumerate()?.iter().any(|g| {
                            g.preference.vendor_id == if *target == "intel" { INTEL } else { AMD }
                        })
                    {
                        continue;
                    }
                    movie::run(
                        &mut log,
                        target,
                        &mut &include_bytes!("fixtures/motion_qp.evh")[..],
                    )?;
                    ran = true;
                }
                ensure!(ran, "No matching hardware adapter");
                Ok(())
            }
            Some(path) if path == "-" => {
                movie::run(&mut log, requested, &mut std::io::stdin().lock())
            }
            Some(path) => std::fs::File::open(path)
                .map_err(anyhow::Error::from)
                .and_then(|mut file| movie::run(&mut log, requested, &mut file)),
        }
    };
    writeln!(log, "{}", json!({"complete":true,"success":result.is_ok()}))?;
    result
}
