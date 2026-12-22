//! AV1 Main low-delay OBU parsing and Vulkan Video parameter translation.
//! cros-codecs only parses syntax. Pixel reconstruction stays on the video queue.
use anyhow::{Context, Result, bail, ensure};
use ash::vk::{self, native as n};
use cros_codecs::codec::av1::parser::{
    BitDepth, FrameHeaderObu as Header, FrameType, ObuAction, ParsedObu, Parser, Profile,
    SequenceHeaderObu as Sequence, TileGroupObu,
};
use std::rc::Rc;

#[derive(Default)]
pub(super) struct Stream {
    parser: Parser,
    sequence: Option<Rc<Sequence>>,
    references: [Option<Reference>; 8],
}

#[derive(Clone, Copy)]
pub(super) struct Reference {
    pub slot: usize,
    pub info: n::StdVideoDecodeAV1ReferenceInfo,
}

pub(super) struct Picture {
    pub sequence: Rc<Sequence>,
    pub header: Header,
    offset: u32,
    tiles: Tiles,
    pub target: Reference,
    references: [Reference; 7],
    count: usize,
    names: [i32; 7],
    pub changed: bool,
}

#[derive(Default)]
struct Tiles {
    offsets: Vec<u32>,
    sizes: Vec<u32>,
}
impl Tiles {
    fn append(&mut self, group: &TileGroupObu<'_>, end: usize) -> Result<()> {
        ensure!(
            group.tg_start as usize == self.offsets.len()
                && group.tg_end < 512
                && group.tg_end >= group.tg_start
                && group.tiles.len() == (group.tg_end - group.tg_start + 1) as usize,
            "Out of order AV1 tile group"
        );
        let base = end
            .checked_sub(group.obu.as_ref().len())
            .context("AV1 tile base")?;
        for tile in &group.tiles {
            let start = base + tile.tile_offset as usize;
            ensure!(
                tile.tile_size != 0 && start + tile.tile_size as usize <= end,
                "Invalid AV1 tile range"
            );
            self.offsets.push(start.try_into()?);
            self.sizes.push(tile.tile_size);
        }
        Ok(())
    }
}

impl Stream {
    pub fn read(&mut self, bytes: &[u8]) -> Result<Option<Picture>> {
        // The upstream parser assumes syntax invariants. A malformed unit
        // ends this session; never reuse partially updated parser state.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.parse(bytes)))
            .map_err(|_| anyhow::anyhow!("Invalid AV1 syntax"))?
    }

