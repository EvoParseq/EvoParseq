extern crate alloc;
#[path = "../../shared/src/video_format.rs"]
mod video_format;
#[path = "../src/video_layout.rs"]
mod video_layout;

#[path = "../src/video_vulkan/hevc_parameters.rs"]
mod hevc_parameters;
#[path = "../src/video_vulkan/output.rs"]
mod output;
#[path = "../src/video_vulkan/parameters.rs"]
mod parameters;
#[path = "../src/video_vulkan/surface_usage.rs"]
mod surface_usage;

fn drain_output(dpb: &mut lowlat_decode::h264::dpb::Dpb) -> Option<lowlat_decode::h264::dpb::Slot> {
    let mut latest = None;
    while let Some(output) = dpb.next_output() {
        dpb.taken(output.slot);
        latest = Some(output.slot);
    }
    latest
}

#[test]
fn presentation_releases_output_leases_beyond_the_dpb_capacity() {
    use lowlat_decode::h264::{Read, Stream, dpb::MAX_FRAMES};
    let mut healthy = Stream::new();
    let mut unacknowledged = Stream::new();
    let mut reproduced_exhaustion = false;
    let mut count = 0;
    let mut bytes = include_bytes!("data/h264-40-frames.bin").as_slice();
    while !bytes.is_empty() {
        let size = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let unit = &bytes[4..4 + size];
        bytes = &bytes[4 + size..];
        assert_eq!(healthy.read(unit).unwrap(), Read::Picture);
        let job = healthy.job().unwrap();
        let sps_lists = parameters::scaling(&job.sps.scaling);
        let pps_lists = parameters::scaling(&job.pps.scaling);
        let sps = parameters::sps(&job.sps, &sps_lists).unwrap();
        let pps = parameters::pps(&job.pps, &pps_lists);
        assert_eq!(sps.seq_parameter_set_id, pps.seq_parameter_set_id);
        assert_eq!(pps.pic_parameter_set_id, job.pps.id);
        healthy.finish().unwrap();
        assert!(drain_output(&mut healthy.dpb).is_some());
        assert!(drain_output(&mut healthy.dpb).is_none());
        count += 1;

        // The old consumer popped outputs without acknowledging ownership.
        // Verify this exact clip actually exposes the reported failure.
        if !reproduced_exhaustion {
            match unacknowledged.read(unit) {
                Err(lowlat_decode::ParseError::TooMany) => reproduced_exhaustion = true,
                Ok(Read::Picture) => {
                    unacknowledged.finish().unwrap();
                    while unacknowledged.next_output().is_some() {}
                }
                other => panic!("Unexpected parser result: {other:?}"),
            }
        }
    }
    assert!(count > MAX_FRAMES * 2);
    assert!(reproduced_exhaustion);
}

#[test]
fn annex_b_offsets_exclude_the_optional_zero_byte() {
    let bytes = [0, 0, 0, 1, 0x65, 0xaa, 0, 0, 1, 0x41, 0xbb];
    let units: Vec<_> = lowlat_decode::nal::Units::new(&bytes).collect();
    assert_eq!(
        parameters::slice_offset(&bytes, units[0].offset).unwrap(),
        1
    );
    assert_eq!(
        parameters::slice_offset(&bytes, units[1].offset).unwrap(),
        6
    );
    assert!(parameters::slice_offset(&bytes, 0).is_err());
    assert!(parameters::slice_offset(&bytes, 6).is_err());
    assert!(parameters::slice_offset(&bytes, bytes.len()).is_err());
}

#[test]
fn output_shader_is_valid_without_a_gpu() {
    let source = include_str!("../src/video_vulkan/present.wgsl");
    let module = naga::front::wgsl::parse_str(source).expect("Video shader must parse");
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .expect("Video shader must validate");
}

#[test]
fn h264_levels_use_vulkan_enum_values() {
    use ash::vk::native::*;
    assert_eq!(
        parameters::level(41).unwrap(),
        StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_1
    );
    assert_eq!(
        parameters::level(52).unwrap(),
        StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_2
    );
    assert!(parameters::level(0).is_err());
}

