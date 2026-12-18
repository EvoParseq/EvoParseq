//! Isolated row-sliced lossless NVENC video conformance run.
//! The CPU reads transport lengths and reference checksums, never samples.
//! Bound the local test to 300 frames. Reuse resources across all frames.
use super::{layouts, Gpu, AMD, INTEL};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{
    io::{Read, Write},
    time::Instant,
};
use windows::{
    core::{s, Interface},
    Win32::Graphics::{Direct3D::D3D_DRIVER_TYPE_UNKNOWN, Direct3D11::*, Dxgi::IDXGIAdapter},
};
const MAX_FRAMES: usize = 300;
fn size(input: &mut dyn Read) -> Result<(u32, u32)> {
    let mut header = [0; 12];
    input.read_exact(&mut header)?;
    let w = u32::from_le_bytes(header[4..8].try_into()?);
    let h = u32::from_le_bytes(header[8..].try_into()?);
    ensure!(
        &header[..4] == b"EVH2"
            && matches!((w, h), (256, 128) | (512, 288) | (1024, 576) | (1920, 1080)),
        "unsupported video probe dimensions"
    );
    Ok((w, h))
}

fn packet(input: &mut dyn Read, buf: &mut [u32], index: usize) -> Result<bool> {
    let mut prefix = [0; 8];
    if input.read(&mut prefix[..1])? == 0 {
        return Ok(false);
    }
    input.read_exact(&mut prefix[1..])?;
    ensure!(index < MAX_FRAMES && buf.len() >= 5, "video probe limit");
    let len = u32::from_le_bytes(prefix[..4].try_into()?);
    ensure!(
        len >= 128 && (len as usize) <= (buf.len() - 5) * 4,
        "invalid access unit size"
    );
    buf[0] = len;
    buf[1] = u32::from_le_bytes(prefix[4..].try_into()?);
    buf[2] = index as u32;
    // SAFETY: all bit patterns are valid in the exclusively borrowed word
    // slice and the length is checked against its exact capacity above.
    let payload =
        unsafe { std::slice::from_raw_parts_mut(buf[5..].as_mut_ptr().cast::<u8>(), len as usize) };
    input.read_exact(payload)?;
    Ok(true)
}
fn distribution(mut times: Vec<f64>) -> serde_json::Value {
    if times.is_empty() {
        return serde_json::Value::Null;
    }
    times.sort_by(f64::total_cmp);
    let at = |p: usize| times[(times.len() * p).div_ceil(100) - 1];
    json!({"samples":times.len(),"p50_us":at(50),"p95_us":at(95),"max_us":at(100)})
}

