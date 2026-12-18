# EvoParseq Iced client

This is the next EvoParseq client on `codex/experimental-windows-host`. It
connects only to the independent EvoParseq host. Pairing uses public keys only.

Run **EvoParseq.exe**, select **Add host**, and enter the host's public key
(the complete `epq1:...` pairing bundle). The list is saved locally. **My client key** and
**Copy client key** expose only this client's public key: put that key in the
host configuration's existing `peer` setting and restart the host. Knowing the
host key does not grant access without that host-side permission.

The client creates its own CurrentUser-DPAPI identity at
`%LOCALAPPDATA%\EvoParseq\client-identity-p384.dpapi` only if no identity exists.
It never replaces a key that cannot be decrypted. The public host book is
`%LOCALAPPDATA%\EvoParseq\evoparseq-hosts.json`. Do not copy a protected identity
from another machine/user. To reuse an identity already created **on this client**:

```powershell
.\EvoParseq.exe --identity .\client-identity-p384.dpapi
```

Select a saved host and **Connect**. One automatic connection policy covers LAN,
VPN and Internet: direct ICE first, Cloudflare TURN fallback when required.
Public Nostr relays carry authenticated, NIP-59 encrypted signaling, not video.
Cloudflare is configured only on the client (see below). The host needs no
Cloudflare key, credentials or allocation. No manual relay list is required.

F11 toggles fullscreen. Esc exits fullscreen or disconnects. The draggable,
translucent Iced session bar floats above the video. Settings expands the
session controls and Stats opens live diagnostics. Closing the video window
requests cancellation; its graphics surface remains alive until the shared
decoder has released its resources. The host accepts one session at a time and waits
for the next client after disconnect. Stop it with Ctrl+C.

H.264 uses the existing Media Foundation/D3D11 decoder and GPU presentation
backend. Its HEVC/profile/color-format capability code is retained for later
protocol integration. Live decoded frames are not read back to the CPU. The
current presentation path includes GPU processing and is **not** the application's
Zero copy mode. Use matching host and client builds. Earlier session formats lack the
required session channels.

## Live session controls

The paired client's **Settings** page stores defaults for the next connection:
resolution, FPS, bitrate, H.264 slice rows, input, display and audio codec.
A new client starts at 1920×1080, 60 FPS and 20 Mbps. The production host file
contains only its identity and permitted client key; it has no separate
operational media or permission settings. The pinned client is trusted to control
these devices.

The floating **Settings** panel changes only the running session. Resolution,
FPS, bitrate and slice choices apply without reconnect; changing encoder GPU
requires reconnect. **Computer details → Host GPU** lists physical GPUs learned
from that paired host (first connect once to populate it), and saves a per-host
preference. A selected GPU needs an attached capture output or a compatible
session virtual display rendered by it. No CPU readback is added for arbitrary
cross-GPU desktop transfers.

