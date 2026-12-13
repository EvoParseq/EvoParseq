# EvoParseq GPU and Alluno VDD audit

Audit date: 2026-12-13. Applies to the independent native Rust client and host.
Code references describe application behavior; hardware timing, driver copies,
and scanout need measurements on the actual AMD/NVIDIA machine.

## Capture, encoding, decoding and presentation

| Stage | Current application path | Copies/conversion |
| --- | --- | --- |
| Desktop capture | DXGI Desktop Duplication returns a BGRA D3D11 texture | No application CPU pixel readback |
| Encoder input | D3D11 video processor reads the acquired texture and writes an allocator-owned NV12 texture, combining scaling and color conversion | One necessary GPU processing/output pass; not Zero copy |
| Hardware encoder | NVIDIA NVENC API 13.0, AMD AMF C API, Intel oneVPL with hardware/D3D11/exact-adapter filters; same capture device | Original allocator NV12 textures registered/wrapped/passed through the external GPU allocator. No additional application raw-frame copy |
| Network | Encoded H.264 sample is read into an owned compressed-byte buffer | Compressed bytes necessarily reach the CPU/network; this is not pixel readback |
| Client decoder | Compressed input goes to the Media Foundation decoder with the renderer's D3D11 device manager | Encoded-byte copying is separate from decoded pixels |
| Client output | `IMFDXGIBuffer` yields the decoder texture and array slice directly to the presentation pass | No extra application decoded-frame copy in the current H.264 path |
| Presentation | The video processor converts/scales the original decoder surface into the swap-chain output | GPU-resident processing; not the application's Zero copy mode |

The host requires a hardware encoder and has no software encoder fallback.
Vendor API/device binding or MFT enumeration/accepted D3D11 samples identify the selected
backend, not an independent hardware utilization or latency measurement. The
client distinguishes actual reported hardware decode from the weaker observation
of a D3D11 decoder-bound output surface.

### NVIDIA backend and display-transition recovery

Default host builds now select native AMF and Quick Sync for AMD and Intel as
well. Their failures do not fall back to MFT/software. The client decoder and
the necessary GPU conversion passes remain unchanged. Other vendors retain
the hardware-only MFT path. The shared sample allocator still uses Media
Foundation; this does not route AMD/Intel video encoding through an MFT.

AMF wraps the original texture with its documented DX11-native API. A stable
surface observer retains the allocator sample until the driver releases it.
Ultra-low-latency usage, no B frames, no pre-analysis, CBR, explicit IDR/SPS/PPS
and checked output timestamps bound the application configuration. Synchronous
output completion stays on the capture worker.

Quick Sync uses Intel's documented dispatcher filters and supplied D3D11
device, verifying both adapter LUID and COM device identity after session
creation. An external allocator supplies GPU-only reconstruction surfaces;
its CPU Lock operation is unsupported and it creates no staging textures.
The original capture input has 16-pixel allocation alignment with the visible
crop preserved. AsyncDepth=1, GopRefDist=1, CBR and no lookahead are checked
against effective parameters. A single reusable input descriptor and aligned
compressed buffer remain alive through synchronization/session close, including
failure paths. No extra media thread, frame queue or CPU pixel transfer is added.