#[test]
fn scaling_lists_convert_raster_to_bitstream_scan_order() {
    let mut source = lowlat_decode::h264::sps::ScalingLists::FLAT;
    for (i, value) in source.list_4x4[0].iter_mut().enumerate() {
        *value = i as u8;
    }
    for (i, value) in source.list_8x8[0].iter_mut().enumerate() {
        *value = i as u8;
    }
    let output = parameters::scaling(&source);
    assert_eq!(output.ScalingList4x4[0][2], 4);
    assert_eq!(output.ScalingList8x8[0][2], 8);
    assert_eq!(output.ScalingList8x8[1], [16; 64]);
}

#[test]
fn hevc_main_metadata_and_reference_slots_match_shared_parser() {
    for fixture in [
        include_bytes!("data/hevc-40-frames.bin").as_slice(),
        include_bytes!("data/hevc-nvenc-ll-8-frames.bin").as_slice(),
        include_bytes!("data/hevc-main10-lowlat-8-frames.bin").as_slice(),
    ] {
        let mut stream = lowlat_decode::hevc::Stream::new();
        let mut headers = hevc_parameters::Headers::default();
        let mut pos = 0;
        let mut pictures = 0;
        while pos < fixture.len() {
            let size = u32::from_le_bytes(fixture[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            let bytes = &fixture[pos..pos + size];
            pos += size;
            headers.observe(bytes).unwrap();
            assert_eq!(
                stream.read(bytes).unwrap(),
                lowlat_decode::hevc::Read::Picture
            );
            let job = stream.job().unwrap();
            hevc_parameters::validate(&job.sps).unwrap();
            let (v, h) = headers.active(&job.sps).unwrap();
            let vp = hevc_parameters::profile(&v.header.ptl).unwrap();
            let sp = hevc_parameters::profile(&h.ptl).unwrap();
            let vb = hevc_parameters::buffers(&v.header.ordering);
            let sb = hevc_parameters::buffers(&h.ordering);
            let lists = hevc_parameters::scaling(&job.sps.scaling);
            let sets = job.sps.st_rps[..job.sps.num_short_term_ref_pic_sets as usize]
                .iter()
                .map(hevc_parameters::rps)
                .collect::<anyhow::Result<Vec<_>>>()
                .unwrap();
            let long = ash::vk::native::StdVideoH265LongTermRefPicsSps {
                used_by_curr_pic_lt_sps_flag: 0,
                lt_ref_pic_poc_lsb_sps: job.sps.lt_ref_pic_poc_lsb_sps,
            };
            let sps =
                hevc_parameters::sequence(&job.sps, h, &sp, &sb, &lists, &sets, &long).unwrap();
            let _vps = hevc_parameters::video(v, &vp, &vb);
            let pps = hevc_parameters::picture(
                &job.pps,
                &job.sps,
                headers.pps[job.pps.id as usize].unwrap(),
                &lists,
            );
            assert_eq!(sps.bit_depth_luma_minus8, job.sps.bit_depth_luma_minus8);
            assert_eq!(pps.pps_seq_parameter_set_id, sps.sps_seq_parameter_set_id);
            let slots: Vec<_> = (0..18).map(|i| Some((17 - i) as u32)).collect();
            let picture = hevc_parameters::decode_picture(job, &slots).unwrap();
            assert_eq!(picture.PicOrderCntVal, job.current.poc);
            use lowlat_decode::hevc::dpb::Set;
            for (set, actual) in [
                (Set::StCurrBefore, picture.RefPicSetStCurrBefore),
                (Set::StCurrAfter, picture.RefPicSetStCurrAfter),
                (Set::LtCurr, picture.RefPicSetLtCurr),
            ] {
                let expected: Vec<_> = job
                    .references
                    .as_slice()
                    .iter()
                    .flatten()
                    .filter(|r| r.set == set)
                    .map(|r| slots[r.slot].unwrap() as u8)
                    .collect();
                assert_eq!(&actual[..expected.len()], expected.as_slice());
                assert!(actual[expected.len()..].iter().all(|v| *v == 255));
            }
            for slice in job.slices.as_slice().iter().flatten() {
                let offset = parameters::slice_offset(bytes, slice.offset).unwrap() as usize;
                assert_eq!(&bytes[offset..offset + 3], &[0, 0, 1]);
            }
            stream.finish().unwrap();
            while let Some(out) = stream.next_output() {
                stream.dpb.taken(out.slot);
            }
            pictures += 1;
        }
        assert!(pictures >= 8);
    }
}
#[test]
fn hevc_rejects_reordering_and_truncated_parameter_sets() {
    for fixture in [
        include_bytes!("data/hevc-main10-first.bin").as_slice(),
        include_bytes!("data/hevc-reordered-first.bin").as_slice(),
    ] {
        let size = u32::from_le_bytes(fixture[..4].try_into().unwrap()) as usize;
        let bytes = &fixture[4..4 + size];
        assert!(hevc_parameters::Headers::default().observe(bytes).is_err());
    }
    for bytes in [
        &[0, 0, 1, 64, 1][..],
        &[0, 0, 1, 66, 1, 0][..],
        &[0, 0, 1, 68, 1][..],
    ] {
        assert!(hevc_parameters::Headers::default().observe(bytes).is_err());
    }
}

#[path = "../vendor/wgpu-hal/src/vulkan/semaphore_list.rs"]
mod semaphore_submit_contract;
/// Exercises the actual patched HAL on a headless Vulkan adapter (including
/// software Vulkan). No video decoding, image readback or production profile.
#[test]
fn linux_vulkan_native_and_wgpu_timeline_bridge() -> anyhow::Result<()> {
    use ash::vk;
    if unsafe { ash::Entry::load() }.is_err() {
        eprintln!("Vulkan sync fixture not exercised: Vulkan loader unavailable");
        return Ok(());
    }
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..Default::default()
    });
    let Some(adapter) = instance
        .enumerate_adapters(wgpu::Backends::VULKAN)
        .into_iter()
        .next()
    else {
        eprintln!("Vulkan sync fixture not exercised: no Vulkan adapter");
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (device, queue) =
        runtime.block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }.unwrap();
    let mut support = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut support);
    unsafe {
        hal.shared_instance()
            .raw_instance()
            .get_physical_device_features2(hal.raw_physical_device(), &mut features);
    }
    if support.timeline_semaphore == 0
        || unsafe {
            hal.shared_instance()
                .raw_instance()
                .get_physical_device_properties(hal.raw_physical_device())
        }
        .api_version
            < vk::API_VERSION_1_2
    {
        eprintln!("Vulkan sync fixture not exercised: timeline semaphores unavailable");
        return Ok(());
    }
    let raw = hal.raw_device().clone();
    let raw_queue = hal.raw_queue();
    drop(hal);
    let mut kind =
        vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
    let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
    let decoded = unsafe { raw.create_semaphore(&info, None)? };
    let graphics = unsafe { raw.create_semaphore(&info, None)? };
    let mut rendered = 0;
    let mut usage = surface_usage::Usage::default();
    for picture in 1..=8u64 {
        let target = picture as usize % 3;
        let reference = (target + 1) % 3;
        let wait_graphics = usage.decode_wait(&[reference, target]);
        let waits = [graphics];
        let signals = [decoded];
        let wait_values = [wait_graphics];
        let signal_values = [picture];
        let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&wait_values)
            .signal_semaphore_values(&signal_values);
        let native = vk::SubmitInfo::default()
            .wait_semaphores(&waits)
            .wait_dst_stage_mask(&stages)
            .signal_semaphores(&signals)
            .push_next(&mut timeline);
        unsafe {
            raw.queue_submit(raw_queue, &[native], vk::Fence::null())?;
        }
        usage.decoded(picture);
        usage.select(target);
        // Some pictures have no render; some are redrawn twice. Repeated
        // waits on an already-signalled timeline value must remain valid.
        for _ in 0..if picture % 3 == 0 { 0 } else { 2 } {
            usage.prepare(target);
            usage.prepare(target); // Clipped/repeated callback, still one signal.
            let (ready, value) = usage.stage().unwrap();
            assert!(usage.stage().is_none());
            rendered = value;
            let command = device.create_command_encoder(&Default::default()).finish();
            {
                let hal = unsafe { queue.as_hal::<wgpu::hal::api::Vulkan>() }.unwrap();
                hal.add_wait_semaphore(decoded, Some(ready), vk::PipelineStageFlags::ALL_COMMANDS);
                hal.add_signal_semaphore(graphics, Some(rendered));
            }
            queue.submit([command]);
            usage.finish();
        }
    }
    device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(std::time::Duration::from_secs(2)),
    })?;
    assert_eq!(unsafe { raw.get_semaphore_counter_value(decoded)? }, 8);
    assert_eq!(
        unsafe { raw.get_semaphore_counter_value(graphics)? },
        rendered
    );
    unsafe {
        raw.destroy_semaphore(decoded, None);
        raw.destroy_semaphore(graphics, None);
    }
    eprintln!(
        "Vulkan sync fixture exercised on {}",
        adapter.get_info().name
    );
    Ok(())
}

