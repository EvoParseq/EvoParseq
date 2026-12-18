//! Isolated row-sliced NVENC video conformance run.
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
pub(super) fn size(input: &mut dyn Read) -> Result<(u32, u32, u8)> {
    let mut header = [0; 12];
    input.read_exact(&mut header)?;
    let w = u32::from_le_bytes(header[4..8].try_into()?);
    let h = u32::from_le_bytes(header[8..].try_into()?);
    ensure!(
        &header[..3] == b"EVH"
            && matches!(header[3], b'2'..=b'5')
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
    json!({"samples":times.len(),"p50_us":at(50),"p95_us":at(95),"max_us":at(100)})
}

pub(super) fn run(log: &mut dyn Write, target: &str, input: &mut dyn Read) -> Result<()> {
    let v = match target {
        "intel" | "intel-live" | "intel-cpu" | "intel-hybrid" => INTEL,
        "amd" | "amd-live" | "amd-cpu" | "amd-hybrid" => AMD,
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
        json!({"stage":"prepare_video","vendor":target,"codec":"hevc"})
    )?;
    let gpu = Gpu::new(Some(&dxgi), D3D_DRIVER_TYPE_UNKNOWN)?;
    if matches!(target, "amd-cpu" | "intel-cpu") {
        return super::cpu_probe::run(&gpu, input, log);
    }
    if target.ends_with("-live") || target.ends_with("-hybrid") {
        replay(&gpu, input, log, target.ends_with("-hybrid"))
    } else {
        execute(&gpu, input, log)
    }
}
// Offline EVH5 replay through the actual live decoder and RGBA output.
// Only a separate array of pass/fail words is staged after all frames.
fn replay(gpu: &Gpu, input: &mut dyn Read, log: &mut dyn Write, hybrid: bool) -> Result<()> {
    let (w, h, profile) = size(input)?;
    ensure!(profile == b'5', "live replay needs EVH5");
    let mut decoder = super::Decoder::with_entropy(&gpu.device, &gpu.ctx, w, h, hybrid)?;
    let source = format!(
        "{}\n{}\n{}",
        super::movie_kernel::LIVE,
        super::movie_kernel::SOURCE,
        super::movie_kernel::OUTPUT
    );
    let verify = gpu.compile(layouts(AMD)[0], s!("movieCheck"), &source)?;
    let data = gpu.buffer(5, Some(&[0; 5]))?;
    let result = gpu.buffer(MAX_FRAMES as u32, None)?;
    let mut views = [None, None, Some(gpu.view(&result)?)];
    let mut packet_buf = vec![0u32; 5 + crate::video_output::MAX_BYTES / 4];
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
        let texture = texture.context("output")?;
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
            let submitted = decoder.submit(bytes, key, Some((&texture, (w, h))));
            ctx.End(&finish);
            submitted?;
            stamps.push((start, finish, key));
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
        json!({"frames":frames,"keys":keys,"p_gpu":distribution(delta),"idr_gpu":distribution(intra),"verified":status[..frames].iter().filter(|v|**v==0x80000000).count(),"first_failed":first,"code":first.map(|i|status[i]&0x7fff_ffff)})
    )?;
    if let Some(frame) = first {
        anyhow::bail!(
            "live decoder mismatch hybrid={hybrid} frame={frame} status={:#x}",
            status[frame]
        );
    }
    Ok(())
}

