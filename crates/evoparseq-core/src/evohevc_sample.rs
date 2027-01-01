//! Controlled HEVC stream for the isolated EvoHEVC compute probe.
//! No desktop access. Only the encoder's compressed bytes leave the GPU.
use crate::config::{Video, VideoCodec};
use anyhow::{ensure, Context, Result};
use mini_nvcodec::nvenc_sys::NV_ENC_MV_PRECISION as Mv;
use std::{
    fs::File,
    io::{Read, Write},
    time::Instant,
};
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
    sample(out, live, None)
}

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FRAME_BYTES: usize = (WIDTH * HEIGHT * 3 / 2) as usize;

struct Motion<R> {
    input: R,
    frames: usize,
    precision: Option<Mv>,
}

impl<R: Read> Motion<R> {
    fn new(input: R, size: u64, mode: &str) -> Result<Self> {
        let precision = match mode {
            "preset" => None,
            "quarter" => Some(Mv::QUARTER_PEL),
            "half" => Some(Mv::HALF_PEL),
            "full" => Some(Mv::FULL_PEL),
            _ => anyhow::bail!("expected preset, quarter, half or full"),
        };
        let frames = size / FRAME_BYTES as u64;
        ensure!(
            (2..=300).contains(&frames) && size == frames * FRAME_BYTES as u64,
            "expected 2 to 300 complete 1080p NV12 frames"
        );
        Ok(Self {
            input,
            frames: frames as usize,
            precision,
        })
    }

    fn run(
        mut self,
        out: &mut dyn Write,
        mut encode: impl FnMut(&[u8], u64) -> Result<(Vec<u8>, u128)>,
    ) -> Result<[u128; 4]> {
        let mut pixels = vec![0; FRAME_BYTES];
        let mut times = Vec::with_capacity(self.frames);
        for i in 1..=self.frames {
            self.input.read_exact(&mut pixels)?;
            let (bytes, us) = encode(&pixels, i as u64)?;
            write_picture(out, &bytes, true)?;
            times.push(us);
        }
        let first = times[0];
        let rest = &mut times[1..];
        rest.sort_unstable();
        let percentile = |p: usize| rest[(rest.len() * p).div_ceil(100) - 1];
        Ok([first, percentile(50), percentile(95), percentile(99)])
    }
}

/// Offline only. Never opens a desktop or a network session.
pub fn motion_probe(mode: &str, input: &str, output: &str) -> Result<()> {
    motion_files(mode, input, output, |out, motion| {
        sample(out, true, Some(motion))
    })
}

fn motion_files(
    mode: &str,
    input: &str,
    output: &str,
    encode: impl FnOnce(&mut File, Motion<File>) -> Result<()>,
) -> Result<()> {
    let file = File::open(input)?;
    let size = file.metadata()?.len();
    let motion = Motion::new(file, size, mode)?;
    write_new(std::path::Path::new(output), |out| encode(out, motion))
}

fn write_new(path: &std::path::Path, encode: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut out = File::create_new(path)?;
    let result = encode(&mut out);
    drop(out);
    if let Err(error) = result {
        std::fs::remove_file(path)
            .with_context(|| format!("{error:#}. Failed to remove partial motion sample"))?;
        return Err(error);
    }
    Ok(())
}

fn sample_profile(live: bool) -> Video {
    Video {
        codec: VideoCodec::Hevc,
        evohevc: live,
        width: if live { WIDTH } else { 256 },
        height: if live { HEIGHT } else { 128 },
        fps: 60,
        bitrate: 30_000_000,
        ..Video::default()
    }
}

fn sample(out: &mut dyn Write, live: bool, motion: Option<Motion<File>>) -> Result<()> {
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
    let video = sample_profile(live);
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
    if let Some(probe) = motion {
        ensure!(live, "motion sample requires the full HD profile");
        let mut encoder =
            crate::nvenc::Encoder::open_motion_probe(&device, video, probe.precision)?;
        encoder.ensure_full();
        let [first, median, p95, p99] = probe.run(out, |pixels, index| {
            // SAFETY: read_exact filled both planes of this tightly packed NV12
            // frame. Blocking encode unmapped the previous input before reuse.
            unsafe {
                ctx.UpdateSubresource(&texture, 0, None, pixels.as_ptr().cast(), WIDTH, 0);
            }
            let start = Instant::now();
            let (bytes, _) = encoder.encode(&texture, index * video.duration_100ns() as u64)?;
            Ok((bytes, start.elapsed().as_micros()))
        })?;
        eprintln!("encode_call_us first={first} subsequent_p50={median} p95={p95} p99={p99}");
        return Ok(());
    }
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
        write_picture(out, &bytes, live)?;
    }
    Ok(())
}

