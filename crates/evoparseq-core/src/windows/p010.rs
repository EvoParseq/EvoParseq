//! Direct conversion into the planes of an encoder-owned P010 or AYUV
//! texture. Separate draws avoid overlapping video views. No staging images.
use anyhow::{ensure, Context, Result};
use windows::{
    core::{s, Interface, PCSTR},
    Win32::Graphics::{
        Direct3D::{Fxc::D3DCompile, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST},
        Direct3D10::ID3D10Multithread,
        Direct3D11::*,
        Dxgi::Common::*,
    },
};

// Shader Model 5. BGRA UNORM sampling returns nonlinear RGB in logical
// channel order. BT.709 studio range, left-sited 4:2:0, six zero low bits.
const SOURCE: &str = r#"
Texture2D<float4> image : register(t0);
SamplerState linearClamp : register(s0);
struct Vertex { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
Vertex fullscreenVS(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.pos = float4(v.uv * float2(2,-2) + float2(-1,1), 0, 1);
    return v;
}
float luma(float3 rgb) { return dot(rgb, float3(0.2126,0.7152,0.0722)); }
uint yPlane(Vertex v) : SV_Target {
    float y = luma(image.SampleLevel(linearClamp,v.uv,0).rgb);
    return uint(round(64.0 + 876.0*y)) << 6;
}
uint2 uvPlane(Vertex v) : SV_Target {
    // At 1:1, bilinear filtering averages the two rows. The horizontal
    // taps form a 1:2:1 filter around the left luma sample.
    float2 left = v.uv - 0.5*ddx(v.uv);
    float3 rgb = 0.5*(image.SampleLevel(linearClamp,left,0).rgb +
                      image.SampleLevel(linearClamp,v.uv,0).rgb);
    float2 cbcr = (rgb.br - luma(rgb)) / float2(1.8556,1.5748);
    return uint2(round(512.0 + 896.0*cbcr)) << 6;
}
// DXGI FP16 is linear scRGB, where 1.0 corresponds to 80 cd/m^2.
// Convert primaries before the ST 2084 transfer and BT.2020 NCL matrix.
float3 pq2020(float2 uv) {
    float3 c = image.SampleLevel(linearClamp,uv,0).rgb;
    float3 rgb = float3(dot(c,float3(0.627404,0.329283,0.043313)),
                        dot(c,float3(0.069097,0.919540,0.011363)),
                        dot(c,float3(0.016391,0.088013,0.895596)));
    float3 p = pow(saturate(rgb * 0.008), 2610.0/16384.0);
    return pow((3424.0 + 2413.0*32.0*p)/(4096.0 + 2392.0*32.0*p),2523.0/32.0);
}
float luma2020(float3 rgb) { return dot(rgb,float3(0.2627,0.6780,0.0593)); }
uint hdrY(Vertex v) : SV_Target {
    return uint(round(64.0 + 876.0*luma2020(pq2020(v.uv)))) << 6;
}
uint2 hdrUV(Vertex v) : SV_Target {
    float2 left = v.uv - 0.5*ddx(v.uv);
    float3 rgb = 0.5*(pq2020(left)+pq2020(v.uv));
    float2 cbcr = (rgb.br - luma2020(rgb)) / float2(1.8814,1.4746);
    return uint2(round(512.0 + 896.0*cbcr)) << 6;
}
// DXGI AYUV as R8G8B8A8_UINT maps V, U, Y, A in that order.
uint4 packed444(Vertex v) : SV_Target {
    float3 rgb=image.SampleLevel(linearClamp,v.uv,0).rgb;
    float y=luma(rgb);
    float2 crcb=(rgb.rb-y)/float2(1.5748,1.8556);
    return uint4(round(128.0+224.0*crcb),round(16.0+219.0*y),255);
}
uint4 y410(float3 rgb,float y,float2 denom) {
    float2 uv=(rgb.br-y)/denom;
    return uint4(round(512+896*uv.x),round(64+876*y),round(512+896*uv.y),3);
}
uint4 sdr444(Vertex v):SV_Target {float3 rgb=image.SampleLevel(linearClamp,v.uv,0).rgb;return y410(rgb,luma(rgb),float2(1.8556,1.5748));}
uint4 pq444(Vertex v):SV_Target {float3 rgb=pq2020(v.uv);return y410(rgb,luma2020(rgb),float2(1.8814,1.4746));}
float4 sdrRgb(Vertex v):SV_Target {return float4(image.SampleLevel(linearClamp,v.uv,0).rgb,1);}
float4 pqRgb(Vertex v):SV_Target {return float4(pq2020(v.uv),1);}
"#;

fn compile<T>(entry: PCSTR, profile: PCSTR, create: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    let mut blob = None;
    // SAFETY: immutable built-in source, no include handler. The blob
    // outlives the synchronous shader creation and contains only bytecode.
    unsafe {
        let mut diagnostic = None;
        let result = D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            profile,
            0,
            0,
            &mut blob,
            Some(&mut diagnostic),
        );
        #[cfg(test)]
        if let (Err(_), Some(message)) = (&result, diagnostic) {
            let bytes = std::slice::from_raw_parts(
                message.GetBufferPointer().cast::<u8>(),
                message.GetBufferSize(),
            );
            eprintln!("{}", String::from_utf8_lossy(bytes));
        }
        result.context("video shader compilation")?;
        let blob = blob.context("missing video shader bytecode")?;
        create(std::slice::from_raw_parts(
            blob.GetBufferPointer().cast(),
            blob.GetBufferSize(),
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Path {
    Sdr,
    Hdr,
    Ayuv,
    Deep444 { hdr: bool, rgb: bool },
}
impl Path {
    pub(super) fn issue(self) -> crate::config::EncoderIssue {
        use crate::config::EncoderIssue::*;
        match self {
            Self::Sdr => TenBit,
            Self::Hdr => HdrFormat,
            Self::Ayuv | Self::Deep444 { .. } => Chroma,
        }
    }
}
pub(super) struct Converter {
    pub(super) path: Path,
    context: ID3D11DeviceContext1,
    lock: ID3D10Multithread,
    state: ID3DDeviceContextState,
    triangle: ID3D11VertexShader,
    y: ID3D11PixelShader,
    uv: Option<ID3D11PixelShader>,
    sampler: ID3D11SamplerState,
    width: u32,
    height: u32,
}

struct Restore<'a> {
    converter: &'a Converter,
    previous: Option<ID3DDeviceContextState>,
}
impl Drop for Restore<'_> {
    fn drop(&mut self) {
        // SAFETY: constructed immediately after Enter on the drawing thread.
        unsafe {
            self.converter
                .context
                .SwapDeviceContextState(self.previous.as_ref(), None);
            self.converter.lock.Leave();
        }
    }
}

impl Converter {
    pub(super) fn new(device: &ID3D11Device, width: u32, height: u32, path: Path) -> Result<Self> {
        // SAFETY: all output slots are initialized and belong to this device.
        unsafe {
            let triangle = compile(s!("fullscreenVS"), s!("vs_5_0"), |bytes| {
                let mut out = None;
                device.CreateVertexShader(bytes, None, Some(&mut out))?;
                out.context("missing video vertex shader")
            })?;
            let pixel = |bytes: &[u8]| {
                let mut out = None;
                device.CreatePixelShader(bytes, None, Some(&mut out))?;
                out.context("missing video pixel shader")
            };
            let (first, second) = match path {
                Path::Sdr => (s!("yPlane"), Some(s!("uvPlane"))),
                Path::Hdr => (s!("hdrY"), Some(s!("hdrUV"))),
                Path::Ayuv => (s!("packed444"), None),
                Path::Deep444 { hdr, rgb } => (
                    match (hdr, rgb) {
                        (false, false) => s!("sdr444"),
                        (true, false) => s!("pq444"),
                        (false, true) => s!("sdrRgb"),
                        (true, true) => s!("pqRgb"),
                    },
                    None,
                ),
            };
            let y = compile(first, s!("ps_5_0"), pixel)?;
            let uv = second
                .map(|entry| compile(entry, s!("ps_5_0"), pixel))
                .transpose()?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let context: ID3D11DeviceContext1 = device.GetImmediateContext()?.cast()?;
            let lock: ID3D10Multithread = context.cast()?;
            let mut state = None;
            device.cast::<ID3D11Device1>()?.CreateDeviceContextState(
                0,
                &[device.GetFeatureLevel()],
                D3D11_SDK_VERSION,
                &ID3D11Device::IID,
                None,
                Some(&mut state),
            )?;
            Ok(Self {
                path,
                context,
                lock,
                state: state.context("missing P010 context state")?,
                triangle,
                y,
                uv,
                sampler: sampler.context("missing P010 sampler")?,
                width,
                height,
            })
        }
    }

    fn target(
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
        // SAFETY: the format selects the video plane, mip 0.
        unsafe {
            device.CreateRenderTargetView(texture, Some(&desc), Some(&mut view))?;
        }
        view.context("missing encoder render target")
    }

    pub(super) fn convert(
        &self,
        device: &ID3D11Device,
        source: &ID3D11Texture2D,
        dest: &ID3D11Texture2D,
    ) -> Result<()> {
        let mut input = D3D11_TEXTURE2D_DESC::default();
        let mut output = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            source.GetDesc(&mut input);
            dest.GetDesc(&mut output);
        }
        ensure!(
            input.Format
                == (if matches!(self.path, Path::Hdr | Path::Deep444 { hdr: true, .. }) {
                    DXGI_FORMAT_R16G16B16A16_FLOAT
                } else {
                    DXGI_FORMAT_B8G8R8A8_UNORM
                })
                && input.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0,
            "capture surface cannot be sampled directly"
        );
        ensure!(
            output.Format
                == (match self.path {
                    Path::Ayuv => DXGI_FORMAT_AYUV,
                    Path::Deep444 { rgb: true, .. } => DXGI_FORMAT_R10G10B10A2_UNORM,
                    Path::Deep444 { rgb: false, .. } => DXGI_FORMAT_Y410,
                    _ => DXGI_FORMAT_P010,
                })
                && output.Width >= self.width
                && output.Height >= self.height
                && output.ArraySize == 1,
            "unexpected encoder surface"
        );
        if let Path::Deep444 { rgb, .. } = self.path {
            return self.draw(
                device,
                source,
                Self::target(
                    device,
                    dest,
                    if rgb {
                        DXGI_FORMAT_R10G10B10A2_UNORM
                    } else {
                        DXGI_FORMAT_R10G10B10A2_UINT
                    },
                )?,
                None,
            );
        }
        if self.path == Path::Ayuv {
            return self.draw(
                device,
                source,
                Self::target(device, dest, DXGI_FORMAT_R8G8B8A8_UINT)?,
                None,
            );
        }
        let y = Self::target(device, dest, DXGI_FORMAT_R16_UINT)?;
        let uv = Self::target(device, dest, DXGI_FORMAT_R16G16_UINT)?;
        self.draw(device, source, y, Some(uv))
    }

    fn draw(
        &self,
        device: &ID3D11Device,
        source: &ID3D11Texture2D,
        y: ID3D11RenderTargetView,
        uv: Option<ID3D11RenderTargetView>,
    ) -> Result<()> {
        let ctx = &self.context;
        let mut srv = None;
        // SAFETY: capture device shared with the encoder. Acquire every view before binding,
        // then release all references before the encoder takes the sample.
        unsafe {
            device.CreateShaderResourceView(source, None, Some(&mut srv))?;
            ensure!(srv.is_some(), "missing capture shader view");
            self.lock.Enter();
            let mut guard = Restore {
                converter: self,
                previous: None,
            };
            ctx.SwapDeviceContextState(&self.state, Some(&mut guard.previous));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.triangle, None);
            ctx.PSSetShaderResources(0, Some(&[srv]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let chroma = uv
                .zip(self.uv.as_ref())
                .map(|(plane, shader)| (plane, shader, 2));
            for (plane, shader, scale) in std::iter::once((y, &self.y, 1)).chain(chroma) {
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    Width: (self.width / scale) as f32,
                    Height: (self.height / scale) as f32,
                    MaxDepth: 1.,
                    ..Default::default()
                }]));
                ctx.OMSetRenderTargets(Some(&[Some(plane)]), None);
                ctx.PSSetShader(shader, None);
                ctx.Draw(3, 0);
            }
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.PSSetSamplers(0, Some(&[None]));
            ctx.PSSetShader(None, None);
            ctx.VSSetShader(None, None);
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "native-encoders"))]
mod tests {
    use super::*;
    #[test]
    fn rgb10_surface_is_leased_until_synchronous_completion() -> Result<()> {
        use super::super::{IMFDXGIBuffer, InputPool, Runtime, Video};
        let _runtime = unsafe { Runtime::start()? };
        let (device, _) = crate::encoder_test::texture();
        let mut pool = InputPool::rgb10(
            &device,
            Video {
                width: 128,
                height: 64,
                ..Default::default()
            },
        )?;
        let mut retained = None;
        let aborted = pool.acquire(&mut retained, true)?;
        let original = aborted.as_raw();
        drop(aborted);
        let sample = pool.acquire(&mut retained, true)?;
        assert_eq!(sample.as_raw(), original);
        assert!(pool.acquire(&mut retained, false).is_err());
        let texture = unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            assert_eq!(buffer.GetSubresourceIndex()?, 0);
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            ID3D11Texture2D::from_raw(raw)
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        assert_eq!(
            (desc.Width, desc.Height, desc.Format),
            (128, 64, DXGI_FORMAT_R10G10B10A2_UNORM)
        );
        assert_eq!(desc.CPUAccessFlags, 0);
        let id = sample.as_raw();
        retained = Some((sample, texture));
        assert!(pool.acquire(&mut retained, false).is_err());
        let reused = pool.acquire(&mut retained, true)?;
        assert_eq!(reused.as_raw(), id);
        assert!(retained.is_none());
        Ok(())
    }