    fn parse(&mut self, bytes: &[u8]) -> Result<Option<Picture>> {
        let mut start = 0;
        let mut header = None;
        let mut tiles = Tiles::default();
        let mut changed = false;
        while start < bytes.len() {
            let data = &bytes[start..];
            ensure!(data[0] & 0x83 == 2, "Expected sized low-overhead AV1 OBU");
            let ObuAction::Process(obu) = self.parser.read_obu(data).map_err(anyhow::Error::msg)?
            else {
                bail!("Unexpected AV1 operating point")
            };
            ensure!(
                obu.bytes_used > 0 && obu.bytes_used <= data.len(),
                "Invalid AV1 OBU size"
            );
            let end = start + obu.bytes_used;
            let unit = self.parser.parse_obu(obu).map_err(anyhow::Error::msg)?;
            match unit {
                ParsedObu::SequenceHeader(seq) => {
                    ensure!(header.is_none(), "Sequence change inside a picture");
                    validate_sequence(&seq)?;
                    changed |= self.sequence.as_deref() != Some(&seq);
                    self.sequence = Some(seq);
                }
                ParsedObu::Frame(frame) => {
                    ensure!(header.is_none(), "Multiple AV1 pictures in one access unit");
                    header = Some((frame.header, start as u32));
                    tiles.append(&frame.tile_group, end)?;
                }
                ParsedObu::FrameHeader(h) => {
                    ensure!(header.is_none(), "Duplicate AV1 frame header");
                    header = Some((h, start as u32));
                }
                ParsedObu::TileGroup(group) => {
                    ensure!(header.is_some(), "AV1 tile before frame header");
                    tiles.append(&group, end)?;
                }
                ParsedObu::TemporalDelimiter | ParsedObu::Metadata | ParsedObu::Padding => {}
                _ => bail!("Unexpected AV1 OBU"),
            }
            start = end;
        }
        let Some((header, offset)) = header else {
            return Ok(None);
        };
        let sequence = self.sequence.clone().context("Missing AV1 sequence")?;
        let t = &header.tile_info;
        ensure!(
            header.show_frame
                && !header.show_existing_frame
                && !header.use_superres
                && !header.film_grain_params.apply_grain,
            "Expected a low-delay AV1 frame"
        );
        ensure!(
            header.frame_width > 0
                && header.frame_height > 0
                && header.frame_width <= u32::from(sequence.max_frame_width_minus_1) + 1
                && header.frame_height <= u32::from(sequence.max_frame_height_minus_1) + 1,
            "Invalid AV1 extent"
        );
        ensure!(
            t.tile_cols > 0
                && t.tile_cols <= 64
                && t.tile_rows > 0
                && t.tile_rows <= 64
                && (t.tile_cols * t.tile_rows) as usize == tiles.sizes.len(),
            "Incomplete AV1 picture"
        );
        ensure!(
            !changed || header.frame_type == FrameType::KeyFrame,
            "AV1 sequence change without key picture"
        );
        if header.frame_type == FrameType::KeyFrame {
            self.references.fill(None);
        }
        let mut names = [-1; 7];
        let slot = (0..9)
            .find(|slot| !self.references.iter().flatten().any(|r| r.slot == *slot))
            .context("AV1 DPB exhausted")?;
        let target = Reference {
            slot,
            info: reference(&header),
        };
        let mut references = [target; 7];
        let mut count = 0;
        if !header.frame_is_intra {
            for (name, &index) in names.iter_mut().zip(&header.ref_frame_idx) {
                let r = self
                    .references
                    .get(index as usize)
                    .copied()
                    .flatten()
                    .context("Missing AV1 reference")?;
                if !references[..count].iter().any(|entry| entry.slot == r.slot) {
                    references[count] = r;
                    count += 1;
                }
                *name = r.slot as i32;
            }
        }
        Ok(Some(Picture {
            sequence,
            header,
            offset,
            tiles,
            target,
            references,
            count,
            names,
            changed,
        }))
    }

    pub fn finish(&mut self, p: &Picture) -> Result<()> {
        self.parser
            .ref_frame_update(&p.header)
            .map_err(anyhow::Error::msg)?;
        for (i, r) in self.references.iter_mut().enumerate() {
            if p.header.refresh_frame_flags & (1 << i) != 0 {
                *r = Some(p.target);
            }
        }
        Ok(())
    }
}

