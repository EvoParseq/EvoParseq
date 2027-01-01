//! Isolated row-sliced NVENC video conformance run.
//! The CPU reads transport lengths and reference checksums, never samples.
//! Bound the local test to 300 frames. Reuse resources across all frames.
use super::{Gpu, AMD, INTEL};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::io::{Read, Write};
use windows::{
    core::{s, Interface},
    Win32::Graphics::{Direct3D::D3D_DRIVER_TYPE_UNKNOWN, Direct3D11::*, Dxgi::IDXGIAdapter},
};
// Reproduce the measured maximized window on the 1920x1200 client.
const WINDOW_REPLAY_SIZE: (u32, u32) = (1936, 1133);
const MAX_FRAMES: usize = 300;
pub(super) fn size(input: &mut dyn Read) -> Result<(u32, u32, u8)> {
    let mut header = [0; 12];
    input.read_exact(&mut header)?;
    let w = u32::from_le_bytes(header[4..8].try_into()?);
    let h = u32::from_le_bytes(header[8..].try_into()?);
    ensure!(
        &header[..3] == b"EVH"
            && matches!(header[3], b'2'..=b'6')
            && matches!(
                (w, h),
                (256, 128) | (512, 288) | (1024, 576) | (1280, 720) | (1920, 1080)
            ),
        "unsupported video probe dimensions"
    );
    Ok((w, h, header[3]))
}