    // Offline WARP only. Standalone integer targets exercise the same shaders
    // even on CI runners without planar P010 render-target support.
    #[test]
    fn studio_range_and_left_sited_uv_are_packed_into_high_bits() -> Result<()> {
        let (device, _) = crate::encoder_test::texture();
        let shader = Converter::new(&device, 4, 2, Path::Sdr).context("WARP converter creation")?;
        let ctx = &shader.context;
        unsafe {
            let make = |width, height, format, flags| {
                let mut out = None;
                device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        BindFlags: flags,
                        Usage: D3D11_USAGE_DEFAULT,
                        ..Default::default()
                    },
                    None,
                    Some(&mut out),
                )?;
                out.context("test texture")
            };
            let source = make(
                4,
                2,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            )?;
            let y = make(
                4,
                2,
                DXGI_FORMAT_R16_UINT,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let uv = make(
                2,
                1,
                DXGI_FORMAT_R16G16_UINT,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            assert!(shader.convert(&device, &source, &y).is_err());
            assert!(shader.convert(&device, &uv, &y).is_err());
            let read = |texture: &ID3D11Texture2D| -> Result<[u16; 4]> {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.Usage = D3D11_USAGE_STAGING;
                let mut temp = None;
                device.CreateTexture2D(&desc, None, Some(&mut temp))?;
                let temp = temp.unwrap();
                ctx.CopyResource(&temp, texture);
                let mut data = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&temp, 0, D3D11_MAP_READ, 0, Some(&mut data))?;
                let values = data.pData.cast::<[u16; 4]>().read_unaligned();
                ctx.Unmap(&temp, 0);
                Ok(values)
            };
            for (row, expected_y, expected_uv) in [
                (
                    [0u32, 0, 0xffffff, 0xffffff],
                    [64, 64, 940, 940],
                    [512, 512, 512, 512],
                ),
                ([0xff0000u32; 4], [250; 4], [409, 960, 409, 960]),
                ([0u32, 0, 0xff, 0], [64, 64, 127, 64], [512, 512, 736, 491]),
            ] {
                ctx.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_LINELIST,
                );
                let pixels = [row, row];
                ctx.UpdateSubresource(&source, 0, None, pixels.as_ptr().cast(), 16, 0);
                shader.draw(
                    &device,
                    &source,
                    Converter::target(&device, &y, DXGI_FORMAT_R16_UINT)?,
                    Some(Converter::target(&device, &uv, DXGI_FORMAT_R16G16_UINT)?),
                )?;
                assert_eq!(
                    ctx.IAGetPrimitiveTopology(),
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_LINELIST
                );
                assert_eq!(read(&y)?, expected_y.map(|v: u16| v << 6));
                assert_eq!(read(&uv)?, expected_uv.map(|v: u16| v << 6));
            }
            // Linear FP16 scRGB from desktop duplication. Test black, SDR
            // reference white, 1000 nits and the 10000-nit PQ endpoint.
            let hdr = Converter::new(&device, 4, 2, Path::Hdr)?;
            let fp = make(
                4,
                2,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            )?;
            assert!(hdr.convert(&device, &source, &y).is_err());
            for (half, code) in [(0u16, 64u16), (0x3c00, 490), (0x4a40, 723), (0x57d0, 940)] {
                let pixels = [[half; 4]; 8];
                ctx.UpdateSubresource(&fp, 0, None, pixels.as_ptr().cast(), 32, 0);
                hdr.draw(
                    &device,
                    &fp,
                    Converter::target(&device, &y, DXGI_FORMAT_R16_UINT)?,
                    Some(Converter::target(&device, &uv, DXGI_FORMAT_R16G16_UINT)?),
                )?;
                for value in read(&y)? {
                    assert_eq!(value & 63, 0);
                    assert!((value >> 6).abs_diff(code) <= 1);
                }
                assert_eq!(read(&uv)?, [512 << 6; 4]);
            }
            let packed = Converter::new(&device, 4, 2, Path::Ayuv)?;
            let output = make(
                4,
                2,
                DXGI_FORMAT_R8G8B8A8_UINT,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let pixels = [[0xff0000u32, 0xff, 0, 0xffffff]; 2];
            ctx.UpdateSubresource(&source, 0, None, pixels.as_ptr().cast(), 16, 0);
            packed.draw(
                &device,
                &source,
                Converter::target(&device, &output, DXGI_FORMAT_R8G8B8A8_UINT)?,
                None,
            )?;
            // Red followed immediately by blue. Chroma is independent per pixel.
            assert_eq!(read(&output)?, [0x66f0, 0xff3f, 0xf076, 0xff20]);
            for hdr in [false, true] {
                for rgb in [false, true] {
                    let path = Path::Deep444 { hdr, rgb };
                    let shader = Converter::new(&device, 4, 2, path)?;
                    let format = if rgb {
                        DXGI_FORMAT_R10G10B10A2_UNORM
                    } else {
                        DXGI_FORMAT_R10G10B10A2_UINT
                    };
                    let target = make(4, 2, format, D3D11_BIND_RENDER_TARGET.0 as u32)?;
                    shader.draw(
                        &device,
                        &source,
                        Converter::target(&device, &target, format)?,
                        None,
                    )?;
                    let data = read(&target)?;
                    assert_ne!(data[0..2], data[2..4]);
                    assert_eq!(path.issue(), crate::config::EncoderIssue::Chroma);
                }
            }
            assert_eq!(Path::Ayuv.issue(), crate::config::EncoderIssue::Chroma);
            assert_eq!(Path::Hdr.issue(), crate::config::EncoderIssue::HdrFormat);
            assert_eq!(Path::Sdr.issue(), crate::config::EncoderIssue::TenBit);
        }
        Ok(())
    }
}
