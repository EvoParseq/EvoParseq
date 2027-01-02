# EvoParseq Iced client

For the portable Windows client, run `EvoParseq.exe --licenses > licenses.txt` in Windows Command Prompt from the executable’s directory to export the GPL, GPU permission and third-party notices. The ZIP also includes these files.

Use matching EvoParseq host and client builds from the same
[release](https://github.com/EvoParseq/EvoParseq/releases) or the same development commit.
Pairing uses public keys only.

With host input permission and the Rubylight virtual input driver installed on the host, up to four local XInput controllers are forwarded as Xbox One HID devices. The active stream sends buttons, sticks and triggers and receives dual-motor feedback over its encrypted control channel. Losing focus, releasing input or unplugging a pad stops forwarding. Lost input expires after 750 ms. Older hosts without the EGP1 capability receive no controller messages. Game support depends on recognition of the virtual HID profile.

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
* **Capture input** offers None, Mouse, Keyboard, or Mouse and keyboard in Settings (saved default) and the session overlay (current session). Ctrl+Shift+G toggles Absolute and Relative. Clicking after release keeps the mouse free. Ctrl+Shift+H completely hides/restores the overlay. Escape and F11 reach the host while keyboard capture is selected. See [session controls and limitations](../docs/native-session-controls.md).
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

This profile uses 8-bit SDR 4:2:0 and full-picture transport. It requires NVENC P4, one reference, one slice per 32 lines, I/P pictures and fixed QPs 19/24. Choose **Budget (Mbps)** in Settings for future sessions or in Session controls for the active stream. The network budget controls pacing up to 200 Mbps. Stats shows the adaptive pacing target, which can stay below that budget when the connection is congested. Compressed frame sizes vary with content and the encoder does not enforce a CBR target. Use a sufficiently fast link. The preview does not accept arbitrary HEVC sources.

EvoHEVC always uses CPU CABAC. Existing shortcuts with `--evohevc-cpu` still work. Two GPU reconstruction buffers alternate roles, and the final BT.709 conversion scales directly into the swap-chain backbuffer. This GPU-resident path is separate from original-surface Zero copy mode. A rejected slice invalidates prediction until an IDR.

Rust reads the slice syntax and writes packed transform, SAO and motion data into a dynamic D3D11 input buffer. The decode thread handles one partition. Up to three reusable Windows thread-pool work items handle independent rows and finish before the upload buffer is unmapped. Parameter sets and slice headers are validated on the CPU. Only reconstruction metadata and packed syntax are uploaded. The GPU resolves motion vectors, reconstructs the picture, applies filters and converts to the output format. No decoded image crosses to the CPU. Driver-managed transfers remain possible on shared-memory adapters.

With logging enabled, compare `evohevc_cpu_cabac` (elapsed microseconds, worker count, bytes written and reported UMA capability) with `evohevc_gpu_us` (sampled GPU stages). These stages can overlap across pictures. Neither counter measures scanout.

EvoHEVC requests a waitable DXGI flip chain with one queued presentation, including Automatic mode. If unavailable, it retains nonblocking Present. When the slot is busy, reconstruction continues and only the latest reference needs conversion on the next readiness signal. No separate display texture is retained. The evohevc_output_config event identifies waitable support. A sampled evohevc_deferred_display interval covers the time from reconstruction submission to the delayed conversion submission, including scheduling and binding. It does not measure scanout. All live conversions follow the reconstruction completion marker on the same D3D11 immediate context. The two existing completion slots bound reconstruction. The DXGI readiness signal gates output independently. A prior conversion can still delay subsequent GPU work. Compare timings only alongside output counts and display skips.

The live evohevc_cpu_cabac sample records the client stream window fullscreen state and output_width/output_height in pixels. The live dimensions describe the intended target even when output is deferred or skipped. Hidden targets have null dimensions. Native output means matching dimensions regardless of window mode.

Use `--evohevc-probe amd-window sample.evh` (or intel-window) for an offline replay through a separate conversion dispatch to a private 1936×1133 output matching the measured client window. This synchronous benchmark submits conversion immediately after reconstruction. It does not simulate DXGI readiness, deferral or presentation retries. Both native and window replay timers include conversion. Verification covers reconstructed YUV, not the scaled RGB pixels or DXGI presentation.

For offline storage checks run `--evohevc-probe intel-ref16` and `--evohevc-probe intel-ref32` (or amd-ref16 and amd-ref32). Append the same EVH6 path to both for per-sample YUV verification. The built-in EVH5 sample verifies checksums only. A forced 16-bit run fails if unavailable. Live sessions still negotiate storage automatically.

For a paced offline benchmark use `--evohevc-video intel-60 sample.evh` (or `amd-60`). This schedules 60 submissions per second against absolute deadlines with a private GPU output. It excludes network, presentation and verification. Use at least 125 frames for a timing window. The live path has no pacing sleep.

Use `--evohevc-video intel-stages sample.evh` or `amd-stages` for a separate diagnostic pass at 60 Hz. The `p_stage_timings` distributions include only valid, detailed P-picture samples. A single set of stage queries is reused after its submission slot completes, so only a subset of frames is measured. A null distribution means no valid sample. The display stage writes a private native-size texture. For comparisons use exactly the same EVH5 file, GPU and power mode, check the reference checksums in a separate replay, and alternate the two builds in paced mode. Detailed timestamps can perturb performance. Neither offline mode measures scanout or live latency.

For an isolated EVH5 sample use `--evohevc-video intel-hybrid sample.evh` to verify reconstructed pictures, or `--evohevc-video intel-cpu sample.evh` to compare CPU worker counts without reconstruction. Replace `intel` with `amd` for Radeon. The CPU percentage at 60 FPS is extrapolated from process CPU time and logical processor count.

GPU diagnostics split unpack into unpack_rows (slice scheduling and ordered motion-vector resolution) and unpack_blocks (CTU descriptors, edge tags and sparse coefficients). The original unpack total is their sum. Compare reconstruction_us across samples with and without a ready DXGI target. It covers the GPU batch before display conversion, including GPU scheduling. The client retries a deferred conversion without blocking after submission if no newer picture is due. When input wakes first, a pending picture gets one nonblocking slot check before a dependent picture rotates the reference, provided no additional picture is due. decoder_sample.compute_skips separates deferred and converted replacements, backlog, busy targets with a due successor and conversion errors. Each timestamp interval includes GPU scheduling delays. Prediction uses 64 lanes on both vendors. Skip and uncoded intra blocks bypass residual reads. The inverse grids pack 64, 16, 4 and 1 transform units per list entry from 4×4 through 32×32. Deblocking stacks chroma beside luma. SAO classification and application share an indirect list of active 16×16 regions. Xe unpacks sparse coefficients from both ends of each scan. Enlargement shares a 17×9 luma tile and 10×6 chroma tile per group during the existing conversion pass. CTU unpack computes neighbour availability once per intra block and stores it in the two unused alignment bits of the prediction descriptor. Reference checks use the same output layout on Intel and AMD.

The CPU log separates slot waits from parsing and packing. GPU samples distinguish resource binding, metadata reset and conditional picture clears. With diagnostics enabled, decoder_sample.process_load reports the client process CPU share across logical processors and its busiest GPU engine across adapters (Windows PDH). Missing or warming counters are null. Stats shows the same counters for the client process (including the launcher) and the host streaming process. Expand Process GPU independently on either card for the busiest engine in each category across adapters. The overall value is the maximum across engines. Each session samples once per second off the media path even with logging disabled. The host piggybacks percentages on authenticated status updates. No process identifiers or GPU instance names are sent. Unavailable counters and samples older than three seconds show N/A. GPU timing includes scheduling delays and is distinct from utilization. Live evohevc_reconstruction_window reports nearest-rank P50/P95/P99 and maximum in microseconds for every 120 P pictures before conversion. Live evohevc_gpu_us.output is false because the reconstruction batch has no swap-chain write. The separate evohevc_output_gpu_us sample covers conversion and any output-resource wait, excluding Present and scanout. It is collected only after a later reconstruction fence signals. Offline paced evohevc_p_gpu_window still includes private output conversion. Missing samples are counted separately and excluded from percentiles. At disconnect the last two reconstruction samples and the outstanding conversion sample may be unavailable. These counters never wait on unfinished GPU work. The reference_bits field describes storage width (16 with supported typed UAV loads and stores, otherwise 32), independent of the 8-bit video format. GPU timestamps include scheduling delays. For a built-in six-frame verification use `--evohevc-probe intel` or `--evohevc-probe amd`. The offline replay compares reconstructed YUV on the GPU and reads verification status only. It does not test display timing.

For offline sample-by-sample comparison, EVH6 adds a tightly packed visible YUV420p8 reference immediately after each compressed access unit. The GPU checks every reconstructed sample before color conversion. Code 96 indicates a sample mismatch even if the checksum matched. Reference uploads are confined to offline diagnostics.

EVH5 files contain the ASCII magic EVH5, little-endian u32 width and height, then up to 300 records with little-endian u32 payload length and reference checksum followed by a complete Annex B access unit. Use locally prepared test input with independent checksums. The host command `evoparseq-host.exe evohevc-live-sample sample.epq` produces length-prefixed synthetic NVENC input with a forced IDR at frame 40. EPQ requires separate reference checksums and EVH5 framing before replay.

### Optional NVIDIA RTX Video (Windows x64)

Choose a quality level in Settings on a supported RTX GPU. The primary
window uses the effect when upscaling in both dimensions. Zero copy and
EvoHEVC take precedence. Higher quality can increase GPU time.
The D3D11 video processor converts to a reusable source-size GPU texture.
NGX writes to the swap chain. No application frame readback, output copy,
new frame queue or CPU wait for inference is requested. Actual driver costs
and latency require hardware measurement. Linux has no D3D11 adapter.

The Windows CI job builds the separate adapter from this repository and
pins the complete component digest in the client. The package contains
the original license, release runtime and bridge, in that order. CI does
not publish NVIDIA files. For an authorized test place the matching
EvoParseq-RTX-<sha256>.evortx beside the executable before enabling.
Otherwise Settings looks for the pinned package under the rtx-video-1.1.0
release. Installation uses a hash-specific folder under %LOCALAPPDATA%\EvoParseq\NVIDIA. An unavailable
package leaves the setting unchanged. A runtime rejection uses normal
rendering. Do not distribute standalone NVIDIA files. Before release
verify the SDK agreement, application terms, notices and corresponding
source obligations in GPU-EXCEPTION.md.

The separate MAXINE VFX artifact reduction and streaming presets require
their own licensed runtime. They are unavailable in this NGX component.