#[test]
fn linux_selected_h264_surface_stays_leased_without_exhausting_the_dpb() {
    let mut stream = lowlat_decode::h264::Stream::new();
    let mut selection = output::Selection::default();
    let mut selected = None;
    let mut seen = 0u32;
    let mut reused = false;
    for _ in 0..3 {
        // Includes IDR restarts with a retained output.
        let mut bytes = include_bytes!("data/h264-40-frames.bin").as_slice();
        while !bytes.is_empty() {
            let size = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            let unit = &bytes[4..4 + size];
            bytes = &bytes[4 + size..];
            assert_eq!(
                stream.read(unit).unwrap(),
                lowlat_decode::h264::Read::Picture
            );
            let target = stream.job().unwrap().current.slot;
            assert_ne!(
                Some(target),
                selected,
                "Selected output must not be overwritten"
            );
            reused |= seen & (1 << target) != 0;
            seen |= 1 << target;
            stream.finish().unwrap();
            if let Some(slot) = selection.latest(&mut stream.dpb) {
                selected = Some(slot);
            }
            assert!(selected.is_some());
            assert!(selection.latest(&mut stream.dpb).is_none());
        }
    }
    assert!(reused);
    selection.clear(&mut stream.dpb);
}

#[test]
fn linux_selected_hevc_surface_stays_leased_without_exhausting_the_dpb() {
    for fixture in [
        include_bytes!("data/hevc-40-frames.bin").as_slice(),
        include_bytes!("data/hevc-nvenc-ll-8-frames.bin").as_slice(),
    ] {
        let mut stream = lowlat_decode::hevc::Stream::new();
        let mut selection = output::Selection::default();
        let mut selected = None;
        for _ in 0..3 {
            let mut bytes = fixture;
            while !bytes.is_empty() {
                let size = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
                let unit = &bytes[4..4 + size];
                bytes = &bytes[4 + size..];
                assert_eq!(
                    stream.read(unit).unwrap(),
                    lowlat_decode::hevc::Read::Picture
                );
                assert_ne!(Some(stream.job().unwrap().current.slot), selected);
                stream.finish().unwrap();
                if let Some(slot) = selection.latest(&mut stream.dpb) {
                    selected = Some(slot);
                }
                assert!(selected.is_some());
                assert!(selection.latest(&mut stream.dpb).is_none());
            }
        }
        selection.clear(&mut stream.dpb);
    }
}