pub(super) fn packet(input: &mut dyn Read, buf: &mut [u32], index: usize) -> Result<bool> {
    let mut prefix = [0; 8];
    if input.read(&mut prefix[..1])? == 0 {
        return Ok(false);
    }
    input.read_exact(&mut prefix[1..])?;
    ensure!(index < MAX_FRAMES && buf.len() >= 5, "video probe limit");
    let len = u32::from_le_bytes(prefix[..4].try_into()?);
    ensure!(
        len >= 8 && (len as usize) <= (buf.len() - 5) * 4,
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
pub(super) fn distribution(mut times: Vec<f64>) -> serde_json::Value {
    if times.is_empty() {
        return serde_json::Value::Null;
    }
    times.sort_by(f64::total_cmp);
    let at = |p: usize| times[(times.len() * p).div_ceil(100) - 1];
    json!({"samples":times.len(),"p50_us":at(50),"p95_us":at(95),"p99_us":at(99),"max_us":at(100)})
}

fn verification_target(target: &str) -> Result<(&str, Option<u32>)> {
    let Some((vendor, width)) = target.rsplit_once("-ref") else {
        return Ok((target, None));
    };
    ensure!(
        matches!(vendor, "amd" | "intel"),
        "reference width requires a plain replay target"
    );
    let bits = match width {
        "16" => 16,
        "32" => 32,
        _ => anyhow::bail!("unsupported reference width"),
    };
    Ok((vendor, Some(bits)))
}
#[test]
fn explicit_reference_storage_is_offline_only() -> Result<()> {
    for vendor in ["amd", "intel"] {
        for bits in [16, 32] {
            assert_eq!(
                verification_target(&format!("{vendor}-ref{bits}"))?,
                (vendor, Some(bits))
            );
        }
        assert_eq!(verification_target(vendor)?, (vendor, None));
    }
    for bad in [
        "amd-60-ref16",
        "intel-cpu-ref32",
        "amd-ref64",
        "intel-ref16-ref32",
    ] {
        assert!(verification_target(bad).is_err());
    }
    Ok(())
}
pub(super) fn run(log: &mut dyn Write, target: &str, input: &mut dyn Read) -> Result<()> {
    let (target, bits) = verification_target(target).inspect_err(|_| {
        let _ = writeln!(
            log,
            "{}",
            json!({"error":"expected intel-ref16, intel-ref32, amd-ref16 or amd-ref32 for replay"})
        );
    })?;
    let stages = matches!(target, "intel-stages" | "amd-stages");
    let v = match target {
        "intel-window" | "intel-max" | "intel-60" | "intel" | "intel-live" | "intel-cpu"
        | "intel-hybrid" | "intel-stages" => INTEL,
        "amd-window" | "amd-max" | "amd-60" | "amd" | "amd-live" | "amd-cpu" | "amd-hybrid"
        | "amd-stages" => AMD,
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
        json!({"stage":"prepare_video","vendor":target,"requested_reference_bits":bits,"codec":"hevc"})
    )?;
    let gpu = Gpu::new(Some(&dxgi), D3D_DRIVER_TYPE_UNKNOWN)?;
    if matches!(target, "amd-cpu" | "intel-cpu") {
        return super::cpu_probe::run(&gpu, input, log);
    }
    if stages || matches!(target, "amd-60" | "intel-60" | "amd-max" | "intel-max") {
        return benchmark(&gpu, input, log, stages || target.ends_with("-60"), stages);
    }
    let mut usage = evoparseq_core::load_windows::Sampler::new();
    replay_output(
        &gpu,
        input,
        log,
        bits,
        matches!(target, "intel-window" | "amd-window"),
        #[cfg(test)]
        false,
    )
    .inspect_err(|error| {
        // Only report known classification and numeric HRESULT, never paths or driver text.
        let reason = error
            .downcast_ref::<super::live::CompactFailure>()
            .map_or_else(|| String::from("replay_failed"), ToString::to_string);
        let hr = error
            .downcast_ref::<windows::core::Error>()
            .map(|e| e.code().0);
        let _ = writeln!(log, "{}", json!({"error":reason,"hresult":hr}));
    })?;
    writeln!(log, "{}", json!({"offline_process_load":usage.sample()}))?;
    Ok(())
}
fn output_texture(gpu: &Gpu, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    // SAFETY: dimensions are validated and the isolated texture is UAV-only.
    unsafe {
        let mut texture = None;
        gpu.device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut texture),
        )?;
        texture.context("output")
    }
}
// Diagnostic playback only. No verification pass, readback, network or Present.
// Use absolute deadlines, keeping the live decoder's existing two-slot bound.
fn benchmark(
    gpu: &Gpu,
    input: &mut dyn Read,
    log: &mut dyn Write,
    paced: bool,
    stages: bool,
) -> Result<()> {
    use std::time::{Duration, Instant};
    let (w, h, profile) = size(input)?;
    ensure!(profile == b'5', "benchmark needs EVH5");
    let mut decoder = super::Decoder::create(&gpu.device, &gpu.ctx, w, h, None)?;
    let texture = output_texture(gpu, w, h)?;
    decoder.measure_probe(stages)?;
    let mut buf = vec![0u32; 5 + crate::video_output::MAX_BYTES / 4];
    let mut frames = 0usize;
    let mut load = evoparseq_core::load_windows::Sampler::new();
    let start = Instant::now();
    while packet(input, &mut buf, frames)? {
        // SAFETY: the initialized payload length is checked by packet.
        let bytes =
            unsafe { std::slice::from_raw_parts(buf[5..].as_ptr().cast::<u8>(), buf[0] as usize) };
        let key = crate::video_stream::hevc_configuration(bytes).is_some();
        if paced {
            let due = start + Duration::from_secs_f64(frames as f64 / 60.);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait)
            }
        }
        decoder.submit(bytes, key, Some((&texture, (w, h))), None)?;
        if let Some(window) = decoder.probe_window() {
            writeln!(log, "{}", json!({"evohevc_p_gpu_window":window}))?;
        }
        frames += 1;
    }
    ensure!(frames > 0, "empty replay");
    let reference_bits = decoder.reference_bits;
    let stage_times = decoder.finish_probe()?;
    let elapsed = start.elapsed().as_secs_f64();
    writeln!(
        log,
        "{}",
        json!({"offline_process_load":load.sample(),"frames":frames,"reference_bits":reference_bits,"target_fps":paced.then_some(60),"completed_fps":frames as f64/elapsed,"elapsed_s":elapsed,"presented":false,"verified":false,"p_stage_timings":stage_times})
    )?;
    Ok(())
}
// Offline EVH5 replay through the actual live decoder and RGBA output.
// Only a separate array of pass/fail words is staged after all frames.
#[cfg(test)]
fn replay(gpu: &Gpu, input: &mut dyn Read, log: &mut dyn Write, bits: Option<u32>) -> Result<()> {
    replay_output(gpu, input, log, bits, false, false)
}
fn replay_output(
    gpu: &Gpu,
    input: &mut dyn Read,
    log: &mut dyn Write,
    bits: Option<u32>,
    windowed: bool,
    #[cfg(test)] force_xe: bool,
) -> Result<()> {
    let (w, h, profile) = size(input)?;
    ensure!(matches!(profile, b'5' | b'6'), "replay needs EVH5 or EVH6");
    // Only EVH6 contains independent reference pixels. Offline only.
    let reference_words = if profile == b'6' {
        (w * h * 3 / 8) as usize
    } else {
        0
    };
    let mut decoder = super::Decoder::create_profile(
        &gpu.device,
        &gpu.ctx,
        w,
        h,
        bits,
        #[cfg(test)]
        force_xe,
    )?;
    let verify = gpu.compile(s!("movieCheck"))?;
    let mut packet_buf = vec![0u32; 5 + crate::video_output::MAX_BYTES / 4];
    let init = packet_buf
        .get(..5 + reference_words)
        .context("oversized reference")?;
    let data = gpu.buffer(init.len() as u32, Some(init))?;
    let result = gpu.buffer(MAX_FRAMES as u32, None)?;
    let mut views = [None, None, Some(gpu.view(&result)?)];
    let mut frames = 0usize;
    let mut keys = 0usize;
    let timer = gpu.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
    let mut stamps = Vec::new();
    let mut clock = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
    let mut status = [0u32; MAX_FRAMES];
    let ctx = &gpu.ctx;
    // SAFETY: local device, matching buffer sizes, independent verification
    // resources, and no mapping of any input, image or display surface.
    unsafe {
        let mut srv = None;
        gpu.device
            .CreateShaderResourceView(&data, None, Some(&mut srv))?;
        let size = if windowed { WINDOW_REPLAY_SIZE } else { (w, h) };
        let texture = output_texture(gpu, size.0, size.1)?;
        ctx.Begin(&timer);
        while packet(input, &mut packet_buf, frames)? {
            let bytes = std::slice::from_raw_parts(
                packet_buf[5..].as_ptr().cast::<u8>(),
                packet_buf[0] as usize,
            );
            let key = crate::video_stream::hevc_configuration(bytes).is_some();
            keys += usize::from(key);
            let start = gpu.query(D3D11_QUERY_TIMESTAMP)?;
            let finish = gpu.query(D3D11_QUERY_TIMESTAMP)?;
            ctx.End(&start);
            let submitted = if windowed {
                decoder
                    .submit(bytes, key, None, None)
                    .and_then(|()| decoder.display_latest(&texture, size))
            } else {
                decoder.submit(bytes, key, Some((&texture, size)), None)
            };
            ctx.End(&finish);
            submitted?;
            stamps.push((start, finish, key));
            // The compressed payload has been consumed. Reuse its bounded
            // offline storage for the independent visible YUV420p8 reference.
            if reference_words != 0 {
                let dst = &mut packet_buf[5..5 + reference_words];
                input.read_exact(std::slice::from_raw_parts_mut(
                    dst.as_mut_ptr().cast::<u8>(),
                    reference_words * 4,
                ))?;
            }
            packet_buf[0] = reference_words as u32;
            packet_buf[3] = w;
            packet_buf[4] = h;
            ctx.UpdateSubresource(&data, 0, None, packet_buf.as_ptr().cast(), 0, 0);
            views[0] = decoder.views[0].clone();
            views[1] = decoder.views[1].clone();
            ctx.CSSetShaderResources(0, Some(std::slice::from_ref(&srv)));
            ctx.CSSetUnorderedAccessViews(0, 3, Some(views.as_ptr()), None);
            ctx.CSSetShader(&verify, None);
            ctx.Dispatch(1, 1, 1);
            frames += 1;
        }
        ctx.End(&timer);
        ctx.ClearState();
        ensure!(frames > 0, "empty replay");
        let mut staging = None;
        gpu.device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: (MAX_FRAMES * 4) as u32,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut staging),
        )?;
        let staging = staging.context("probe status")?;
        ctx.CopyResource(&staging, &result);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        status.copy_from_slice(std::slice::from_raw_parts(
            mapped.pData.cast::<u32>(),
            MAX_FRAMES,
        ));
        ctx.Unmap(&staging, 0);
        ctx.GetData(
            &timer,
            Some(std::ptr::from_mut(&mut clock).cast()),
            std::mem::size_of_val(&clock) as u32,
            0,
        )?;
    }
    let mut delta = Vec::new();
    let mut intra = Vec::new();
    if clock.Frequency > 0 && !clock.Disjoint.as_bool() {
        for (start, finish, key) in stamps {
            let mut a = 0u64;
            let mut b = 0u64;
            // SAFETY: replay-only timestamps after the verification fence.
            unsafe {
                ctx.GetData(&start, Some(std::ptr::from_mut(&mut a).cast()), 8, 0)?;
                ctx.GetData(&finish, Some(std::ptr::from_mut(&mut b).cast()), 8, 0)?;
            }
            if a > 0 && b > a {
                let target = if key { &mut intra } else { &mut delta };
                target.push((b - a) as f64 * 1e6 / clock.Frequency as f64);
            }
        }
    }
    let first = status[..frames].iter().position(|v| *v != 0x80000000);
    writeln!(
        log,
        "{}",
        json!({"reference_bits":decoder.reference_bits,"exact_samples":reference_words*4*frames,"frames":frames,"keys":keys,"p_gpu":distribution(delta),"idr_gpu":distribution(intra),"verified":status[..frames].iter().filter(|v|**v==0x80000000).count(),"first_failed":first,"code":first.map(|i|status[i]&0x7fff_ffff)})
    )?;
    if let Some(frame) = first {
        anyhow::bail!(
            "live decoder mismatch frame={frame} status={:#x}",
            status[frame]
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // Synthetic WARP buffers only. No stream or live decoder participates.
    #[test]
    fn inverse8_xe_matches_generic_for_sparse_skip_dc_and_tail() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let kernels = [gpu.compile(s!("inverse8"))?, gpu.compile(s!("inverse8Xe"))?];
        // One CTU. One chunk contains 15 coded TUs and an inactive lane group.
        let meta = 256 + 3 + 96;
        let chunk = meta + 96 + 32 + 2;
        let mut jobs = [0u32; 512];
        jobs[chunk] = 15 << 13;
        let mut input = [0u32; 1024];
        for i in 0..16 {
            let x = i % 4 * 8;
            let y = i / 4 * 8;
            let skip = i % 5 == 4;
            let log = if skip { 0 } else { i % 5 };
            jobs[meta + i] = (x | (y << 11) | ((skip as usize) << 22) | (log << 24)) as u32;
            let side = if skip { 8 } else { 1 << log };
            for dy in 0..side {
                for dx in 0..side {
                    input[(y + dy) * 32 + x + dx] =
                        32768 + ((i * 431 + dx * 127 + dy * 71) % 4095) as u32 - 2047;
                }
            }
        }

        for qp in [0, 19, 29] {
            jobs[208] = qp;
            let outputs = compare_kernels(&gpu, &kernels, &jobs, &input, 16)?;
            assert_eq!(outputs[0], outputs[1], "QP {qp}");
            assert_ne!(outputs[0][0], input[0]);
            for y in 24..32 {
                let tail = y * 32 + 24..y * 32 + 32;
                assert_eq!(outputs[1][tail.clone()], input[tail]);
            }
        }
        Ok(())
    }

    #[test]
    fn inverse16_xe_matches_sparse_dense_skip_and_tail() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let kernels = [
            gpu.compile(s!("inverse16"))?,
            gpu.compile(s!("inverse16Xe"))?,
        ];
        let meta = 256 + 3 + 96;
        let mut jobs = [0u32; 512];
        jobs[meta + 96 + 32 + 4] = 3 << 13;
        let mut input = [0u32; 1024];
        for (i, pixel) in input.iter_mut().enumerate() {
            *pixel = 32768 + ((i * 431 + i / 32 * 71) % 32767) as u32 - 16383;
        }
        for qp in [0, 19, 29] {
            jobs[208] = qp;
            for log in 0..=4 {
                jobs[meta] = log << 24;
                jobs[meta + 1] = 16 | (1 << 22);
                jobs[meta + 2] = (16 << 11) | (4 << 24);
                let out = compare_kernels(&gpu, &kernels, &jobs, &input, 4)?;
                assert_eq!(out[0], out[1], "QP {qp}, frequency log {log}");
                assert_ne!(out[1][0], input[0]);
                for y in 16..32 {
                    let tail = y * 32 + 16..y * 32 + 32;
                    assert_eq!(out[1][tail.clone()], input[tail]);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sao_matches_scalar_at_frame_and_tile_boundaries() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let passes = [
            gpu.compile(s!("movieClassify"))?,
            gpu.compile(s!("movieApply"))?,
        ];
        let input: [u32; 1024] =
            std::array::from_fn(|i| ((i * 197 + i / 32 * 23 + i * i) % 256) as u32);
        let mut jobs = [0u32; 512];
        // Last six records are the SAO list. Dispatch just the chosen luma tile.
        let sao = super::super::live::job_words(1, 1) as usize - 6;
        for (kind, dx) in [(34u32, 0isize), (35, 1), (36, -1)] {
            for tile in 0..4 {
                jobs[256] = (kind << 16) | 0xfa31;
                jobs[sao] = tile;
                let [out] = run_fixture(&gpu, [&passes], &jobs, &input, 1, [32, 32], None)?;
                let mut expected = input;
                for (idx, pixel) in expected.iter_mut().enumerate() {
                    let (x, y) = (idx % 32, idx / 32);
                    if (x / 16 + 2 * (y / 16)) as u32 != tile
                        || y == 0
                        || y == 31
                        || (dx != 0 && (x == 0 || x == 31))
                    {
                        continue;
                    }
                    let step = (32 + dx) as usize;
                    let value = input[idx] as i32;
                    let class = (value - input[idx - step] as i32).signum()
                        + (value - input[idx + step] as i32).signum();
                    let delta = [1, 3, 0, -2, -7][(class + 2) as usize];
                    *pixel = (value + delta).clamp(0, 255) as u32;
                }
                assert_ne!(expected, input);
                assert_eq!(out, expected, "mode {kind}, tile {tile}");
            }
        }
        Ok(())
    }

    #[test]
    fn horizontal_sao_reuses_sign_across_peaks_flats_and_row_edges() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let kernels = [
            gpu.compile(s!("scalarSaoTest"))?,
            gpu.compile(s!("sharedSaoTest"))?,
        ];
        let mut jobs = [0u32; 512];
        jobs[0] = (33 << 16) | 0xfa31;
        let mut input = [0u32; 1024];
        for i in 0..4 {
            input[i * 8..i * 8 + 8].copy_from_slice(&[0, 255, 255, 32, 1, 4, 0, 200]);
        }
        let out = compare_kernels(&gpu, &kernels, &jobs, &input, 1)?;
        assert_eq!(out[0], out[1]);
        assert_eq!(out[1][32] & 15, 0);
        assert_eq!(out[1][35] >> 28, 0);
        assert_ne!(out[1][33], 0);
        Ok(())
    }

    #[test]
    fn xe_full_32x32_planar_and_angular_edges() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let kernels = [
            gpu.compile(s!("moviePredict"))?,
            gpu.compile(s!("moviePredictXe"))?,
        ];
        let mut jobs = [0u32; 512];
        // Two CTUs in a slice. Predict the right luma block from a ramp
        // on its left. Both extended edges must replicate their endpoints.
        let mut input = [0u32; 2048];
        for y in 0..32 {
            input[y * 64 + 31] = 32 + 6 * y as u32;
        }
        for mode in 0..=34 {
            jobs[256 + 6] = 32 | (mode << 22) | (3 << 28);
            let outputs = compare_kernels(&gpu, &kernels, &jobs, &input, 1)?;
            assert_eq!(outputs[0], outputs[1], "mode {mode}");
            let corner = outputs[1][2047];
            match mode {
                0 => assert_eq!(corner, 125),
                2 => assert_eq!(corner, 218),
                34 => assert_eq!(corner, 32),
                _ => assert!(corner > 0),
            }
        }
        // Interior 16x16 block with distinct top and left edges, exercising
        // the one-sided Xe loads and endpoint replication under smoothing.
        let mut interior = [0u32; 1024];
        for i in 0..16 {
            interior[15 * 32 + 16 + i] = 101 + i as u32;
            interior[(16 + i) * 32 + 15] = 11 + i as u32;
        }
        for mode in 0..=34 {
            jobs[256 + 3] = 16 | (16 << 11) | (mode << 22) | (2 << 28);
            let outputs = compare_kernels(&gpu, &kernels, &jobs, &interior, 1)?;
            assert_eq!(outputs[0], outputs[1], "interior {mode}");
            if matches!(mode, 2 | 34) {
                assert_eq!(outputs[1][1023], if mode == 2 { 26 } else { 116 });
            }
        }
        Ok(())
    }

    #[test]
    fn warp_job_layout_matches_allocation_and_each_list_capacity() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let shader = gpu.compile(s!("jobLayoutTest"))?;
        let kernels = [shader];
        for (w, h) in [
            (32, 32),
            (256, 128),
            (512, 288),
            (1024, 576),
            (1280, 720),
            (1920, 1080),
        ] {
            let [out] = run_fixture(&gpu, [&kernels], &[0; 512], &[0; 3], 1, [w, h], None)?;
            let [fraction, sao, end] = out;
            let rows = h.div_ceil(32);
            let ctus = (w / 32) * rows;
            assert_eq!(fraction + 16 * ctus, sao);
            assert_eq!(sao + 6 * ctus, end);
            assert_eq!(end, super::super::live::job_words(w / 32, rows));
        }
        Ok(())
    }

    #[test]
    fn fractional_motion_matches_scalar_at_edges_and_inside() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let kernels = [
            gpu.compile(s!("scalarHaloTest"))?,
            gpu.compile(s!("fractionalMotion"))?,
        ];
        let prior: [u32; 1536] =
            std::array::from_fn(|i| ((i * 97 + i / 16 * 37 + i * i) % 256) as u32);
        let input = [32771; 1536];
        let mut jobs = [0u32; 512];
        // One 32x32 CTU. Use both signed motion and chroma-only phases.
        let vectors = 256 + 3 + 192 + 16;
        let fraction = vectors + 16 + 4 * 2;
        for (x, y, mv) in [
            (0, 0, 0xffff_fffd),
            (8, 8, 0x0001_0003),
            (24, 24, 0x0007_0005),
            (0, 16, 0xfffc_0004),
            (24, 0, 0xfffd_0002),
            (0, 24, 0x0003_ffff),
            (8, 8, 0x0006_0006),
        ] {
            jobs[vectors + (y / 8) * 4 + x / 8] = mv;
            for flags in 0..4 {
                jobs[80] = flags >> 1;
                jobs[fraction] = (x as u32) | ((y as u32) << 16) | (flags & 1);
                let [scalar, optimized] = run_fixture(
                    &gpu,
                    kernels.each_ref().map(std::slice::from_ref),
                    &jobs,
                    &input,
                    1,
                    [32, 32],
                    Some(&prior),
                )?;
                assert_eq!(scalar, optimized, "origin {x},{y}, flags {flags}");
                assert_eq!(scalar == input, jobs[80] != 0);
            }
        }
        Ok(())
    }

    fn compare_kernels<const N: usize>(
        gpu: &Gpu,
        kernels: &[ID3D11ComputeShader; 2],
        jobs: &[u32; 512],
        input: &[u32; N],
        groups: u32,
    ) -> Result<[[u32; N]; 2]> {
        run_fixture(
            gpu,
            kernels.each_ref().map(std::slice::from_ref),
            jobs,
            input,
            groups,
            [N as u32 / 32, 32],
            None,
        )
    }

    fn run_fixture<const N: usize, const M: usize>(
        gpu: &Gpu,
        passes: [&[ID3D11ComputeShader]; M],
        jobs: &[u32; 512],
        input: &[u32; N],
        groups: u32,
        size: [u32; 2],
        prior: Option<&[u32; N]>,
    ) -> Result<[[u32; N]; M]> {
        use super::super::live::picture_view;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT;
        let ctx = &gpu.ctx;
        let header = gpu.buffer(5, Some(&[0, 0, 0, size[0], size[1]]))?;
        let table = gpu.buffer(jobs.len() as u32, None)?;
        let picture = picture_view(&gpu.device, N as u32, DXGI_FORMAT_R32_UINT)?;
        let reference = prior
            .map(|_| picture_view(&gpu.device, N as u32, DXGI_FORMAT_R32_UINT))
            .transpose()?;
        let views = [
            Some(gpu.view(&table)?),
            Some(picture.clone()),
            None,
            reference,
        ];
        let mut srv = None;
        let mut staging = None;
        let mut limits = None;
        let mut counts = [0u32; 60];
        counts[20] = 1;
        // SAFETY: one fixed-size R32 fixture and an equally sized staging buffer.
        // Upload slices exactly span their resources. Unmap before assertions.
        unsafe {
            if let (Some(data), Some(view)) = (prior, &views[3]) {
                let resource = view.GetResource()?;
                ctx.UpdateSubresource(&resource, 0, None, data.as_ptr().cast(), 0, 0);
            }
            let surface = picture.GetResource()?;
            gpu.device
                .CreateShaderResourceView(&header, None, Some(&mut srv))?;
            gpu.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: (N * 4) as u32,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut staging),
            )?;
            let staging = staging.context("shader fixture")?;
            gpu.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 240,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut limits),
            )?;
            let limit_buffer = limits.context("prediction limits")?;
            ctx.UpdateSubresource(&limit_buffer, 0, None, counts.as_ptr().cast(), 0, 0);
            let bindings = [Some(limit_buffer)];

            ctx.UpdateSubresource(&table, 0, None, jobs.as_ptr().cast(), 0, 0);
            let mut outputs = [[0u32; N]; M];
            for (kernels, out) in passes.into_iter().zip(&mut outputs) {
                ctx.UpdateSubresource(&surface, 0, None, input.as_ptr().cast(), 0, 0);
                ctx.CSSetShaderResources(0, Some(std::slice::from_ref(&srv)));
                ctx.CSSetUnorderedAccessViews(0, 4, Some(views.as_ptr()), None);
                ctx.CSSetConstantBuffers(0, Some(&bindings));
                for kernel in kernels {
                    ctx.CSSetShader(kernel, None);
                    ctx.Dispatch(groups, 1, 1);
                }
                ctx.ClearState();
                ctx.CopyResource(&staging, &surface);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                out.copy_from_slice(std::slice::from_raw_parts(mapped.pData.cast::<u32>(), N));
                ctx.Unmap(&staging, 0);
            }
            Ok(outputs)
        }
    }

    #[test]
    fn framing_and_statistics() -> Result<()> {
        assert!(size(&mut &[0; 12][..]).is_err());
        for (w, h) in [
            (256u32, 128u32),
            (512, 288),
            (1024, 576),
            (1280, 720),
            (1920, 1080),
            (1920, 1088),
        ] {
            let mut input = b"EVH2".to_vec();
            input.extend(w.to_le_bytes());
            input.extend(h.to_le_bytes());
            assert_eq!(
                size(&mut input.as_slice()).ok(),
                (h != 1088).then_some((w, h, b'2'))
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
    fn replay_compute_session() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let mut log = Vec::new();
        assert!(replay(
            &gpu,
            &mut &include_bytes!("fixtures/detail.evh")[..],
            &mut log,
            None,
        )
        .is_err());
        let result = replay(
            &gpu,
            &mut &include_bytes!("fixtures/motion_qp.evh")[..],
            &mut log,
            None,
        );
        eprintln!("{}", String::from_utf8_lossy(&log));
        result?;
        let report: serde_json::Value = serde_json::from_slice(&log)?;
        assert_eq!(report["verified"], 6);
        assert_eq!(report["keys"], 1);
        assert_eq!(report["first_failed"], serde_json::Value::Null);
        assert_eq!(report["frames"], 6);
        // Exercise a delayed final conversion on a non-native partial group.
        {
            let mut input = &include_bytes!("fixtures/motion_qp.evh")[..];
            let (w, h, _) = size(&mut input)?;
            let mut decoder =
                crate::hevc_compute::Decoder::create(&gpu.device, &gpu.ctx, w, h, None)?;
            decoder.enable_timing();
            let target = output_texture(&gpu, 193, 101)?;
            let large = output_texture(&gpu, 271, 139)?;
            assert!(decoder.display_latest(&target, (193, 101)).is_err());
            let mut buf = vec![0u32; 5 + crate::video_output::MAX_BYTES / 4];
            for index in 0..6 {
                assert!(packet(&mut input, &mut buf, index)?);
                // SAFETY: packet initialized the bounded payload.
                let bytes = unsafe {
                    std::slice::from_raw_parts(buf[5..].as_ptr().cast::<u8>(), buf[0] as usize)
                };
                let prepared = decoder.prepare_picture(bytes, index == 0)?;
                if index == 2 {
                    decoder.display_latest(&target, (193, 101))?;
                }
                decoder.submit_prepared(prepared, None, Some((false, (193, 101))))?;
                if index >= 3 {
                    decoder.display_latest(&large, (271, 139))?;
                } else if index != 1 {
                    decoder.display_latest(&target, (193, 101))?;
                }
            }
            assert!(decoder.finish_probe()?.is_none());
        }
        let mut wide_log = Vec::new();
        replay(
            &gpu,
            &mut &include_bytes!("fixtures/motion_qp.evh")[..],
            &mut wide_log,
            Some(32),
        )?;
        let wide: serde_json::Value = serde_json::from_slice(&wide_log)?;
        assert_eq!(wide["reference_bits"], 32);
        assert_eq!(wide["verified"], report["verified"]);
        for (paced, stages) in [(true, false), (false, false), (true, true)] {
            let mut paced_log = Vec::new();
            benchmark(
                &gpu,
                &mut &include_bytes!("fixtures/motion_qp.evh")[..],
                &mut paced_log,
                paced,
                stages,
            )?;
            let sample: serde_json::Value = serde_json::from_slice(&paced_log)?;
            assert_eq!(sample["p_stage_timings"].is_object(), stages);
            assert_eq!(sample["frames"], 6);
            assert_eq!(sample["verified"], false);
            assert_eq!(sample["target_fps"], json!(paced.then_some(60)));
            assert!(sample["completed_fps"].as_f64().unwrap() > 0.0);
        }
        let mut corrupt = include_bytes!("fixtures/motion_qp.evh").to_vec();
        // Alter only the expected checksum of the IDR. All references must
        // still decode correctly, independent of the diagnostic comparison.
        corrupt[16] ^= 1;
        log.clear();
        assert!(replay(&gpu, &mut corrupt.as_slice(), &mut log, None).is_err());
        let report: serde_json::Value = serde_json::from_slice(&log)?;
        assert_eq!(report["first_failed"], 0);
        assert_eq!(report["code"], 95);
        assert_eq!(report["verified"], 5);
        // Keep the IDR checksum and test both matching and corrupted images.
        let mut exact = include_bytes!("fixtures/motion_qp.evh").to_vec();
        exact[3] = b'6';
        let size = u32::from_le_bytes(exact[12..16].try_into()?) as usize;
        exact.truncate(20 + size);
        // Independent FFmpeg yuv420p8 decode of the first motion_qp IDR.
        // Compare every reconstructed sample on WARP before the negative test.
        exact.extend_from_slice(include_bytes!("fixtures/motion_qp_idr.yuv"));
        log.clear();
        replay(&gpu, &mut exact.as_slice(), &mut log, None)?;
        let matching: serde_json::Value = serde_json::from_slice(&log)?;
        assert_eq!(matching["exact_samples"], 49152);
        assert_eq!(matching["verified"], 1);
        // FFmpeg yuv420p8 references for all five P pictures in motion_qp.evh.
        // EVH6 compares every sample on the GPU, including cross-worker seams.
        let mut sequence = exact.clone();
        let mut tail = &include_bytes!("fixtures/motion_qp.evh")[20 + size..];
        for plane_set in include_bytes!("fixtures/motion_qp_p.yuv").chunks_exact(49152) {
            let end = 8 + u32::from_le_bytes(tail[..4].try_into()?) as usize;
            sequence.extend_from_slice(&tail[..end]);
            sequence.extend_from_slice(plane_set);
            tail = &tail[end..];
        }
        assert!(tail.is_empty());
        // Exercise the same signed projections and paired unpack on the
        // Intel shader selection even when the CI adapter is WARP.
        for (xe, bits) in [(true, 16), (true, 32), (false, 32)] {
            log.clear();
            replay_output(
                &gpu,
                &mut sequence.as_slice(),
                &mut log,
                Some(bits),
                false,
                xe,
            )?;
            let result: serde_json::Value = serde_json::from_slice(&log)?;
            assert_eq!(result["exact_samples"], 6 * 49152);
            assert_eq!(result["verified"], 6);
            assert_eq!(result["reference_bits"], bits);
        }
        *sequence.last_mut().unwrap() ^= 1;
        log.clear();
        assert!(replay(&gpu, &mut sequence.as_slice(), &mut log, None).is_err());
        let mismatch: serde_json::Value = serde_json::from_slice(&log)?;
        assert_eq!(mismatch["first_failed"], 5);
        assert_eq!(mismatch["code"], 96);
        exact[20 + size..].fill(0);
        log.clear();
        assert!(replay(&gpu, &mut exact.as_slice(), &mut log, None).is_err());
        let report: serde_json::Value = serde_json::from_slice(&log)?;
        assert_eq!(report["code"], 96);
        assert_eq!(report["exact_samples"], 49152);
        Ok(())
    }
}