For **Physical** display, choose the GPU to which that monitor is connected;
the Computer details page states this restriction. For a virtual display the
selected physical GPU is used for both rendering and encoding. NVIDIA uses the
documented direct NVENC D3D11 backend (driver API 13.0 required), avoiding the
secondary-GPU Media Foundation activation path. AMD uses native AMF and Intel uses
Quick Sync/oneVPL; see the [host runtime requirements](../host/README.md#capture-and-hardware-encoding).
Both combinations still need validation on the actual host's installed drivers.

* **HID absolute** is the default input. Video letterboxing and capture
  origins determine coordinates; black-bar clicks are ignored and drags clamp
  to the video. Standard cursor identities include resize, text and hand.
* **HID relative** uses foreground Raw Input and the host virtual mouse for camera movement. Both input modes require the signed Rubylight HID driver.
* **Capture input** offers None, Mouse, Keyboard, or Mouse and keyboard in Settings (saved default) and the session overlay (current session). Ctrl+Shift+G releases capture; Ctrl+Shift+H completely hides/restores the overlay. Escape and F11 reach the host while keyboard capture is selected. See [session controls and limitations](../docs/native-session-controls.md).
* **Automatic** display prefers a connected physical display; confirmed
  headless startup may create one Rubylight VDD. Explicit physical/virtual choices
  are also available. Session-created displays are removed on disconnect/error.
  A VDD driver must already be installed. Global watchdog/render-adapter limits
  are documented in the [Rubylight audit](../docs/EVOPARSEQ_MEDIA_VDD_AUDIT.md).
* Audio can use **AAC-LC** (default codec, 128 kbps) or **PCM16** (about 1.54 Mbps),
  both 48 kHz stereo. Host audio itself is initially off. WASAPI loopback captures
  playback on the host's default render endpoint, including other applications;
  there is no microphone path. AAC adds an unavoidable 1024-sample coding block
  (21.33 ms), plus backend/queue/network latency. Unsupported AAC is reported
  inactive; choosing PCM is explicit.
* Host video and audio carry common QPC capture timestamps. Video scheduling uses
  the client's audio-render queue estimate, preserving GPU surfaces and the
  existing video queue. This is application A/V alignment, not a measurement of
  speaker/DAC or display scanout latency. Both audio queues are bounded.
* **Stats** uses themed cards for connection, host video, client video, audio,
  input and display. Settings contains controls only. Requested/applied/rejected
  state and missing N/A measurements remain distinct.

For controlled, bounded diagnostics (disabled by default):

```powershell
.\EvoParseq.exe --log .\client-connection.jsonl
```

`first_presentation_elapsed_ms` records local elapsed setup time when the
renderer first reports a successful presentation, sampled by the existing
50 ms lifecycle cadence. It is not a measurement of monitor scanout. The
3–4 second target requires live validation; relay/DNS/TLS availability, TURN
allocation and GPU initialization can increase setup time.

Startup reuses the Nostr probe/inbox sockets for subscriptions, signed relay-list
lookups and primary publication ACKs. At most eight authenticated early messages
are retained. Full Trickle ICE starts connectivity checks with initial candidates
and continues gathering during connection/video; a slow STUN response no longer
forces LAN setup to wait for complete gathering. Signaling v5 and the required
Trickle capability require a matching new host/client build. Older experimental
builds are intentionally incompatible.

Startup advances on the first anonymously verified relay. Cached candidates
race bootstrap probes; a 250 ms startup hedge also starts catalogue discovery
if no socket has won yet. Discovery candidates have reserved probe capacity,
so stalled known relays cannot occupy every slot. The whole startup, including
the signed inbox announcement, has one eight-second deadline; this is a failure
bound, not a promise of an image within eight seconds. Remaining pool expansion
is background work, targeting ten healthy relays.
Catalogue refresh never holds the live request receiver. Replacement handoff
retains replay protection, early replies and owned publication work.

Every host start has a fresh random instance ID. Its signed NIP-65 list carries
an application-specific `evoparseq-instance` tag alongside the standard relay
tags. The client includes that value inside its encrypted connection request.
A request for an earlier host instance is ignored before ICE or offer waiting
starts. The pinned peer key and signature remain mandatory; the public instance
ID grants no access. Explicit manual-relay mode uses an authenticated encrypted
discovery/challenge exchange instead. Both peers must be updated together.
An automatic offer still missing after 750 ms triggers one such liveness exchange
to repair stale signed instance metadata, within the original 30-second offer
budget. The normal fast path adds no handshake round trip.
The optional probe runs in the bounded publication task set, so its slow ACK
cannot hold up an offer already in flight. Standard persistent NIP-65 subscriptions
provide signed peer-list updates; an actually observed valid list is reused for
the following signals while a shared bootstrap subscription remains live.
Non-anchor-only inboxes retain explicit discovery. Newer observed empty lists revoke it. Missing/closed
subscriptions use signed-query fallback, and cached disk data alone does not
enable reuse. Non-overlapping recipient relays can reuse one publication socket
instead of opening TCP/TLS for every message; destination/age checks and exact
ACK matching remain required. Nostr TCP sockets use TCP_NODELAY. ICE/TURN policy
and deadlines are unchanged.
Diagnostics include a shortened hash of the attempt ID as `trace` to correlate
the two logs without logging public keys, ICE/TURN credentials or payloads.

Builds, compiled tests and Clippy run only in GitHub CI; do not compile locally.

CI publishes `EvoParseq-native-client-win64`. Shared Rust contains host validation,
storage decisions, presentation copy, bounds and protocol policy. Iced 0.14 owns
all application widgets and the OS clipboard adapter. The former Win32 host
manager, widget factory, dialog message loops, button painting and session badge
are removed from this client. The retained native video adapter owns its HWND
and documented MF/D3D11 resources. Live decoded surfaces stay in that backend.
See the [source and binary audit](../docs/evoparseq-session-audit.md) for scope.

## Cloudflare and TURN video tests

Before connecting, open **Settings**, then the **Network** section. Leave **Automatic (direct
preferred)** selected for normal use. To enable fallback, enable Cloudflare,
enter the TURN Key ID and its TURN key secret in **API token**, and save.
This is the TURN key secret, not an account-wide Cloudflare API token.
Temporary credential TTL is 120–86400 seconds. The optional credential cache
is memory-only; the persistent key secret is protected with CurrentUser DPAPI.
Leaving the token field blank preserves the saved secret; Forget clears it.

For a forced video test choose **TURN: UDP**, **TURN: TCP** or
**TURN: TLS**, save, then connect to the normal host. Each test permits
only its selected relay carrier, with no silent direct or carrier fallback.
The selected authenticated ICE connection must have a local relay candidate.
UDP uses port 3478, TCP 3478 and TLS 443. Client and host must both be updated
together. Leave the host running between tests.
No separate diagnostic receiver or host-side Cloudflare setup is needed.

Credentials are requested lazily only for a TURN attempt. Direct connection
never waits for the Cloudflare credential API. The API has a 20-second failure
bound and can increase TURN startup time. Secrets are not sent through Nostr
or to the host. Settings are editable before connecting, not during a session.
Real Cloudflare routes and image presentation still need live user validation;
isolated regression tests exercise authenticated UDP/TCP/TLS relay traffic.
## Light, dark and glass

Choose Light or Dark in Settings → Appearance or use the sun/moon button in the
title bar. Theme definitions, text sizes and controls live in shared Rust.
The light host view follows the full-width cards of the selected light concept,
and the dark view uses the same full-width layout.
The main window remembers its restored logical size, without saving maximized
or minimized bounds. It supports native edge/corner resize cursors and caption
double-click maximize/restore. Stream resolution, FPS and Mbps use preset
dropdowns; saved custom values remain visible. Diagnostics live in the session
Stats panel. The form reserves a separate lane for its themed scrollbar.
The saved choice lives in the public host book and contains no credentials.
There is no account login. Existing host keys, client identity and encrypted
Cloudflare configuration remain in their current files.

The borderless Iced toolbar opens a separate, narrower Iced window for session
controls or statistics. The panel follows the toolbar while dragging. The
space outside these two small windows remains available to the video. It follows
the video window from native move/size events and a coalesced native UI wakeup, hides when the video is minimized,
and is draggable by its left status area. Normal Win32 ownership keeps the toolbar/panel above their stream, while other
applications cover the stream and overlay together. Its eye button folds it into a small clickable menu; it never disappears
completely. Click the small menu, press Ctrl+Shift+O over the video, or use the
main window's session-control action to expand it. Input controls remain gated by authenticated host capability/authorization reports. Desired and actual host states can differ.

The overlay has no outer padding and disables the extended DWM backdrop on
its own windows. The native rounded region matches the painted bounds.
A documented layered-window alpha of 245/255 supplies slight whole-window
translucency, including text; it is not per-pixel glass refraction. The main window may use documented Windows 11 DWM backdrop materials. If opacity/backdrop APIs are unavailable,
the shaped UI remains usable with its ordinary fill. Platform references:
[window regions](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowrgn),
[layered opacity](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setlayeredwindowattributes).
Game camera capture beyond desktop edges remains future work; the current relative
HID mode retains the documented desktop-coordinate limitation.
The UI is inspired by the selected light and dark concepts. Backdrop effects
depend on Windows/compositor support. No private composition API is required.

The native video window has a themed non-client caption using the shared
palette, Segoe UI title size and red/yellow/green close/minimize/maximize controls.
Supported Win32 non-client APIs keep caption hit testing and resize behavior
outside the decoded client surface. Fullscreen removes the caption.
The native video window retains a dedicated Windows message pump so the shared
D3D11/MF decoder and presentation ownership stays intact. Iced adds its own UI
renderer. This change adds one native UI thread during a session and does not
claim a memory or latency improvement. It adds no decoded-frame CPU readback or
application-side decoded-frame copy for the UI.

For isolated UI screenshots with synthetic hosts and no network or profile
access, CI can build the opt-in diagnostic example. It writes eight BMP screenshots
and COMPLETE.txt in the explicitly supplied output directory.

The `desktop_preview` example is an opt-in GitHub CI diagnostic; it must not
access real profiles, credentials or the network.
The Windows GUI defaults to wgpu Direct3D 12, with Iced's software fallback.
This avoids probing unrelated GPU backends during ordinary startup. The
publicly documented WGPU_BACKEND override is respected. This is a requested
UI backend, not proof of hardware rendering. The native video path remains
D3D11/MF. The isolated preview completed with the default DX12 path, and
separately with explicit OpenGL and software-renderer overrides.
The opt-in overlay lifecycle fixture opens a blank native video window and
exercises the actual Iced toolbar and panel windows without connecting to a
host. It checks edge alignment after dragging, panel switching, theme changes
and teardown. It writes PASS.txt only after all steps succeed.

Run the `overlay_smoke` example only through the isolated GitHub CI fixture.
Security/latency research and the isolated Rust cost probe are documented in
[the investigation](../docs/evoparseq-security-and-latency.md). No PQ mode is enabled.
The strong classical build requires a complete `epq1:...` host public bundle.
It creates a separate `client-identity-p384.dpapi` and exposes the corresponding
full client bundle for the host allowlist. Update both executables and pair again;
see [security profile and migration](../docs/evoparseq-security-and-latency.md).

### Clipboard and still images

With input enabled and the stream focused, copied or cut Unicode text is shared in both directions over the authenticated session. Use Ctrl+C, Ctrl+X, Ctrl+V or Windows context menus. Returning focus to the stream can send text copied locally while away. Ctrl+V waits for the host to accept the text. Context menus use the most recently synchronized text. The limit is 32 KiB of UTF-8 per update. Images, files, rich formatting and secure desktops are unsupported. Update both endpoints together.

The host never schedules automatic still-image refinement. An unchanged original GPU surface can be reused only for an explicit decoder-recovery keyframe. Lossy encoding and 4:2:0 sampling can still soften fine coloured edges.

Version and manual updates: see [native update policy](../README.md#native-version-and-manual-updates) and [changelog](../CHANGELOG_NEXT.md). Settings uses the current light/dark theme for version, check/download actions and release notes.

## EvoHEVC live preview

Use matching Windows builds. Choose the NVIDIA adapter in the saved host’s GPU selector. In Settings choose an Intel or AMD decoder GPU (Automatic prefers a compatible adapter driving the stream window’s monitor, then the first matching adapter), then **HEVC · EvoHEVC (preview)** and save. Connect at 1280 × 720 or 1920 × 1080. Check the decoder and renderer in Stats. Selecting standard HEVC restores the normal hardware decoder policy on the next connection.

This profile uses 8-bit SDR 4:2:0 and full-picture transport. It requires NVENC P4, one reference, one slice per 32 lines, I/P pictures and fixed QPs 19/24. The network budget still controls pacing. Compressed frame sizes vary with content and the encoder does not enforce a CBR target. Use a sufficiently fast link. The preview does not accept arbitrary HEVC sources.

D3D11 compute performs CABAC, reconstruction, motion compensation, filtering and the final BT.709 conversion with scaling directly into the swap-chain backbuffer. Two GPU reconstruction buffers alternate roles. This GPU-resident mode has no application-side decoded-frame copy or pixel readback. It is separate from original-surface Zero copy mode. The CPU handles transport, access-unit metadata, compressed uploads, dispatch and DXGI presentation. Decoder submissions are not GPU completion measurements. A rejected slice invalidates prediction until an IDR. Reconnect if the screen remains black.

### Experimental CPU entropy path

Start `EvoParseq.exe --evohevc-cpu` and select the EvoHEVC preview. Stats identifies this path with **CPU CABAC**. Start normally to restore GPU CABAC. Ordinary HEVC and other codecs ignore the switch.

Rust reads the slice syntax and writes packed transform, SAO and motion data into a dynamic D3D11 input buffer. One to four CPU workers handle independent rows. The GPU resolves motion vectors, reconstructs the picture, applies filters and converts to the output format. No decoded image crosses to the CPU. Driver-managed transfers remain possible on shared-memory adapters.

With logging enabled, compare `evohevc_cpu_cabac` (elapsed microseconds, worker count, bytes written and reported UMA capability) with `evohevc_gpu_us` (sampled GPU stages). These stages can overlap across pictures. Neither counter measures scanout.

For an isolated EVH5 sample use `--evohevc-video intel-hybrid sample.evh` to verify reconstructed pictures, or `--evohevc-video intel-cpu sample.evh` to compare CPU worker counts without reconstruction. Replace `intel` with `amd` for Radeon. The CPU percentage at 60 FPS is extrapolated from process CPU time and logical processor count.

## EvoHEVC compute probe

Run `EvoParseq.exe --evohevc-probe intel` or `EvoParseq.exe --evohevc-probe amd` in a separate process. The default `all` runs each matching hardware adapter. The probe exits without opening a session and writes `%LOCALAPPDATA%\EvoParseq\evohevc.jsonl`. A successful run returns zero. Ordinary codec selections never select this experimental backend.

The baseline dispatch batch uses 64 independent synthetic Annex B access units. Seven valid vectors and one intentionally truncated input are repeated eight times. The expected error code for the truncated input is 10. For every other case the expected code is zero. All mismatch counters must be zero. Timings are GPU microseconds per synthetic batch when available. They do not measure real stream throughput, occupancy or end-to-end delay. Group dimensions are candidates for Intel Xe-LPG/Xe2 and AMD RDNA 2/3, not guaranteed hardware wave sizes.

The baseline subset is a single 32×32 intra CTU with no subdivision, no SAO or deblocking, no custom scaling, limited QP, DC and restricted first-order luma AC coefficients. The vectors include 4:2:0 and 4:4:4 at 8 and 10 bits, including PQ-tagged input. Comparison is in YCbCr code values. This does not exercise HDR display output. The default probe uses built-in fixtures.

The NVENC suite includes two 60-picture Annex B streams and nine two-picture streams generated from synthetic sources on an RTX 3060. The run60 packet fixture came from the EvoParseq host NVENC backend. Its 120 VCL NAL units matched an independent FFmpeg encode byte for byte. The other fixtures use FFmpeg hevc_nvenc (P4, ultra-low-latency, 30 Mbps CBR, two slices, 60 FPS, no B-frames). They were not recorded from a desktop. The 1920×1080 sample uses a 1920×1088 encode with an eight-line bottom conformance crop. The 2560×1440 pair has unequal slice heights (22 and 23 CTU rows). A vertical edge exercises multiple residuals and intra predictors within each IDR slice. The other samples cover independent red and blue slices, PQ-tagged 10-bit SDR-code-value test colors, 4:4:4, and changes between frames. Reference sample values were obtained from FFmpeg offline.

The restricted NVENC path accepts flat, unsplit CTUs, zero SAO and one active previous reference. It processes the CABAC contexts across each slice, reuses the reference range for fully skipped P slices, and reconstructs changing P slices using their residual or intra seed. Stage codes 31–51 indicate headers or geometry, 52–64 unsupported coding tools or termination, and 65–67 a reference or format mismatch. Codes 69, 70 and 72 reject nonuniform reference samples, including the top-left corner for filtered planar prediction. Deblocking offsets must be zero. The constant-QP boundary fixture uses an IDR at QP 18 and skipped P blocks at QP 22. Its two chroma rows spanning the slice boundary have independent reference values. The intra kernel filters sharp transitions between flat 8-bit 4:2:0 slices at QPs 16 through 24 with zero chroma offsets. It rejects unsupported active intra edges (71 or 79). Higher-QP changed P pictures must be uniform. The verifier checks every pixel against the offline reference. The run60 stream contains one IDR followed by 59 P pictures. It switches from red to blue at picture 31. The GPU tracks the Annex B offset and parameter sets per slice across dispatches. The slide60 stream shifts a vertical edge eight pixels on each of the first three P pictures, then holds it still. It exercises explicit L0 motion with a zero predictor, spatial merge indices and mixed skip flags. Codes 73–78 indicate invalid or unsupported motion syntax, reference selection, residuals or precision. Only even integer displacements are supported. Two reference slots prevent writes from overwriting samples still needed by other blocks. Unchanged blocks retain their slot without copying. Timings sum the GPU stages for the reported batch and exclude verification. Each slice uses one independent entropy group in this suite. The logged entropy group sizes apply to the earlier intra batch only. This is a separate conformance experiment. Live NVENC video still needs arbitrary CU and transform trees, nonuniform prediction and residuals, fractional motion compensation, general reference management and loop filters.

To exercise the actual host encoder, run `evoparseq-host.exe evohevc-stream sample.epq` on an NVIDIA machine. Use a new filename. On the Intel or AMD machine run `EvoParseq.exe --evohevc-probe intel sample.epq` (or replace intel with amd). A literal dash as the path uses standard output or input for a binary pipe. The host generates the run60 colors directly in NV12 planes, with no monitor capture or service installation. This diagnostic uses 60 length-prefixed Annex B access units (little-endian u32, at most 8192 bytes each). Use only this test stream. It validates the known synthetic pattern on one layout and does not display a desktop or use the session transport. A normal exit logs complete and success. The test can take minutes while preparing the shaders.

The GPU handles NAL parsing, CABAC, reconstruction and reference comparisons. Rust creates the device, submits work and logs status counters and timestamps. No decoded pixels are read back. The Windows CI test uses WARP only for deterministic offline verification. Hardware measurements require the explicit probe.

### Detailed NVENC probe

Run `EvoParseq.exe --evohevc-video amd clip.evh` on a dedicated test clip. The diagnostic file starts with ASCII EVH2 (lossless), EVH3 (quantized), EVH4 (lossless IP) or EVH5 (quantized IP) and little-endian u32 width and visible height. It holds up to 300 records with little-endian u32 byte count (128 to four times the coded luma area), little-endian u32 expected framecrc (zero-seeded Adler-32, planar YUV420p order) and the compressed Annex B access unit. The reference checksum is provided only for GPU verification. The file is not an MP4. Use only locally prepared test input.

The supported diagnostic profile is 8-bit 4:2:0 at 256×128, 512×288, 1024×576, 1280×720 or 1920×1080 with one independent slice per 32-line CTU row. EVH2 and EVH3 contain only IDR pictures. EVH2 uses NVENC P4 lossless with transquant bypass. EVH3 uses NVENC P4 ultra-low-latency constant QP (tested with QP 30 yielding slice QP 24), no per-CU QP changes, inverse transforms, deblocking and SAO. Both reconstruct residuals and spatial predictions in place. The GPU compares visible samples against the reference checksum. Stage 95 indicates a checksum mismatch. The ordinary session decoder is unchanged. GPU timings omit verification, shader setup, network and presentation. The bundled intra fixtures contain two synthetic testsrc2 frames each. The lossless and quantized IP fixtures contain five and six frames respectively. The test-only detail.fnv file holds the transform descriptors and per-block FNV-1a fingerprints of residuals and final samples, padded to 768 blocks per slice.

EVH4 and EVH5 use one initial IDR followed by P pictures with one previous L0 reference, no B pictures, no temporal MVP and no per-CU QP changes. Use NVENC P4, one reference, one slice per 32 lines, one GOP spanning the clip, AUDs and either lossless tuning or ultra-low-latency constant QP 24. Each record contains one complete Annex B access unit. Motion vectors and residuals are decoded on the GPU. The two reconstruction buffers alternate roles without copying the previous frame. Only successful P pictures contribute to verified_p and only valid GPU timings contribute to p_decode. Stage 100 means that the preceding reference failed verification. For offline validation, `--evohevc-video amd-live clip.evh` or `--evohevc-video intel-live clip.evh` runs the live kernels on EVH5 frames with a private RGBA output texture. The comparison checks the reconstructed YUV, not the physical display. `evoparseq-host.exe evohevc-live-sample sample.epq` generates a synthetic 1080p length-prefixed HEVC stream with the live NVENC configuration and a forced IDR at frame 40. EPQ does not contain reference checksums and needs independent EVH5 framing for this replay.