// AV1 names at most seven distinct references. Keep the corresponding
// Vulkan records on the stack and borrow them only during command recording.
pub(super) struct Bindings {
    pictures: [vk::VideoPictureResourceInfoKHR<'static>; 7],
    target: vk::VideoPictureResourceInfoKHR<'static>,
    output: vk::VideoPictureResourceInfoKHR<'static>,
    buffer: vk::Buffer,
    size: u64,
}

fn validate_sequence(s: &Sequence) -> Result<()> {
    let c = &s.color_config;
    ensure!(
        s.seq_profile == Profile::Profile0
            && !c.mono_chrome
            && c.subsampling_x
            && c.subsampling_y
            && s.bit_depth != BitDepth::Depth12,
        "AV1 Main 4:2:0 8/10-bit required"
    );
    ensure!(
        !s.frame_id_numbers_present_flag
            && !s.film_grain_params_present
            && s.operating_points_cnt_minus_1 == 0,
        "Unsupported AV1 sequence tools"
    );
    Ok(())
}

fn mask(bits: [bool; 8]) -> u8 {
    bits.iter()
        .enumerate()
        .fold(0, |mask, (i, &v)| mask | (u8::from(v) << i))
}

fn reference(h: &Header) -> n::StdVideoDecodeAV1ReferenceInfo {
    let mut r = n::StdVideoDecodeAV1ReferenceInfo {
        frame_type: h.frame_type as u8,
        RefFrameSignBias: mask(h.ref_frame_sign_bias),
        OrderHint: h.order_hint as u8,
        SavedOrderHints: h.order_hints.map(|x| x as u8),
        // SAFETY: StdVideo flags are integer bitfields; clear reserved bits.
        flags: unsafe { std::mem::zeroed() },
    };
    r.flags
        .set_disable_frame_end_update_cdf(h.disable_frame_end_update_cdf.into());
    r.flags
        .set_segmentation_enabled(h.segmentation_params.segmentation_enabled.into());
    r
}

impl Picture {
    pub fn bindings(
        &self,
        layered: bool,
        view: impl Fn(usize) -> vk::ImageView,
        output: Option<vk::ImageView>,
        buffer: vk::Buffer,
        size: u64,
    ) -> Bindings {
        let (width, height) = self.extent();
        let picture = |slot| {
            vk::VideoPictureResourceInfoKHR::default()
                .image_view_binding(view(slot))
                .base_array_layer(if layered { slot as u32 } else { 0 })
                .coded_extent(vk::Extent2D { width, height })
        };
        let target = picture(self.target.slot);
        let mut pictures = [target; 7];
        for (image, r) in pictures.iter_mut().zip(&self.references[..self.count]) {
            *image = picture(r.slot);
        }
        let output = output.map_or(target, |v| target.image_view_binding(v).base_array_layer(0));
        Bindings {
            pictures,
            target,
            output,
            buffer,
            size,
        }
    }
    pub fn with_decode<T>(
        &self,
        b: &Bindings,
        submit: impl FnOnce(
            vk::VideoPictureResourceInfoKHR<'_>,
            &[vk::VideoReferenceSlotInfoKHR<'_>],
            &vk::VideoDecodeInfoKHR<'_>,
            &[usize],
        ) -> T,
    ) -> T {
        let mut details = [vk::VideoDecodeAV1DpbSlotInfoKHR::default(); 7];
        let mut slots = [vk::VideoReferenceSlotInfoKHR::default(); 7];
        let mut used = [self.target.slot; 8];
        for (i, detail) in details.iter_mut().take(self.count).enumerate() {
            let r = &self.references[i];
            *detail = vk::VideoDecodeAV1DpbSlotInfoKHR::default().std_reference_info(&r.info);
            slots[i] = vk::VideoReferenceSlotInfoKHR::default()
                .slot_index(r.slot as i32)
                .picture_resource(&b.pictures[i])
                .push_next(detail);
            used[i] = r.slot;
        }
        let slots = &slots[..self.count];
        let mut info =
            vk::VideoDecodeAV1DpbSlotInfoKHR::default().std_reference_info(&self.target.info);
        let setup = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(self.target.slot as i32)
            .picture_resource(&b.target)
            .push_next(&mut info);
        self.with_picture(|mut codec| {
            let decode = vk::VideoDecodeInfoKHR::default()
                .src_buffer(b.buffer)
                .src_buffer_range(b.size)
                .dst_picture_resource(b.output)
                .setup_reference_slot(&setup)
                .reference_slots(slots)
                .push_next(&mut codec);
            submit(b.target, slots, &decode, &used[..=self.count])
        })
    }
    pub fn ten_bit(&self) -> bool {
        self.sequence.bit_depth == BitDepth::Depth10
    }
    pub fn extent(&self) -> (u32, u32) {
        (self.header.frame_width, self.header.frame_height)
    }
    pub fn level(&self) -> u32 {
        self.sequence.operating_points[0].seq_level_idx.into()
    }

    // All StdVideo pointers borrow locals and are consumed synchronously
    // inside the closure, before any backing arrays can go out of scope.
    pub fn with_sequence<T>(&self, create: impl FnOnce(&n::StdVideoAV1SequenceHeader) -> T) -> T {
        let s = &self.sequence;
        let c = &s.color_config;
        let mut color = n::StdVideoAV1ColorConfig {
            BitDepth: if self.ten_bit() { 10 } else { 8 },
            subsampling_x: 1,
            subsampling_y: 1,
            color_primaries: c.color_primaries as u32,
            transfer_characteristics: c.transfer_characteristics as u32,
            matrix_coefficients: c.matrix_coefficients as u32,
            chroma_sample_position: c.chroma_sample_position as u32,
            // SAFETY: integer flags and reserved bytes only.
            ..unsafe { std::mem::zeroed() }
        };
        color.flags.set_color_range(u32::from(c.color_range));
        color
            .flags
            .set_separate_uv_delta_q(u32::from(c.separate_uv_delta_q));
        color
            .flags
            .set_color_description_present_flag(u32::from(c.color_description_present_flag));
        let mut timing = n::StdVideoAV1TimingInfo {
            num_units_in_display_tick: s.timing_info.num_units_in_display_tick,
            time_scale: s.timing_info.time_scale,
            num_ticks_per_picture_minus_1: s.timing_info.num_ticks_per_picture_minus_1,
            // SAFETY: flags are an integer bitfield.
            flags: unsafe { std::mem::zeroed() },
        };
        timing
            .flags
            .set_equal_picture_interval(s.timing_info.equal_picture_interval.into());
        let mut seq = n::StdVideoAV1SequenceHeader {
            seq_profile: s.seq_profile as u32,
            frame_width_bits_minus_1: s.frame_width_bits_minus_1,
            frame_height_bits_minus_1: s.frame_height_bits_minus_1,
            max_frame_width_minus_1: s.max_frame_width_minus_1,
            max_frame_height_minus_1: s.max_frame_height_minus_1,
            order_hint_bits_minus_1: s.order_hint_bits_minus_1.max(0) as u8,
            seq_force_integer_mv: s.seq_force_integer_mv as u8,
            seq_force_screen_content_tools: s.seq_force_screen_content_tools as u8,
            pColorConfig: &color,
            // SAFETY: absent optional pointers are null, unused fields are integers.
            ..unsafe { std::mem::zeroed() }
        };
        if s.timing_info_present_flag {
            seq.pTimingInfo = &timing;
        }
        seq.flags.set_still_picture(u32::from(s.still_picture));
        seq.flags
            .set_reduced_still_picture_header(u32::from(s.reduced_still_picture_header));
        seq.flags
            .set_use_128x128_superblock(u32::from(s.use_128x128_superblock));
        seq.flags
            .set_enable_filter_intra(u32::from(s.enable_filter_intra));
        seq.flags
            .set_enable_intra_edge_filter(u32::from(s.enable_intra_edge_filter));
        seq.flags
            .set_enable_interintra_compound(u32::from(s.enable_interintra_compound));
        seq.flags
            .set_enable_masked_compound(u32::from(s.enable_masked_compound));
        seq.flags
            .set_enable_warped_motion(u32::from(s.enable_warped_motion));
        seq.flags
            .set_enable_dual_filter(u32::from(s.enable_dual_filter));
        seq.flags
            .set_enable_order_hint(u32::from(s.enable_order_hint));
        seq.flags.set_enable_jnt_comp(u32::from(s.enable_jnt_comp));
        seq.flags
            .set_enable_ref_frame_mvs(u32::from(s.enable_ref_frame_mvs));
        seq.flags.set_enable_superres(u32::from(s.enable_superres));
        seq.flags.set_enable_cdef(u32::from(s.enable_cdef));
        seq.flags
            .set_enable_restoration(u32::from(s.enable_restoration));
        seq.flags
            .set_timing_info_present_flag(u32::from(s.timing_info_present_flag));
        seq.flags.set_initial_display_delay_present_flag(u32::from(
            s.initial_display_delay_present_flag,
        ));
        create(&seq)
    }

    pub fn with_picture<T>(
        &self,
        submit: impl FnOnce(vk::VideoDecodeAV1PictureInfoKHR<'_>) -> T,
    ) -> T {
        let h = &self.header;
        let t = &h.tile_info;
        let cols = t.mi_col_starts.map(|v| v as u16);
        let rows = t.mi_row_starts.map(|v| v as u16);
        let widths = t.width_in_sbs_minus_1.map(|v| v as u16);
        let heights = t.height_in_sbs_minus_1.map(|v| v as u16);
        let mut tile = n::StdVideoAV1TileInfo {
            TileCols: t.tile_cols as u8,
            TileRows: t.tile_rows as u8,
            context_update_tile_id: t.context_update_tile_id as u16,
            tile_size_bytes_minus_1: t.tile_size_bytes.saturating_sub(1) as u8,
            pMiColStarts: cols.as_ptr(),
            pMiRowStarts: rows.as_ptr(),
            pWidthInSbsMinus1: widths.as_ptr(),
            pHeightInSbsMinus1: heights.as_ptr(),
            // SAFETY: flags and reserved bytes only.
            ..unsafe { std::mem::zeroed() }
        };
        tile.flags
            .set_uniform_tile_spacing_flag(t.uniform_tile_spacing_flag.into());
        let q = &h.quantization_params;
        let mut quant = n::StdVideoAV1Quantization {
            base_q_idx: q.base_q_idx as u8,
            DeltaQYDc: q.delta_q_y_dc as i8,
            DeltaQUDc: q.delta_q_u_dc as i8,
            DeltaQUAc: q.delta_q_u_ac as i8,
            DeltaQVDc: q.delta_q_v_dc as i8,
            DeltaQVAc: q.delta_q_v_ac as i8,
            qm_y: q.qm_y as u8,
            qm_u: q.qm_u as u8,
            qm_v: q.qm_v as u8,
            // SAFETY: integer flags only.
            flags: unsafe { std::mem::zeroed() },
        };
        quant.flags.set_using_qmatrix(u32::from(q.using_qmatrix));
        quant.flags.set_diff_uv_delta(u32::from(q.diff_uv_delta));
        let seg = &h.segmentation_params;
        let segmentation = n::StdVideoAV1Segmentation {
            FeatureEnabled: seg.feature_enabled.map(mask),
            FeatureData: seg.feature_data,
        };
        let lf = &h.loop_filter_params;
        let mut filter = n::StdVideoAV1LoopFilter {
            loop_filter_level: lf.loop_filter_level,
            loop_filter_sharpness: lf.loop_filter_sharpness,
            loop_filter_ref_deltas: lf.loop_filter_ref_deltas,
            loop_filter_mode_deltas: lf.loop_filter_mode_deltas,
            // SAFETY: reserved and optional flags are integer fields.
            ..unsafe { std::mem::zeroed() }
        };
        filter
            .flags
            .set_loop_filter_delta_enabled(u32::from(lf.loop_filter_delta_enabled));
        filter
            .flags
            .set_loop_filter_delta_update(u32::from(lf.loop_filter_delta_update));
        let c = &h.cdef_params;
        let cdef = n::StdVideoAV1CDEF {
            cdef_damping_minus_3: c.cdef_damping.saturating_sub(3) as u8,
            cdef_bits: c.cdef_bits as u8,
            cdef_y_pri_strength: c.cdef_y_pri_strength.map(|v| v as u8),
            cdef_y_sec_strength: c.cdef_y_sec_strength.map(|v| v.min(3) as u8),
            cdef_uv_pri_strength: c.cdef_uv_pri_strength.map(|v| v as u8),
            cdef_uv_sec_strength: c.cdef_uv_sec_strength.map(|v| v.min(3) as u8),
        };
        let lr = &h.loop_restoration_params;
        let restoration = n::StdVideoAV1LoopRestoration {
            FrameRestorationType: lr.frame_restoration_type.map(|v| v as u32),
            LoopRestorationSize: lr.loop_restoration_size,
        };
        let motion = n::StdVideoAV1GlobalMotion {
            GmType: h.global_motion_params.gm_type.map(|v| v as u8),
            gm_params: h.global_motion_params.gm_params,
        };
        let mut pic = n::StdVideoDecodeAV1PictureInfo {
            frame_type: h.frame_type as u32,
            current_frame_id: h.current_frame_id,
            OrderHint: h.order_hint as u8,
            primary_ref_frame: h.primary_ref_frame as u8,
            refresh_frame_flags: h.refresh_frame_flags as u8,
            interpolation_filter: h.interpolation_filter as u32,
            TxMode: h.tx_mode as u32,
            delta_q_res: q.delta_q_res as u8,
            delta_lf_res: lf.delta_lf_res,
            SkipModeFrame: h.skip_mode_frame.map(|v| v as u8),
            OrderHints: h.order_hints.map(|v| v as u8),
            pTileInfo: &tile,
            pQuantization: &quant,
            pSegmentation: &segmentation,
            pLoopFilter: &filter,
            pCDEF: &cdef,
            pLoopRestoration: &restoration,
            pGlobalMotion: &motion,
            // SAFETY: no frame IDs, super-resolution or film grain in this profile.
            ..unsafe { std::mem::zeroed() }
        };
        pic.flags
            .set_error_resilient_mode(u32::from(h.error_resilient_mode));
        pic.flags
            .set_disable_cdf_update(u32::from(h.disable_cdf_update));
        pic.flags
            .set_render_and_frame_size_different(u32::from(h.render_and_frame_size_different));
        pic.flags
            .set_is_filter_switchable(u32::from(h.is_filter_switchable));
        pic.flags
            .set_frame_size_override_flag(u32::from(h.frame_size_override_flag));
        pic.flags
            .set_buffer_removal_time_present_flag(u32::from(h.buffer_removal_time_present_flag));
        pic.flags.set_allow_intrabc(u32::from(h.allow_intrabc));
        pic.flags
            .set_frame_refs_short_signaling(u32::from(h.frame_refs_short_signaling));
        pic.flags
            .set_allow_high_precision_mv(u32::from(h.allow_high_precision_mv));
        pic.flags
            .set_is_motion_mode_switchable(u32::from(h.is_motion_mode_switchable));
        pic.flags
            .set_use_ref_frame_mvs(u32::from(h.use_ref_frame_mvs));
        pic.flags
            .set_disable_frame_end_update_cdf(u32::from(h.disable_frame_end_update_cdf));
        pic.flags
            .set_allow_warped_motion(u32::from(h.allow_warped_motion));
        pic.flags.set_reduced_tx_set(u32::from(h.reduced_tx_set));
        pic.flags
            .set_reference_select(u32::from(h.reference_select));
        pic.flags
            .set_skip_mode_present(u32::from(h.skip_mode_present));
        pic.flags
            .set_allow_screen_content_tools(h.allow_screen_content_tools);
        pic.flags.set_force_integer_mv(h.force_integer_mv);
        pic.flags.set_delta_q_present(q.delta_q_present.into());
        pic.flags
            .set_delta_lf_present(u32::from(lf.delta_lf_present));
        pic.flags.set_delta_lf_multi(u32::from(lf.delta_lf_multi));
        pic.flags
            .set_segmentation_enabled(u32::from(seg.segmentation_enabled));
        pic.flags
            .set_segmentation_update_map(u32::from(seg.segmentation_update_map));
        pic.flags
            .set_segmentation_temporal_update(u32::from(seg.segmentation_temporal_update));
        pic.flags
            .set_segmentation_update_data(u32::from(seg.segmentation_update_data));
        pic.flags.set_UsesLr(lr.uses_lr.into());
        pic.flags.set_usesChromaLr(lr.uses_chroma_lr.into());
        submit(
            vk::VideoDecodeAV1PictureInfoKHR::default()
                .std_picture_info(&pic)
                .reference_name_slot_indices(self.names)
                .frame_header_offset(self.offset)
                .tile_offsets(&self.tiles.offsets)
                .tile_sizes(&self.tiles.sizes),
        )
    }
}

#[test]
#[ignore = "Requires synthetic low-delay AV1 fixtures from the isolated Linux runner"]
fn isolated_linux_av1_hardware_parameters() {
    let root = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    for depth in [8, 10] {
        let data = std::fs::read(root.join(format!("av1-{depth}.ivf"))).unwrap();
        let mut bytes = &data[32..];
        let mut stream = Stream::default();
        for index in 0..4 {
            let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            let unit = &bytes[12..12 + count];
            let p = stream.read(unit).unwrap().unwrap();
            assert_eq!(p.extent(), (512, 128));
            assert_eq!(p.ten_bit(), depth == 10);
            assert_eq!(p.changed, index == 0);
            assert_eq!(p.count == 0, index == 0);
            assert!(
                p.references[..p.count]
                    .iter()
                    .all(|r| r.slot != p.target.slot)
            );
            use ash::vk::Handle;
            for layered in [false, true] {
                for distinct in [false, true] {
                    let view = |slot: usize| {
                        vk::ImageView::from_raw(if layered { 1 } else { slot as u64 + 1 })
                    };
                    let output = distinct.then(|| vk::ImageView::from_raw(32));
                    let buffer = vk::Buffer::from_raw(42);
                    let bindings = p.bindings(layered, view, output, buffer, count as u64);
                    p.with_decode(&bindings, |target, slots, decode, used| {
                        assert_eq!(decode.src_buffer, buffer);
                        assert_eq!(decode.src_buffer_range, count as u64);
                        assert_eq!(decode.reference_slot_count as usize, p.count);
                        assert_eq!(target.image_view_binding, view(p.target.slot));
                        assert_eq!(
                            target.base_array_layer,
                            if layered { p.target.slot as u32 } else { 0 }
                        );
                        assert_eq!(
                            decode.dst_picture_resource.image_view_binding,
                            output.unwrap_or(target.image_view_binding)
                        );
                        assert_eq!(
                            decode.dst_picture_resource.base_array_layer,
                            if distinct { 0 } else { target.base_array_layer }
                        );
                        assert_eq!(used.len(), slots.len() + 1);
                        assert_eq!(used.last(), Some(&p.target.slot));
                        // SAFETY: with_decode retains the setup record throughout the callback.
                        assert_eq!(
                            unsafe { (*decode.p_setup_reference_slot).slot_index },
                            p.target.slot as i32
                        );
                        for (slot, &index) in slots.iter().zip(used) {
                            assert_eq!(slot.slot_index, index as i32);
                            assert!(!slot.p_next.is_null());
                            assert!(p.names.contains(&slot.slot_index));
                        }
                    });
                }
            }
            assert!(p.level() < 32);
            p.with_sequence(|seq| {
                assert_eq!(seq.seq_profile, 0);
                assert_eq!(seq.max_frame_width_minus_1, 511);
                // SAFETY: this closure runs while the color config is borrowed.
                assert_eq!(unsafe { (*seq.pColorConfig).BitDepth }, depth);
            });
            p.with_picture(|info| {
                assert_eq!(info.tile_count, 2);
                assert!(!info.p_std_picture_info.is_null());
                assert_eq!(
                    info.reference_name_slot_indices.iter().all(|&s| s < 0),
                    index == 0
                );
                for (&offset, &size) in p.tiles.offsets.iter().zip(&p.tiles.sizes) {
                    assert!(
                        offset > info.frame_header_offset && (offset + size) as usize <= unit.len()
                    );
                }
            });
            stream.finish(&p).unwrap();
            bytes = &bytes[12 + count..];
        }
        assert!(bytes.is_empty());
    }
}

#[test]
fn rejects_malformed_and_unsupported_av1_before_decode() {
    for unit in [&[0x32, 0x70, 0][..], &[0x30], &[0x80], &[0x22, 1, 1]] {
        assert!(Stream::default().read(unit).is_err());
    }
    assert!(Stream::default().read(&[0x12, 0]).unwrap().is_none());
    let mut seq = Sequence::default();
    seq.color_config.subsampling_x = true;
    seq.color_config.subsampling_y = true;
    assert!(validate_sequence(&seq).is_ok());
    seq.bit_depth = BitDepth::Depth12;
    assert!(validate_sequence(&seq).is_err());
    seq.bit_depth = BitDepth::Depth10;
    seq.film_grain_params_present = true;
    assert!(validate_sequence(&seq).is_err());
    assert_eq!(
        mask([true, false, true, false, false, false, false, true]),
        133
    );
}