fn write_picture(out: &mut dyn Write, bytes: &[u8], live: bool) -> Result<()> {
    ensure!(
        (1..=if live { 8_388_608 } else { 8192 }).contains(&bytes.len()),
        "unexpected diagnostic picture size"
    );
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(bytes)?;
    Ok(out.flush()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new(label: &str) -> Result<Self> {
            let id = std::process::id();
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("evohevc-{label}-{id}-{stamp}"));
            std::fs::create_dir(&dir)?;
            Ok(Self(dir))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("input.nv12"));
            let _ = std::fs::remove_file(self.0.join("output.epq"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn nv12_file_matches_the_compute_profile_only() -> Result<()> {
        let small = sample_profile(false);
        assert_eq!(
            (small.width, small.height, small.evohevc),
            (256, 128, false)
        );
        let video = sample_profile(true).validate()?;
        assert_eq!(video.codec, VideoCodec::Hevc);
        assert!(video.evohevc && !video.is_10bit() && !video.full_chroma);
        assert_eq!((video.width, video.height, video.fps), (1920, 1080, 60));
        assert_eq!(FRAME_BYTES, (video.width * video.height * 3 / 2) as usize);
        Ok(())
    }

    #[test]
    fn motion_files_validate_before_output_and_stream_in_order() -> Result<()> {
        let fixture = Fixture::new("motion")?;
        let path = fixture.0.join("input.nv12");
        let input = path.to_str().unwrap();
        let output = fixture.0.join("output.epq");
        let output = output.to_str().unwrap();
        let mut file = File::create_new(input)?;
        file.write_all(&vec![4; FRAME_BYTES])?;
        let short = motion_probe("quarter", input, output).unwrap_err();
        assert!(short
            .to_string()
            .contains("2 to 300 complete 1080p NV12 frames"));
        assert!(!std::path::Path::new(output).try_exists()?);
        file.write_all(&vec![5; FRAME_BYTES])?;
        drop(file);
        let collision = motion_probe("quarter", input, input).unwrap_err();
        assert_eq!(
            collision.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(path.metadata()?.len(), 2 * FRAME_BYTES as u64);
        motion_files("quarter", input, output, |out, motion| {
            assert_eq!(motion.precision, Some(Mv::QUARTER_PEL));
            let times = motion.run(out, |pixels, i| Ok((vec![pixels[0]], i.into())))?;
            assert_eq!(times, [1, 2, 2, 2]);
            Ok(())
        })?;
        assert_eq!(std::fs::read(output)?, [1, 0, 0, 0, 4, 1, 0, 0, 0, 5]);
        Ok(())
    }

    #[test]
    fn failed_sample_can_be_retried_without_overwriting_success() -> Result<()> {
        let fixture = Fixture::new("retry")?;
        let path = fixture.0.join("output.epq");
        assert!(write_new(&path, |out| {
            out.write_all(b"partial")?;
            anyhow::bail!("encoder rejected request")
        })
        .is_err());
        assert!(!path.try_exists()?);
        write_new(&path, |out| Ok(out.write_all(b"complete")?))?;
        assert!(write_new(&path, |_| unreachable!()).is_err());
        assert_eq!(std::fs::read(&path)?, b"complete");
        Ok(())
    }

    #[test]
    fn bounded_offline_input_and_explicit_requests() {
        let frame = FRAME_BYTES as u64;
        for size in [0, frame, 2 * frame + 1, 301 * frame, u64::MAX] {
            assert!(Motion::new(std::io::empty(), size, "preset").is_err());
        }
        for (mode, expected) in [
            ("preset", None),
            ("quarter", Some(Mv::QUARTER_PEL)),
            ("half", Some(Mv::HALF_PEL)),
            ("full", Some(Mv::FULL_PEL)),
        ] {
            let probe = Motion::new(std::io::empty(), 300 * frame, mode).unwrap();
            assert_eq!(probe.precision, expected);
            assert!(probe.run(&mut Vec::new(), |_, _| unreachable!()).is_err());
        }
        assert!(Motion::new(std::io::empty(), 2 * frame, "auto").is_err());
        assert!(write_picture(&mut Vec::new(), &[], true).is_err());
        assert!(write_picture(&mut Vec::new(), &[0; 8193], false).is_err());
    }

    #[test]
    fn motion_preserves_picture_boundaries_and_separates_startup_time() {
        let input = std::io::repeat(7);
        let probe = Motion::new(input, 4 * FRAME_BYTES as u64, "half").unwrap();
        let mut out = Vec::new();
        let times = probe
            .run(&mut out, |pixels, index| {
                assert_eq!(pixels.len(), FRAME_BYTES);
                assert_eq!(pixels[FRAME_BYTES - 1], 7);
                Ok((vec![index as u8], [900, 30, 10, 20][index as usize - 1]))
            })
            .unwrap();
        assert_eq!(times, [900, 20, 30, 30]);
        assert_eq!(
            out,
            [1, 0, 0, 0, 1, 1, 0, 0, 0, 2, 1, 0, 0, 0, 3, 1, 0, 0, 0, 4]
        );
    }
}