#[test]
fn linux_main10_metadata_preserves_depth_and_profile_without_allowing_444() {
    let fixture = include_bytes!("data/hevc-main10-lowlat-8-frames.bin");
    let size = u32::from_le_bytes(fixture[..4].try_into().unwrap()) as usize;
    let bytes = &fixture[4..4 + size];
    let mut headers = hevc_parameters::Headers::default();
    headers.observe(bytes).unwrap();
    let mut parser = lowlat_decode::hevc::Stream::new();
    assert_eq!(
        parser.read(bytes).unwrap(),
        lowlat_decode::hevc::Read::Picture
    );
    let job = parser.job().unwrap();
    hevc_parameters::validate(&job.sps).unwrap();
    assert_eq!(job.sps.bit_depth_luma_minus8, 2);
    assert_eq!(job.sps.profile_idc, 2);
    let (_, header) = headers.active(&job.sps).unwrap();
    assert_eq!(
        hevc_parameters::profile(&header.ptl)
            .unwrap()
            .general_profile_idc,
        2
    );
    let mut invalid = job.sps.clone();
    invalid.chroma_format_idc = 3;
    assert!(hevc_parameters::validate(&invalid).is_err());
    invalid.profile_idc = 4;
    hevc_parameters::validate(&invalid).unwrap();
    invalid.separate_colour_plane = true;
    assert!(hevc_parameters::validate(&invalid).is_err());
    invalid = job.sps.clone();
    invalid.bit_depth_chroma_minus8 = 0;
    assert!(hevc_parameters::validate(&invalid).is_err());
}