pub(super) fn run(log: &mut dyn Write, target: &str, input: &mut dyn Read) -> Result<()> {
    let v = match target {
        "intel" => INTEL,
        "amd" => AMD,
        _ => anyhow::bail!("choose intel or amd"),
    };
    let adapter = crate::gpu_windows::enumerate()?
        .into_iter()
        .find(|g| g.preference.vendor_id == v)
        .context("GPU unavailable")?;
    let dxgi: IDXGIAdapter = adapter.handle.cast()?;
    writeln!(
        log,
        "{}",
        json!({"stage":"prepare_video","vendor":target,"codec":"hevc","mode":"intra_lossless"})
    )?;
    execute(&Gpu::new(Some(&dxgi), D3D_DRIVER_TYPE_UNKNOWN)?, input, log)
}
fn execute(gpu: &Gpu, input: &mut dyn Read, log: &mut dyn Write) -> Result<()> {
    let (w, h) = size(input)?;
    let rows = h.div_ceil(32);
    let area = rows * 32 * w;
    let start = Instant::now();
    let src = format!(
        "#define MOVIE_COLUMNS {}\n{}",
        w / 32,
        super::movie_kernel::SOURCE
    );
    let shader = |entry| gpu.compile(layouts(INTEL)[0], entry, &src);
    let index = shader(s!("movieIndex")).context("index")?;
    let decode = shader(s!("movieEntropy")).context("entropy")?;
    let predict = shader(s!("moviePredict")).context("prediction")?;
    let check = shader(s!("movieCheck")).context("verification")?;
    writeln!(
        log,
        "{}",
        json!({"stage":"video_ready","width":w,"height":h,"slices":rows,"setup_ms":start.elapsed().as_millis()})
    )?;
    let mut buf = vec![0u32; 5 + area as usize];
    buf[3] = w;
    buf[4] = h;
    let data = gpu.buffer(buf.len() as u32, Some(&buf))?;
    let jobs = gpu.buffer(192 + rows * 96 * (w / 32), None)?;
    let image = gpu.buffer(area * 3 / 2, None)?;
    let report = gpu.buffer(MAX_FRAMES as u32, None)?;
    let job_view = gpu.view(&jobs)?;
    let image_view = gpu.view(&image)?;
    let views = [
        Some(job_view.clone()),
        Some(image_view.clone()),
        Some(gpu.view(&report)?),
    ];
    let timer = gpu.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
    let mut samples = Vec::new();
    let mut status = vec![0u32; MAX_FRAMES];
    let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
    let ctx = &gpu.ctx;
    let mut frames = 0usize;
    // SAFETY: private device and context, fixed input and output sizes.
    // The host payload cannot select shader code, dispatch dimensions or
    // resources. Only the bounded verification report is staged.
    unsafe {
        let mut srv = None;
        gpu.device
            .CreateShaderResourceView(&data, None, Some(&mut srv))?;
        let mut stage = None;
        gpu.device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: (MAX_FRAMES * 4) as u32,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut stage),
        )?;
        let stage = stage.context("metadata")?;
        ctx.CSSetShaderResources(0, Some(&[srv]));
        ctx.CSSetUnorderedAccessViews(0, 3, Some(views.as_ptr()), None);
        ctx.Begin(&timer);
        let work = (|| -> Result<()> {
            while packet(input, &mut buf, frames)? {
                let stamps = [
                    gpu.query(D3D11_QUERY_TIMESTAMP)?,
                    gpu.query(D3D11_QUERY_TIMESTAMP)?,
                    gpu.query(D3D11_QUERY_TIMESTAMP)?,
                ];
                let region = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: 20 + buf[0].next_multiple_of(4),
                    bottom: 1,
                    back: 1,
                };
                ctx.UpdateSubresource(&data, 0, Some(&region), buf.as_ptr().cast(), 0, 0);
                ctx.End(&stamps[0]);
                ctx.ClearUnorderedAccessViewUint(&job_view, &[0; 4]);
                ctx.ClearUnorderedAccessViewUint(&image_view, &[0; 4]);
                ctx.CSSetShader(&index, None);
                ctx.Dispatch(buf[0].div_ceil(128), 1, 1);
                ctx.CSSetShader(&decode, None);
                ctx.Dispatch(rows, 1, 1);
                ctx.End(&stamps[1]);
                ctx.CSSetShader(&predict, None);
                ctx.Dispatch(rows, 1, 1);
                ctx.End(&stamps[2]);
                ctx.CSSetShader(&check, None);
                ctx.Dispatch(1, 1, 1);
                samples.push(stamps);
                frames += 1;
            }
            ensure!(frames != 0, "empty stream");
            Ok(())
        })();
        ctx.End(&timer);
        ctx.ClearState();
        work?;
        ctx.CopyResource(&stage, &report);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        status.copy_from_slice(std::slice::from_raw_parts(
            mapped.pData.cast::<u32>(),
            MAX_FRAMES,
        ));
        ctx.Unmap(&stage, 0);
        ctx.GetData(
            &timer,
            Some(std::ptr::from_mut(&mut clock).cast()),
            std::mem::size_of_val(&clock) as u32,
            0,
        )?;
    }
    let mut entropy = Vec::new();
    let mut reconstruction = Vec::new();
    let mut total = Vec::new();
    let mut failures = 0;
    for (i, set) in samples.iter().enumerate() {
        if status[i] != 0x80000000 {
            if failures < 8 {
                writeln!(
                    log,
                    "{}",
                    json!({"frame":i,"stage_code":status[i]&0x7fff_ffff,"written":status[i]>>31})
                )?;
            }
            failures += 1;
            continue;
        }
        let mut ticks = [0u64; 3];
        for (q, v) in set.iter().zip(&mut ticks) {
            // SAFETY: eight-byte timestamp from this context, after the report fence.
            unsafe {
                ctx.GetData(q, Some(std::ptr::from_mut(v).cast()), 8, 0)?;
            }
        }
        if clock.Frequency > 0 && !clock.Disjoint.as_bool() && ticks[0] > 0 && ticks.is_sorted() {
            let unit = 1e6 / clock.Frequency as f64;
            entropy.push((ticks[1] - ticks[0]) as f64 * unit);
            reconstruction.push((ticks[2] - ticks[1]) as f64 * unit);
            total.push((ticks[2] - ticks[0]) as f64 * unit);
        }
    }
    writeln!(
        log,
        "{}",
        json!({"frames":frames,"verified":frames-failures,"failed_frames":failures,"entropy":distribution(entropy),"predict":distribution(reconstruction),"decode":distribution(total)})
    )?;
    ensure!(failures == 0, "HEVC validation failed");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing_and_statistics() -> Result<()> {
        assert!(size(&mut &[0; 12][..]).is_err());
        for (w, h) in [
            (256u32, 128u32),
            (512, 288),
            (1024, 576),
            (1920, 1080),
            (1920, 1088),
        ] {
            let mut input = b"EVH2".to_vec();
            input.extend(w.to_le_bytes());
            input.extend(h.to_le_bytes());
            assert_eq!(
                size(&mut input.as_slice()).ok(),
                (h != 1088).then_some((w, h))
            );
        }
        let mut buf = vec![0; 37];
        assert!(!packet(&mut &[][..], &mut buf, 0)?);
        assert!(packet(&mut &[1u8][..], &mut buf, 0).is_err());
        assert!(packet(&mut &[0u8; 8][..], &mut buf, 0).is_err());
        let mut bytes = vec![0u8; 136];
        bytes[0] = 128;
        assert!(packet(&mut bytes.as_slice(), &mut buf, MAX_FRAMES).is_err());
        assert!(packet(&mut &bytes[..12], &mut buf, 0).is_err());
        assert!(packet(&mut bytes.as_slice(), &mut buf, 2)?);
        assert_eq!(buf[2], 2);
        assert!(distribution(vec![]).is_null());
        let stats = distribution(vec![8., 1., 3.]);
        assert_eq!(stats["p50_us"], 3.);
        assert_eq!(stats["p95_us"], 8.);
        Ok(())
    }
    #[test]
    fn moving_nvenc_detail() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let mut log = Vec::new();
        let result = execute(
            &gpu,
            &mut &include_bytes!("fixtures/detail.evh")[..],
            &mut log,
        );
        eprintln!("{}", String::from_utf8_lossy(&log));
        result
    }
}
