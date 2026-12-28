# Desktop video compatibility

Scope is the Windows host and both desktop clients at `36203572`. This is a source audit. A request can pass settings validation and still fail hardware negotiation. No row implies support on every GPU, driver, display or compositor.

## Current requests

Each codec column describes ordinary presentation. The last two columns apply to the codecs marked Yes on that row. Zero copy is a local requirement to present the original decoded surface without an application-side image copy or separate conversion pass. It does not select a host encoder or guarantee direct scanout.

| Effective video | H.264 | HEVC | AV1 Main | Windows Zero copy | Linux Zero copy |
|---|---|---|---|---|---|
| SDR 8-bit 4:2:0 | Yes | Yes | Yes | Conditional NV12 | Conditional NV12 |
| SDR 10-bit 4:2:0 | No | Yes | Yes | Conditional P010 | Conditional P010 |
| HDR 10-bit 4:2:0 | No | Yes | Yes | Conditional P010, PQ/BT.2020 | Rejected at startup |
| SDR 8-bit 4:4:4 | No | Yes | No | No | No |
| SDR 10-bit 4:4:4 | No | No | No | No | No |
| HDR 10-bit 4:4:4 | No | No | No | No | No |

EvoHEVC is a separate Windows-only HEVC compute profile. It requires NVIDIA encoding and an eligible AMD or Intel client, 720p or 1080p, 8-bit SDR 4:2:0 and ordinary presentation.

### What the controls do

- [Settings events](../client/src/gui/app.rs) let the last enabled color option win. Selecting 4:4:4 clears HDR and explicit 10-bit. Selecting HDR or 10-bit clears 4:4:4. HDR implies effective 10-bit even when the independent SDR depth bit is false. Turning HDR off restores the independent depth choice.
- [Desktop settings](../client/src/desktop.rs) mask Zero copy while 4:4:4 or EvoHEVC is selected. Before saving, changing back can reveal the previous toggle. Saving an incompatible profile clears the stored request. Switching to H.264 clears all advanced color options.
- [Shared validation](../crates/evoparseq-core/src/config.rs) also rejects invalid color combinations supplied outside the UI. [Live control](../crates/evoparseq-core/src/control.rs) carries HDR, explicit depth and chroma independently. Zero copy stays local.
- The shared selector currently permits HDR with Zero copy on Linux. [Linux startup](../linux/src/stream.rs) explicitly rejects it. A future settings change should surface this before connecting and keep saved requests explicit. No silent downgrade to SDR or normal rendering.

## Where a valid request can stop

| Stage | Required checks |
|---|---|
| Windows capture | [DXGI](../crates/evoparseq-core/src/windows.rs) needs an active HDR source for HDR capture. SDR 10-bit does not require HDR and cannot restore precision lost at capture. |
| Host encode | [NVENC](../crates/evoparseq-core/src/nvenc.rs), [Quick Sync](../crates/evoparseq-core/src/quicksync.rs) and [AMF](../crates/evoparseq-core/src/amf.rs) depend on actual codec, profile, input format and driver support. The host admits 4:4:4 only for NVIDIA or Intel HEVC. The current 8-bit AYUV path and 10-bit P010 path are exclusive. |
| Windows decode | [Decoder selection](../shared/src/video_windows.rs) can retry a different decoder while preserving strict direct presentation. [Direct output](../client/src/direct_output.rs) checks the real decoder texture, displayable flag, single surface, subresource, color space and presentation acceptance. P010 capability alone cannot establish HDR output. |
| Linux decode | [Vulkan session](../linux/src/video_vulkan/session.rs) needs the codec profile and usable image formats. Ordinary HEVC 4:4:4 requires three-plane support. HDR needs an HDR10 presentation path. Direct SDR additionally requires exportable decoder output, compatible DRM layout, Wayland DMA-BUF import and supported crop, rotation and range. [Direct output](../linux/src/video_vulkan/direct.rs) uses NV12 or P010. A DPB coincidence flag alone proves neither export nor presentation. |

## Technical opportunities

1. **HEVC 10-bit 4:4:4, then HDR.** HEVC range extensions allow these together. [NVENC documents 10-bit 4:4:4 input](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html). [Intel VPL](https://intel.github.io/libvpl/latest/API_ref/VPL_enums.html) defines Y410. Probe the joint profile and format on both ends. Preserve precision through capture, encoder input, bitstream, decode and display. For HDR verify PQ, primaries, range and display state. Two independent capability bits are insufficient.
2. **Linux HDR direct presentation.** P010 carries both SDR and HDR samples. Direct HDR needs explicit color interpretation on the same Wayland surface, compositor support and a compatible display. A working RGB HDR swapchain does not establish this. Windows already has a [PQ/BT.2020 color space](https://learn.microsoft.com/en-us/windows/win32/api/dxgicommon/ne-dxgicommon-dxgi_color_space_type).
3. **AV1 4:4:4** requires a different profile. [AV1 Annex A](https://aomediacodec.github.io/av1-spec/av1-spec.pdf) defines High for 8/10-bit 4:4:4. Main is insufficient. Verify both encoder and decoder support before changing UI or stream validation.
4. **H.264 extensions** depend on different profiles and generations. [NVIDIA's capability tables](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-application-note/index.html) distinguish 4:4:4 and high bit depth. Do not assume their intersection or enable them for the current 8-bit path.
5. **4:4:4 direct presentation** needs an original 4:4:4 decoder output the presentation API can consume as-is. Converting to NV12 or P010 loses chroma and violates the direct requirement. Keep disabled until proven end to end.

## Verification

`desktop_video_switch_matrix` covers all 64 stored switch combinations across four profiles at 1080p. It tests validation, effective depth and saved settings. It cannot certify hardware. For each eligible codec compare ordinary and direct sessions on the same adapter and display. Record the negotiated encoder, depth and chroma, selected decoder, first presentation, active direct status, recovery count and frame intervals. Verify rejection with an unsupported format. On Windows distinguish an MF decoder change from a presentation fallback. On Linux verify compositor acceptance. Check HDR output on an HDR display separately from stream signaling.
