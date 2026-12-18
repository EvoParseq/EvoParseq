//! Controlled HEVC stream for the isolated EvoHEVC compute probe.
//! No desktop access. Only the encoder's compressed bytes leave the GPU.
use crate::config::{Video, VideoCodec};
use anyhow::{ensure, Context, Result};
use std::io::Write;
use windows::{
    core::Interface,
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIAdapter},
        },
    },
};

fn plane(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    let mut view = None;
    // SAFETY: R8 and R8G8 select the Y and UV planes of a single-mip NV12 texture.
    unsafe {
        device.CreateRenderTargetView(texture, Some(&desc), Some(&mut view))?;
    }
    view.context("NV12 render target")
}

pub fn write_stream(out: &mut dyn Write) -> Result<()> {
    write_profile(out, false)
}

pub fn write_profile(out: &mut dyn Write, live: bool) -> Result<()> {
    let adapter = crate::gpu_windows::enumerate()?
        .into_iter()
        .find(|a| a.preference.vendor_id == 0x10de)
        .context("No NVIDIA adapter")?;
    let dxgi: IDXGIAdapter = adapter.handle.cast()?;
    let mut device = None;
    let mut ctx = None;
    // SAFETY: explicit hardware adapter, valid output slots and feature level.
    unsafe {
        D3D11CreateDevice(
            &dxgi,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
    }
    let device = device.context("D3D device")?;
    let ctx = ctx.context("D3D context")?;
    let video = Video {
        codec: VideoCodec::Hevc,
        evohevc: live,
        width: if live { 1920 } else { 256 },
        height: if live { 1080 } else { 128 },
        fps: 60,
        bitrate: 30_000_000,
        ..Video::default()
    };
    let mut texture = None;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: video.width,
        Height: video.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    // SAFETY: both planes are initialized below before the first encode.
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
    }
    let texture = texture.context("NV12 texture")?;
    let y = plane(&device, &texture, DXGI_FORMAT_R8_UNORM)?;
    let uv = plane(&device, &texture, DXGI_FORMAT_R8G8_UNORM)?;
    let mut encoder = crate::nvenc::Encoder::open(&device, video, 0)?;
    encoder.ensure_full();
    for frame in 0..60u64 {
        if live && frame == 40 {
            encoder.request_keyframe();
        }
        if frame == 0 || frame == 30 {
            let [l, u, v] = if frame == 0 {
                [81., 90., 240.]
            } else {
                [41., 240., 110.]
            };
            // SAFETY: same immediate context. The prior encode has completed
            // and unmapped the registered input before changing its contents.
            unsafe {
                ctx.ClearRenderTargetView(&y, &[l / 255., 0., 0., 0.]);
                ctx.ClearRenderTargetView(&uv, &[u / 255., v / 255., 0., 0.]);
            }
        }
        let (bytes, _) = encoder.encode(&texture, (frame + 1) * video.duration_100ns() as u64)?;
        ensure!(
            (1..=if live { 8_388_608 } else { 8192 }).contains(&bytes.len()),
            "unexpected diagnostic picture size"
        );
        out.write_all(&(bytes.len() as u32).to_le_bytes())?;
        out.write_all(&bytes)?;
        out.flush()?;
    }
    Ok(())
}