#[test]
fn linux_hevc_444_native_sps_keeps_full_chroma_profile_depth_and_crop() {
    let bytes = include_bytes!("../../crates/video/fixtures/hevc-444-10.sps");
    let nal = lowlat_decode::nal::Units::new(bytes).next().unwrap();
    let sps = lowlat_decode::hevc::sps::parse(&nal.bytes[2..]).unwrap();
    assert_eq!(sps.profile_idc, 4);
    assert_eq!(sps.chroma_format_idc, 3);
    assert_eq!(sps.bit_depth_luma_minus8, 2);
    hevc_parameters::validate(&sps).unwrap();
    let mut headers = hevc_parameters::Headers::default();
    headers.observe(bytes).unwrap();
    let h = headers.sps[sps.id as usize].as_ref().unwrap();
    let ptl = hevc_parameters::profile(&h.ptl).unwrap();
    let buffers = hevc_parameters::buffers(&h.ordering);
    let scaling = hevc_parameters::scaling(&sps.scaling);
    let rps = sps.st_rps[..sps.num_short_term_ref_pic_sets as usize]
        .iter()
        .map(hevc_parameters::rps)
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();
    let long = ash::vk::native::StdVideoH265LongTermRefPicsSps {
        used_by_curr_pic_lt_sps_flag: 0,
        lt_ref_pic_poc_lsb_sps: sps.lt_ref_pic_poc_lsb_sps,
    };
    let native = hevc_parameters::sequence(&sps, h, &ptl, &buffers, &scaling, &rps, &long).unwrap();
    assert_eq!(native.chroma_format_idc, 3);
    assert_eq!(native.bit_depth_luma_minus8, 2);
    assert_eq!(ptl.general_profile_idc, 4);
    for end in 5..bytes.len() / 2 {
        assert!(
            hevc_parameters::Headers::default()
                .observe(&bytes[..end])
                .is_err()
        );
    }
}

#[test]
fn desktop_queue_preserves_compressed_bursts_and_codec() {
    use evoparseq_client::{
        video_output::{MAX_BYTES, Queue},
        video_stream::Codec,
    };
    for codec in [Codec::H264, Codec::Hevc] {
        let mut queue = Queue::default();
        for id in 0..9 {
            assert!(queue.submit_native_codec(vec![id; 8192], id == 0, id == 0, 0, codec));
            queue.set_last_packet(0, true);
        }
        for id in 0..9 {
            let frame = queue.pop().unwrap();
            assert_eq!(frame.codec, codec);
            assert!(frame.bytes.iter().all(|byte| *byte == id));
            assert!(frame.picture);
            queue.recycle(frame.bytes);
        }
        assert!(queue.pop().is_none());
        assert_eq!(queue.report.queue_bytes, 0);
        assert!(!queue.submit_native_codec(vec![0; MAX_BYTES + 1], true, true, 0, codec));
    }
}

#[test]
fn timeline_append_transfers_waits_out_of_the_source_list() {
    use semaphore_submit_contract::SemaphoreList;
    let mut batch = SemaphoreList::default();
    let mut pending = SemaphoreList::default();
    assert!(pending.is_empty());
    pending.push_timeline(ash::vk::Semaphore::null(), 5);
    assert!(!pending.is_empty());
    batch.append(&mut pending);
    assert!(pending.is_empty());
    assert!(!batch.is_empty());
}