Official references: [AMF API](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/v1.5.2/amf/doc/AMF_API_Reference.md),
[oneVPL session/adapter filters](https://intel.github.io/libvpl/latest/programming_guide/VPL_prg_session.html),
[external GPU allocation](https://intel.github.io/libvpl/latest/programming_guide/VPL_prg_mem.html),
[Intel D3D11 GetHDL sample](https://github.com/intel/libvpl-tools/blob/main/tools/legacy/sample_common/src/d3d11_allocator.cpp).
Pinned MIT API declarations generate Rust ABI layouts in GitHub CI; no C/C++
implementation is compiled. AMF uses the AMD driver DLL and Intel requires the
official `libvpl.dll` dispatcher/runtime in System32. Missing runtimes fail
explicitly. Mock-driver tests validate ownership/control handling; sustained
AMF/Quick Sync throughput, driver copies and end-to-end latency remain unmeasured.

The user's secondary RTX 3060 returned `E_UNEXPECTED` from the driver's MFT
activation, before format/property configuration. A similar failure with a
non-NVIDIA primary display is [documented externally](https://alax.info/blog/1830),
but that report does not prove a specific driver defect on this machine.
The host instead uses [NVIDIA's supported NVENC D3D11 API](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html).
The selected D3D11 device opens the encode session directly; the primary display
is not changed. The System32 driver DLL is loaded only for NVIDIA sessions.
API 13.0 support and required entry points are checked before resource creation.
There is no silent switch to another GPU, CPU encoder, CUDA context or SDK helper.

`mini-nvcodec = 0.2.0` supplies Rust ABI declarations; `libloading = 0.9.1`
supplies scoped DLL loading. The transitive `mini-cuda` types do not cause CUDA
initialization. No SDK/header generation or C/C++ compilation is enabled in the
application. The upstream optional header-vs-Rust ABI test is an isolated
development check, not a production dependency. All seven header-layout,
enum-literal and version checks passed locally for Windows x64. NVIDIA's installed driver is
required and is not redistributed.

NVENC uses H.264 High, P4 with ultra-low-latency tuning, CBR with a one-frame VBV,
no B-frames, no lookahead/temporal AQ/multipass, and requested slice rows. The
existing NV12 conversion pass remains necessary. Synchronous bitstream completion
runs on the existing capture worker; it adds no thread or video queue. Texture
registration is cached for the two-sample pool. The sample stays alive until
completion/unmap; only compressed bytes are copied. Bitrate reconfiguration,
IDR/header requests, output timestamps and zero-B-frame evidence are checked.
Capture and encode timing use separate intervals. No throughput/latency speedup
is claimed without measurements. Mock-driver tests use isolated WARP textures
to verify the API contract and cleanup; they do not prove NVENC hardware execution.

`DXGI_ERROR_ACCESS_LOST` invalidates Desktop Duplication after mode changes;
[Microsoft requires releasing and recreating that interface](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-acquirenextframe).
The host now rebuilds capture/encoding on the same display and selected GPU,
retaining its owned VDD. Output discovery has bounded retries, and at most three
rebuilds are allowed without producing video. Encoder errors are not retried as
topology transitions and retain their HRESULT. Replacement resources advance
the video generation and request an IDR, including successful rollback after a
rejected mode. Resolution/FPS requests still report requested versus applied
state; unsupported modes cannot be advertised as applied.

The normal H.264 client does not enable AI enhancement. Shared decoder code also
contains optional Intel VSR output copying and synthetic offline readback; those
paths must not be confused with the live EvoParseq H.264 path. Live readback is
not enabled by this change. HEVC original-surface presentation remains a separate
future codec integration; GPU conversion cannot be renamed Zero copy.

### Adapter choice

The previous host always used DXGI adapter zero. Adapter enumeration and the
existing stable GPU identity/matching policy are now shared Rust. The paired host
advertises its GPU list inside authenticated/encrypted signaling. The client
stores a host-specific preference; its own local GPU list is never substituted.
The GPU choice takes effect on the next connection, with encoder resources opened
on the media thread. Actual selected LUID is returned in session telemetry.

Desktop Duplication requires the D3D device to belong to the adapter owning the
captured output. Therefore arbitrary AMD-display to NVIDIA-encoder routing cannot
honestly promise zero additional transfers. The current implementation rejects a
missing/mismatched output instead of adding CPU readback or silently selecting a
different GPU. A virtual display rendered by the chosen physical GPU is the
preferred same-adapter option. Actual VDD output exposure must be validated on the
installed driver; setting a preferred render adapter alone is not proof.

References:

- [Desktop Duplication](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api)
- [DuplicateOutput device ownership](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput)
- [D3D11 Media Foundation device sharing](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation)
- [VideoProcessorBlt output operation](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11videocontext-videoprocessorblt)

## Alluno API inventory and integration boundaries

Pinned source: `dc256235047e30b685ce652f52edc06ff7fb8ebe` from
[alluno-vdd](https://github.com/alluno-io/alluno-vdd). The dependency is the Rust
`alluno-vdd` crate, not the C API wrapper. No new C/C++ application helper is used.
The external Windows driver is a separate installed component.

The README's protocol version claim is not a substitute for inspecting the pinned
wire ABI: its Rust version constants are 1.0.1 build 4, while the crate is 1.2.0.
`is_compatible` checks driver major equality and minimum minor. Do not silently
assume a v2 driver is compatible or update this pin without contract tests.

| API/capability | Use and limits |
| --- | --- |
| `new` / `get_version` / `is_compatible` | Open the installed device and verify its supported ABI before monitor creation. Opening/closing the handle does not itself remove monitors. |
| `add_display` / `add_display_ex` | Create one SDR session display with its own GUID. Up to 16 is a driver capacity, not a reason to create unused monitors. Rational refresh is available in the extended API, but the current video model uses integer FPS. |
| `remove_display` | The session's owned GUID is removed through RAII on normal close, cancellation, capture failure, and source destruction. Never use global removal to clean a session. A removal failure is logged, not reported as success. |
| `list_displays` | Check whether other VDD monitors already exist before changing global render selection. This is not an atomic interprocess reservation; the driver offers no exclusive ownership lease. |
| `set_render_adapter` | Uses the selected physical GPU LUID before creating a session monitor. This is global; reject conflicting existing VDD use. No supported getter exists to restore an arbitrary previous setting. |
| `update_mode` / `update_mode_ex` | Used for live session video changes. The pinned driver actually performs departure/recreation/arrival with the same GUID/connector. Stop duplication first and reacquire it afterwards; do not promise an uninterrupted swapchain. Restore the previous mode on rejection where possible. |
| `resolve_gdi_device_name` | Resolve the specific created target for capture. Do not pick an unrelated monitor based on its product name. |
| `get_watchdog` / `ping` | Inspect watchdog availability and keep the active owned monitor alive. A disabled watchdog is reported as unavailable crash cleanup. The pinned watchdog is global and expires by disconnecting all monitors. Do not change its timeout underneath another application. |
| `set_watchdog` | Supported, but deliberately not automatically modified: no per-session timeout or ownership scope exists. Graceful disconnect uses GUID removal; process crashes depend on driver watchdog configuration. |
| `remove_all` | Not used: it would also remove another application's displays. |
| `set_hdr` / metadata / advanced color | Not enabled for the current 8-bit SDR H.264 stream. A driver HDR/FP16 capability does not establish an HDR capture, encode, decode and presentation chain. |
| `set_custom_edid` | Available, but unnecessary for the implemented SDR mode negotiation. Do not import arbitrary EDIDs or silently alter physical displays. |
| Primary/topology/window relocation helpers | Not called automatically: these change the user's wider desktop and other applications. |

Automatic display choice queries active Windows display paths. A connected
physical output wins; an actually headless topology may create the session VDD.
Topology query failure and unknown output technology are not proof of no monitor.
Explicit physical/virtual choices remain available in the client's Settings.

## Session control and timing contract

Signaling schema 5 carries the initial client stream request and authenticated
host GPU inventory. Capability minor 1.7 requires features 7 (live video settings)
and 8 (timestamped PCM/AAC). Unknown optional capability TLVs remain skippable.
Matching current host/client builds are required.

Pointer/key snapshots stay 42 bytes. Their audio byte uses bit 0 for enabled and
bit 1 for AAC-LC (clear for PCM16). Input mode 1 is retired; 0/2/3 are off, Alluno
relative and Windows absolute. A separate 24-byte `ECF1` message carries width,
height, FPS, bitrate cap and slice rows as five big-endian u32 values. Pending
requests are idempotent and repeated until acknowledged by host telemetry.
The host retains ACK history when the client's bitrate cap changes.

Video headers carry the original capture QPC timestamp through the MFT output.
Local sender expiration uses a separate queue timestamp; cross-machine media
timestamps are never subtracted from the sender's relative pacing clock.
Audio headers use their generation field for codec ID (0 PCM16, 1 raw AAC-LC);
up to 16 fragments and 8192 encoded bytes are accepted within a 60 ms assembly
window. PCM packets remain at most 480 bytes. New frames supersede incomplete
audio; video reference recovery policy is not applied to audio.

The native client maps host audio sample timestamps to its local WASAPI render
queue. Video carries an optional local deadline through the existing compressed
queue; only its existing worker waits, with normal cancellation/input wakeups.
Future scheduled frames are not mistaken for overdue decoder backlog. No
additional decoded texture buffer, decoded-frame copy or network-loop wait is
introduced. The shared legacy path leaves deadlines unset.

Compact telemetry keys keep even worst-case reports below the minimum negotiated
544-byte payload. Known mandatory fields remain required, optional unknown report
fields are ignored, and missing optional samples remain unknown.

## Required live validation

- Test both AMD and NVIDIA selection, including driver/reboot LUID changes.
- Test a physical output on each GPU and VDD creation rendered by each GPU.
- Test disconnect, close, cancellation during initialization, rejected modes,
  topology changes, and host restart. Only the session's created monitor may go.
- Check the installed driver's watchdog configuration and process-crash behavior
  separately from normal RAII cleanup. No current API guarantees per-session crash
  cleanup while another application keeps the global watchdog alive.
- Measure capture/encode, decoder residence, presentation-call duration, frame
  drops and actual first-image time. These CPU observations are not GPU completion
  timestamps or end-to-end glass-to-glass latency.