fn execute(gpu: &Gpu, input: &mut dyn Read, log: &mut dyn Write) -> Result<()> {
    let (w, h, profile) = size(input)?;
    let quantized = matches!(profile, b'3' | b'5');
    let ip = matches!(profile, b'4' | b'5');
    let rows = h.div_ceil(32);
    let area = rows * 32 * w;
    let start = Instant::now();
    let audit = cfg!(test) && w == 256 && profile == b'2';
    let words = MAX_FRAMES + if audit { 3 * 8 * 768 } else { 0 };
    let src = format!(
        "#define MOVIE_AUDIT 1\n#define MOVIE_COLUMNS {}\n#define MOVIE_QUANTIZED {}\n#define MOVIE_IP {}\n{}",
        w / 32,
        u32::from(quantized),u32::from(ip),
        super::movie_kernel::SOURCE
    );
    let shader = |entry| gpu.compile(layouts(INTEL)[0], entry, &src);
    let stages = if audit {
        Some([
            shader(s!("movieAudit"))?,
            gpu.compile(
                layouts(INTEL)[0],
                s!("movieAudit"),
                &src.replace("MOVIE_AUDIT 1", "MOVIE_AUDIT 2"),
            )?,
        ])
    } else {
        None
    };
    let index = shader(s!("movieIndex")).context("index")?;
    let decode = shader(s!("movieEntropy")).context("entropy")?;
    let motion = if ip {
        Some(shader(s!("movieMotion")).context("motion")?)
    } else {
        None
    };
    let predict = shader(s!("moviePredict")).context("prediction")?;
    let filters = if quantized {
        Some([
            shader(s!("movieInverse"))?,
            shader(s!("movieVertical"))?,
            shader(s!("movieHorizontal"))?,
            shader(s!("movieClassify"))?,
            shader(s!("movieApply"))?,
        ])
    } else {
        None
    };
    let check = shader(s!("movieCheck")).context("verification")?;
    writeln!(
        log,
        "{}",
        json!({"stage":"video_ready","quantized":quantized,"predictive":ip,"width":w,"height":h,"slices":rows,"setup_ms":start.elapsed().as_millis()})
    )?;
    let mut buf = vec![0u32; 5 + area as usize];
    buf[3] = w;
    buf[4] = h;
    let data = gpu.buffer(buf.len() as u32, Some(&buf))?;
    // Each inter CTU adds one packed quarter-sample vector per 8x8
    // region. Tags share the low-cost edge map. No reference blit.
    let per_ctu = 3 + 192 + 16 + if ip { 16 } else { 0 };
    let jobs = gpu.buffer(256 + rows * per_ctu * (w / 32), None)?;
    let image = gpu.buffer(area * 3 / 2, None)?;
    let report = gpu.buffer(words as u32, None)?;
    let job_view = gpu.view(&jobs)?;
    let image_view = gpu.view(&image)?;
    // Alternate output and reference UAVs. Both hold original GPU
    // reconstruction data. Intra-only profiles allocate just one.
    let prior = if ip {
        Some(gpu.view(&gpu.buffer(area * 3 / 2, None)?)?)
    } else {
        None
    };
    let mut views = [
        Some(job_view.clone()),
        Some(image_view),
        Some(gpu.view(&report)?),
        prior,
    ];
    let timer = gpu.query(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
    let mut samples = Vec::new();
    let mut status = vec![0u32; words];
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
                ByteWidth: (words * 4) as u32,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut stage),
        )?;
        let stage = stage.context("metadata")?;
        ctx.CSSetShaderResources(0, Some(&[srv]));
        ctx.CSSetUnorderedAccessViews(0, 4, Some(views.as_ptr()), None);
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
                if ip && frames != 0 {
                    views.swap(1, 3);
                    ctx.CSSetUnorderedAccessViews(0, 4, Some(views.as_ptr()), None);
                }
                ctx.ClearUnorderedAccessViewUint(
                    views[1].as_ref().context("missing output surface")?,
                    &[0; 4],
                );
                ctx.CSSetShader(&index, None);
                ctx.Dispatch(buf[0].div_ceil(128), 1, 1);
                ctx.CSSetShader(&decode, None);
                ctx.Dispatch(rows, 1, 1);
                ctx.End(&stamps[1]);
                if let Some(pair) = stages.as_ref().filter(|_| frames < 2) {
                    ctx.CSSetShader(&pair[0], None);
                    ctx.Dispatch(12, 4, 1);
                }
                if let Some([inverse, ..]) = &filters {
                    ctx.CSSetShader(inverse, None);
                    ctx.Dispatch(96 * (w / 32), rows, 1);
                }
                if let Some(compensate) = motion.as_ref().filter(|_| frames != 0) {
                    ctx.CSSetShader(compensate, None);
                    ctx.Dispatch(w / 8, rows * 4, 1);
                }
                ctx.CSSetShader(&predict, None);
                ctx.Dispatch(rows, 1, 1);
                if let Some([_, vertical, horizontal, classify, apply]) = &filters {
                    ctx.CSSetShader(vertical, None);
                    ctx.Dispatch(w.div_ceil(64), rows, 3);
                    ctx.CSSetShader(horizontal, None);
                    ctx.Dispatch(w / 32, rows.div_ceil(2), 3);
                    ctx.CSSetShader(classify, None);
                    ctx.Dispatch(w.div_ceil(64), 4 * rows, 3);
                    ctx.CSSetShader(apply, None);
                    ctx.Dispatch((area * 3 / 2).div_ceil(1024), 1, 1);
                }
                ctx.End(&stamps[2]);
                if let Some(pair) = stages.as_ref().filter(|_| frames < 2) {
                    ctx.CSSetShader(&pair[1], None);
                    ctx.Dispatch(12, 4, 1);
                }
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
            words,
        ));
        ctx.Unmap(&stage, 0);
        ctx.GetData(
            &timer,
            Some(std::ptr::from_mut(&mut clock).cast()),
            std::mem::size_of_val(&clock) as u32,
            0,
        )?;
    }
    #[cfg(test)]
    if audit {
        let expected = include_bytes!("fixtures/detail.fnv");
        for (row, data) in status[MAX_FRAMES..]
            .as_chunks::<{ 3 * 768 }>()
            .0
            .iter()
            .enumerate()
        {
            for field in 0..3 {
                for i in 0..768 {
                    let idx = i * 3 + field;
                    let off = 4 * (row * 768 * 3 + idx);
                    let want = u32::from_le_bytes(expected[off..off + 4].try_into()?);

                    if data[idx] != want {
                        eprintln!("audit row={row} block={i} field={field} desc={:#x} want={want:#x} got={:#x}",data[i*3],data[idx]);
                        break;
                    }
                }
            }
        }
    }
    let mut entropy = Vec::new();
    let mut reconstruction = Vec::new();
    let mut total = Vec::new();
    let mut p_times = Vec::new();
    let mut p_count = 0usize;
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
        let predicted = ip && i > 0;
        p_count += usize::from(predicted);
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
            let elapsed = (ticks[2] - ticks[0]) as f64 * unit;
            total.push(elapsed);
            if predicted {
                p_times.push(elapsed);
            }
        }
    }
    writeln!(
        log,
        "{}",
        json!({"frames":frames,"verified_p":p_count,"p_decode":distribution(p_times),"verified":frames-failures,"failed_frames":failures,"entropy":distribution(entropy),"reconstruction":distribution(reconstruction),"decode":distribution(total)})
    )?;
    ensure!(
        failures == 0,
        "HEVC validation failed (95 = reconstructed checksum mismatch)"
    );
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
            false
        )
        .is_err());
        let result = replay(
            &gpu,
            &mut &include_bytes!("fixtures/motion_qp.evh")[..],
            &mut log,
            false,
        );
        let mut hybrid = Vec::new();
        replay(
            &gpu,
            &mut &include_bytes!("fixtures/motion_qp.evh")[..],
            &mut hybrid,
            true,
        )?;
        eprintln!("{}", String::from_utf8_lossy(&log));
        result?;
        let report: serde_json::Value = serde_json::from_slice(&log)?;
        assert_eq!(report["verified"], 6);
        assert_eq!(report["keys"], 1);
        assert_eq!(report["first_failed"], serde_json::Value::Null);
        assert_eq!(report["frames"], 6);
        Ok(())
    }
    #[test]
    fn moving_nvenc_detail() -> Result<()> {
        let gpu = Gpu::new(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        )?;
        let mut log = Vec::new();
        let mut outcome = Ok(());
        for mut fixture in [
            &include_bytes!("fixtures/detail.evh")[..],
            &include_bytes!("fixtures/quantized.evh")[..],
            &include_bytes!("fixtures/motion.evh")[..],
            &include_bytes!("fixtures/motion_qp.evh")[..],
        ] {
            let profile = fixture[3];
            let result = execute(&gpu, &mut fixture, &mut log);
            if result.is_ok() {
                let summary: serde_json::Value = serde_json::from_slice(
                    log.split(|b| *b == b'\n')
                        .rfind(|v| !v.is_empty())
                        .context("summary")?,
                )?;
                let expected = match profile {
                    b'4' => 4,
                    b'5' => 5,
                    _ => 0,
                };
                assert_eq!(summary["verified_p"], expected);
            }
            eprintln!("{}", String::from_utf8_lossy(&log));
            outcome = outcome.and(result);
            log.clear();
        }
        outcome
    }
}
