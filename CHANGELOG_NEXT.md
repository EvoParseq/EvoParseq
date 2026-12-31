EvoParseq 1.0.0-pre-alpha.4

Fourth public pre-alpha of the native Windows host and desktop clients

What changed since v1.0.0-pre-alpha.3

You can now spread a remote desktop across up to three virtual displays, share a session without handing over control and choose how the host handles still images. This preview also adds new video and network options for Windows and Linux.

Displays and controls

• Add or remove virtual displays from the session overlay. Each display opens in its own client window. You can drag windows between displays and switch between desktop and game controls.
• Turn on Spectator mode in the Windows host settings to block remote keyboard, mouse and controller input. The client shows when the host has disabled input.
• The Windows host supports native XInput for compatible games. Updated Rubylight drivers handle virtual displays and remote input.

Video and presentation

• Enable Fix FPS in the overlay to use the selected maximum FPS as a fixed target. On supported capture paths the host repeats the last image when the desktop is still. Leave it off to avoid sending unnecessary frames.
• Require Zero copy to present original decoder surfaces without an application-side decoded-frame copy or a separate conversion pass. This option is off by default. If the selected configuration cannot use it, the client explains why and stops the stream.
• Video settings now check combinations of HDR, 10-bit color, 4:4:4 and Zero copy against the selected video path. Support depends on the codec, hardware, driver and display.
• Linux can submit the next ready picture for Vulkan decoding while the previous picture is being presented. The Windows host also handles gaps in desktop capture more gracefully.

Connections and diagnostics

• Packet repair and pacing adapt to short bursts of loss. On supported systems you can reduce background Wi-Fi scans during a session.
• Direct + Tailcat tries a direct connection first and uses Tailcat as the alternative to Cloudflare TURN. DERP and unidentified Tailcat paths are limited to 10 Mbps.
• Export diagnostic logs from Settings on both desktop clients and the Windows host. Host export requests administrator approval without changing access to the protected log folder.

Installing and updating

1. Keep the host and client on matching versions. If you use pre-alpha.3, check for updates in Settings or download the packages below.
2. Run the Windows x64 host MSI over the existing installation to preserve keys, pairing, settings and logs. Uninstalling first deletes host data. The installer now checks the Rubylight display and input drivers automatically and installs missing drivers or updates older versions. Windows may require approval.
3. On Windows, close the client before replacing its files. Extract the client ZIP and run EvoParseq.exe, or download the portable EXE.
4. On Linux, install the Flatpak on a Wayland desktop with PipeWire, a Secret portal and Vulkan Video support for your codec. For gamepad access, use Flatpak 1.15.6 or newer.

This release uses GPLv3 with an additional permission for GPU drivers. Earlier releases keep their original license terms.

This is a testing release. Keep a second way to access the host while evaluating drivers, HDR and unattended sign-in. The previous stable release remains available.

What’s next

• Further reduce presentation delays on Linux while keeping motion smooth.
• Continue testing Wi-Fi and unstable connections to reduce short interruptions during play.

EvoParseq 1.0.0-pre-alpha.3

Third public pre-alpha of the native Windows host and desktop clients

What changed since v1.0.0-pre-alpha.2

This preview brings the native client to Linux and improves streaming on both desktop platforms. It also makes pairing easier and lets you know when a new release is available.

Linux client

• Connect to a Windows host from a Wayland desktop using the new x86_64 Flatpak. The Linux client shares the Windows interface, settings and session controls. Video decoding uses Vulkan Video and requires driver support for the selected codec.
• Wayland presentation and decode scheduling now work together to reduce uneven motion. Relative mode hides the pointer during camera control. In Absolute mode, the local pointer can use the host cursor image, and moving into a black bar no longer sends invalid coordinates.
• The client supports SDL gamepads, including vibration on compatible devices. Controller activity helps keep the display awake during play.

Streaming and recovery

• The host spaces video packets more evenly and adapts error correction to changing network conditions. Both clients can request missing packets again when there is time for them to arrive. Relay maintenance runs separately from media delivery.
• The desktop clients reduce unnecessary waits before decoding and adjust audio and video timing. Windows also improves AV1 startup, UDP reception and audio recovery after a capture or playback device becomes unavailable.

Pairing and updates

• Open My identity on the client or Settings on the host to show a public key as a QR code. Scan it to prepare an email on your phone. Replace qr-test@example.com with the intended recipient before sending. Copy still gives you the full key.
• The desktop clients and Windows host notify you at startup when a newer release is available. You choose when to download and install it.

Installing and updating

1. Keep the host and client on matching versions. If you use pre-alpha.2, check for updates in Settings or download the packages below.
2. Run the Windows x64 host MSI over the existing installation to preserve keys, pairing, settings and logs. Uninstalling first deletes host data. Select the optional display and input drivers you need. Windows may require driver approval.
3. On Windows, close the client before replacing its files. Extract the client ZIP and run EvoParseq.exe, or download the portable EXE.
4. On Linux, install the Flatpak on a Wayland desktop with PipeWire, a Secret portal and Vulkan Video support. For gamepad access, use Flatpak 1.15.6 or newer.

This release uses GPLv3 with an additional permission for GPU drivers. Earlier releases keep their original license terms.

This is a testing release. Keep a second way to access the host while evaluating drivers, HDR and unattended sign-in. The previous stable release remains available.

What’s next

• Multiple virtual displays. Use more than one virtual monitor in a remote session.
• Zero copy. Present original decoder surfaces directly on supported systems, without an extra application-side frame copy or separate conversion pass.
• Wi-Fi and unstable networks. Reduce stalls during bursts of packet loss and changing latency while keeping input responsive.

EvoParseq 1.0.0-pre-alpha.2

Second public pre-alpha of the native Windows client and host

What changed since v1.0.0-pre-alpha.1

This preview focuses on playing games over a remote connection. It adds controller support, improves video recovery on uneven links and fixes a virtual display refresh-rate issue that could slow down fullscreen games on NVIDIA hosts.

Connectivity and recovery

• Paired devices coordinate direct connection attempts through Nostr and can reuse information from recent successful checks. Automatic mode still prefers a working direct path and keeps optional TURN fallback available.
• Video delivery now adjusts packet pacing, error correction and retransmissions to changing network conditions. Repeated recovery requests can use smaller keyframes on the EvoHEVC path. Relay refresh work runs separately from media delivery to reduce interruptions.

Video and displays

• NVIDIA virtual displays now start with the requested refresh rate as their preferred mode. This helps prevent fullscreen games from switching back to a higher refresh rate than the stream requested.
• Automatic display selection can switch to a virtual display when no compatible physical output is available or capture repeatedly times out before the first frame. Explicit Physical mode stays on the physical display.
• EvoHEVC improves GPU reconstruction and frame presentation on Intel systems. The bandwidth setting also controls the EvoHEVC transport budget. This experimental decoder still requires an NVIDIA host and HEVC 8-bit SDR 4:2:0 at 720p or 1080p.

Interaction and diagnostics

• Connect an XInput controller to the client to play through the Rubylight virtual input driver on the host. Supported games can send vibration feedback to the controller.
• Press Ctrl+Shift+G to switch between Absolute desktop control and Relative camera control. After you release the mouse with the shortcut, clicking the desktop keeps it free. Press the shortcut again to return to Relative mode.
• A theme-aware animated logo shows connection progress. The Stats overlay reports client and host process CPU and GPU usage, with an expandable breakdown by GPU engine where available.

Installing and updating

1. If you already use pre-alpha.1, open Settings on both machines to check for updates. Downloads and installation remain manual. Keep the client and host on matching versions.
2. Run the Windows x64 host MSI over the existing installation to preserve keys, pairing, settings and logs. Uninstalling first deletes host data. Select the optional display and input drivers you need. Windows may require driver approval.
3. Close the client before replacing its files. Extract the client ZIP and run EvoParseq.exe, or download the separate portable EXE.
4. For a new installation, exchange public keys through Add host on the client and Settings in the host tray.

This is a testing release. Keep a second way to access the host while evaluating drivers, HDR and unattended sign-in. The previous stable release remains available.

EvoParseq 1.0.0-pre-alpha.1

First public pre-alpha of the native Windows client and host

What changed since v0.9.9-dev.5

The previous preview focused on compatibility with existing streaming systems. This release pairs a new Windows x64 client with an EvoParseq host and a dedicated protocol. Both ends are now developed together. Existing Parsec and Phaze hosts cannot accept these connections. The earlier Linux and Android TV packages remain separate and are not part of this release.

Pairing and unattended access

• Exchange public keys instead of signing in to an account. The host can authorize up to six clients and accepts one active session at a time.
• The MSI installs a Windows service that can start before sign-in. Manage pairing, service startup, connection state and diagnostics from the tray. Test unattended access on your hardware before relying on it.
• The host list distinguishes online, busy, offline and unknown states. Presence is exchanged privately over Nostr. An online status indicates recent signaling activity and does not guarantee a working media route.

Connectivity and recovery

• Automatic mode tries direct IPv4 and IPv6 connections across LAN, VPN and Internet. Paired endpoints can coordinate a bounded set of ICE checks when STUN measurements reveal a predictable port sequence.
• Optional Cloudflare TURN fallback prepares UDP during slower direct checks. Direct connections retain priority. TCP and TLS remain available for restricted networks. Cloudflare credentials are configured on the client.
• PCP and NAT-PMP can request temporary inbound UDP mappings on compatible routers. Both switches default to off. Mapping on the host requires permission from its local controller as well as a client request.
• The transport combines bounded frame reassembly, adaptive error correction, retransmission deadlines and congestion feedback to limit stalls and outdated video on lossy links.

Video, audio and displays

• Select the host encoder and client decoder GPU independently. Hardware encoding uses NVIDIA NVENC, AMD AMF or Intel Quick Sync. H.264, HEVC and AV1 availability depends on the selected hardware and drivers.
• Supported paths can use 10-bit SDR, HDR and 4:4:4 chroma. The overlay distinguishes bit depth from HDR state and reports the decoder and subframe transport in use. Subframe delivery depends on encoder support. Decoding still consumes complete pictures.
• EvoHEVC is an experimental alternative for selected Intel and AMD systems without usable native HEVC decoding. It uses CPU entropy decoding and GPU reconstruction. It currently requires an NVIDIA host and HEVC 8-bit SDR 4:2:0 at 720p or 1080p. Performance varies with GPU and content.
• Physical capture requires an encoder on the GPU driving the monitor. The optional Rubylight virtual display supports headless use and live resolution and refresh-rate changes. Host audio supports AAC-LC and stereo PCM.

Interaction and diagnostics

• Save session defaults, adjust live controls from the draggable overlay and inspect route, video, audio and recovery statistics. Changing the host GPU requires reconnecting.
• The optional Rubylight input driver enables remote keyboard and mouse control with absolute desktop and relative camera modes. Use Ctrl+Shift+G to release captured input and Ctrl+Shift+H to hide or restore the overlay. Unicode text clipboard sharing works in both directions.
• Client and host diagnostic logging can be turned off. Connection logs distinguish attempted routes from the authenticated route selected for the session.

Installing and updating

1. Install the Windows x64 host MSI on the computer to control. Choose the optional display and input components you need. Windows may require driver approval.
2. Extract the client ZIP on the other computer and run EvoParseq.exe. The separate EXE is also available for portable use. Exchange the public keys through Add host and the host tray Settings.
3. Users of next.38 must download this first pre-alpha manually. Close the client before replacing its files. Run the new host MSI over the current installation to preserve keys, pairing, settings and logs. Uninstalling first deletes host data.
4. The client and host tray check GitHub at startup. Open Settings to review and download a newer release. Updates are installed manually. Keep both machines on matching builds.

This is a testing release. Keep a second way to access the host while evaluating drivers, HDR and unattended sign-in. The previous stable release remains available.

EvoParseq Next — 1.0.0-next.38

• Add a separate compute test for detailed NVENC lossless intra clips. Live decoder selection is unchanged.

EvoParseq Next — 1.0.0-next.37

• Test continuous NVENC HEVC decoding and integer motion in the isolated GPU probe. The host can generate a test stream using its own NVENC backend. Keep the current picture on the GPU between frames and prevent concurrent probes from overwriting one log. Live decoder selection is unchanged.

EvoParseq Next — 1.0.0-next.36

• Exercise the EvoHEVC compute probe with NVIDIA-encoded, two-slice IDR/P sequences. Normal live HEVC decoding is unchanged.

EvoParseq Next — 1.0.0-next.35

• Add the isolated EvoHEVC compute probe for Intel and AMD with synthetic intra pictures. Live decoder selection is unchanged.

EvoParseq Next — 1.0.0-next.34

• Switch the session virtual monitor back to Windows SDR for both 8-bit and 10-bit SDR streams and confirm the output color space before capture.

EvoParseq Next — 1.0.0-next.33

• Add direct GPU conversion to NVIDIA encoder surfaces for HDR and HEVC 4:4:4 when video processor formats are unavailable.
• Log NVENC HEVC input support and early slice readback capability independently of split transport.

EvoParseq Next — 1.0.0-next.32

• Verify live virtual display modes, retry Windows mode changes and recreate only the session display when necessary.
• Show confirmed host HDR and bit depth separately and restore the active controls after a rejected change.

EvoParseq Next — 1.0.0-next.31

• Select signed Rubylight display and HID drivers independently during Windows setup. Keyboard and mouse require the HID component.
• Route virtual display modes, GPU selection and hardware cursors through the session-owned driver. Keep desktop video on DXGI.

EvoParseq Next — 1.0.0-next.30

• Check desktop frame release before encoder submission. Recover once from a DXGI frame ownership error without disconnecting the session.

EvoParseq Next — 1.0.0-next.29

• Request Windows Advanced Color on the active virtual display even when HDR capability flags are initially empty. Retry failed requests up to 30 times total and verify PQ output.
• Keep the driver-provided EDID and the same virtual display throughout HDR activation.

EvoParseq Next — 1.0.0-next.28

• Verify display state and retry HDR negotiation once on the session's virtual display when Windows reports missing support.
• Check HDR descriptors, repair missing virtual color primaries on known displays and report driver, Windows and capture status.

EvoParseq Next — 1.0.0-next.27

• Request error-resilient AMD AV1 tiles without carrying frame-end entropy updates into subsequent pictures.
• Request a full-picture key on the first major Intel AV1 split decode failure. Keep the split retry for minor errors.

EvoParseq Next — 1.0.0-next.26

• Prevent small capture wakeup delays from accumulating and report cumulative decoder work for interval measurements.
• Accept fresh AV1 recovery requests after feedback covers the last key tile and retain RTT-based protection for in-flight responses.
• Check AMD AV1 key headers before sending and wait for random access on each AV1 stream generation.
• Present validated pairs of AV1 tile groups to Intel oneVPL as one group while preserving early tile delivery.

EvoParseq Next — 1.0.0-next.25

• Report DTLS operation and typed transport failures. Retry transient host UDP sends once within their deadline.
• Wake pending presentation on display readiness during audio sync and limit video scheduling delay.
• Coalesce repeated keyframe requests and bitrate reductions during short bursts of missing acknowledgements.

EvoParseq Next — 1.0.0-next.24

• Write 10-bit SDR directly into the encoder's P010 planes when the GPU video processor declines BGRA conversion.

EvoParseq Next — 1.0.0-next.23

• Enable Windows HDR on the session's virtual display when requested.
• Check additional GPU video processor profiles for direct P010 conversion.

EvoParseq Next — 1.0.0-next.22

• Request 10-bit SDR video independently of HDR for AV1 and HEVC.
• Probe Intel AV1 tile groups and reduced encoder options for partial output.
• Retry missing virtual outputs and report capture and HDR startup stages.

EvoParseq Next — 1.0.0-next.21

• Supply coded AV1 dimensions before Media Foundation output negotiation and try compatible output types.
• Probe Intel AV1 slice, block and timed partial output before choosing full pictures.

EvoParseq Next — 1.0.0-next.20

• Select the local decoder GPU in Stream settings independently of the remote encoder.
• Let Quick Sync choose inter pictures in display-order H.264 and use the EvoParseq icon on the host settings window.

EvoParseq Next — 1.0.0-next.19

• Retain Intel Quick Sync buffer settings during bitrate changes. Reinitialize the encoder when oneVPL requires a new allocation.
• Try Windows Graphics Capture on the same standard SDR desktop monitor if desktop duplication reports access denied.

EvoParseq Next — 1.0.0-next.18

• Keep the Windows AV1 decoder alive across compressed queue overflow and resume with a fresh key picture.
• Distinguish Intel decode submission, synchronization and audio scheduling waits in client diagnostics.

EvoParseq Next — 1.0.0-next.17

• Report AMD output timeouts with codec and chunk index. Recover a stalled AV1 encoder within the active session, with at most two restarts.

EvoParseq Next — 1.0.0-next.16

• Skip AV1 output marked as damaged by Intel oneVPL and request a clean reference immediately.
• Refresh the initial AMD AV1 tile stream once on a regular input frame without recapturing the desktop.

EvoParseq Next — 1.0.0-next.15

• Send AMD AV1 tiles from the first key picture. Check OBU order and tile group ranges before decoding on all GPUs.
• Request a new split key picture after a framing error. Keep full output after repeated failures without periodic encoder replacements.
• Share additional verified Nostr reply relays inside the encrypted connection request. Update both endpoints together.

EvoParseq Next — 1.0.0-next.14

• Retry AV1 split delivery at intervals of 5, 10 and 20 seconds. Keep full pictures if all three probes fail.
• Keep the working AMD or Intel encoder until a new split key picture passes framing checks.

EvoParseq Next — 1.0.0-next.13

• Recognize aligned AMD AV1 tile buffers at startup and handle nonzero trailing data.
• Report the first unrecognized tile boundary without logging compressed media.

EvoParseq Next — 1.0.0-next.12

• Handle variable padding on the final AMD AV1 tile while preserving early tile delivery.
• Report the expected and discarded byte counts in host diagnostics.

EvoParseq Next — 1.0.0-next.11

• Retry missed Nostr offers and refresh signed inboxes after delivery failures.
• Pause writes to rate-limited relays while keeping their subscriptions active.
• Handle AMD AV1 tile padding and request full-frame recovery in the same session.
• Update both the client and host for AV1 recovery feedback.

EvoParseq Next — 1.0.0-next.10

• Normalize AMD AV1 tile-group sizes at the encoder buffer boundary before sending.
• Log startup tile framing without media content. Keep full-frame recovery for invalid output.

EvoParseq Next — 1.0.0-next.9

• Request AMD AV1 alignment for 1920 × 1080 in both tile and full-frame modes.
• Check the initial AV1 tile stream and retry full-frame encoding if it is malformed.
• Hide the two padding rows when the decoder reports a 1920 × 1082 picture for a 1080p stream.

EvoParseq Next — 1.0.0-next.8

• Retry AMD AV1 with reduced optional settings and prefer tile output when available.
• Request Intel partial bitstreams and split NVIDIA transport at reported slice or tile offsets.
• Distinguish split transport from early encoder output in Stats. Update both endpoints together.
• Show host codec, HDR and full chroma errors in the client.

EvoParseq Next — 1.0.0-next.7

• Select H.264, HEVC or AV1 before connecting. Update both endpoints together.
• AMD and Intel clients use AMF and oneVPL. Media Foundation with D3D11 output is primary on NVIDIA and an automatic fallback on AMD and Intel. Connection stats shows the active decoder.
• HDR requires compatible displays and hardware. HEVC 4:4:4 requires compatible encoder and decoder profiles. Stats show actual tile or slice delivery separately from full-frame decoding.
• Host Settings links to the display driver releases.

EvoParseq Next — 1.0.0-next.6

• Connection stats show the authenticated ICE pair, address family and method, including peer-reported port prediction.
• Opt-in diagnostics include mapping observations, ICE checks and encoder and decoder performance. New logs omit endpoint addresses and cursor coordinates. Older files may still contain these fields.
• Clicking back into the stream after Ctrl+Shift+G recaptures the absolute mouse even while the game cursor report is delayed.
• Relative desktop input can reach both edges. Only the part of the cursor outside the window is clipped.

EvoParseq Next — 1.0.0-next.5

• Camera capture resumes on click after release. Visible relative cursors stay inside the stream. Escape no longer disconnects a windowed session.
• Host GPU selection displays adapter names and keeps device identities internally.
• Direct ICE can check a small set of predicted addresses after consistent socket mapping observations. Additional STUN destinations are Google and Twilio.
• Video rate control averages repair bytes and rechecks queue persistence between bitrate updates.

EvoParseq Next — 1.0.0-next.4

Relative desktop pointer alignment

• Visible native desktop cursors use exact viewport-mapped coordinates while the selected relative mode retains cumulative raw camera counters.
• Hidden game cursors continue to use raw relative motion; delayed host positions do not continuously warp the local cursor.
• Captured camera pointers stay inside the stream client area, outside caption and resize hit zones, with DPI-aware bounds. Local overlays remain reachable above letterboxing.
• Native absolute/relative pointer routes retain the same host input seat, held controls and failure backoff; raw counters are rebased on camera entry.
• Queued button and input-mode edges retain their own pointer position while continuous motion remains coalesced to the newest position within the existing queue bound.
• Automatic return from camera mode waits for held mouse buttons to release before sending absolute coordinates.

EvoParseq Next — 1.0.0-next.3

Mouse input

• Send cursor composition changes immediately instead of waiting for the periodic status report.
• Anchor the relative pointer only at mode or visibility transitions, avoiding rewinds to delayed host coordinates.
• Preserve held-button input and retry pending alignment after release, focus restoration or first-frame readiness.

Streaming stability

• Discard application-limited throughput history before applying a capacity ceiling to a later busy frame.
• Exclude the idle gap preceding a measured batch while retaining queue, loss and missing-feedback backoff.

EvoParseq Next — 1.0.0-next.2

Version & updates

• Taller, full-width release notes with the scrollbar at the right edge.
• Update actions follow the Settings layout and existing light/dark styling.
• Removed the separate channel badge and simplified the unpublished-release message.
• Compact host tray menu; pairing, startup and update controls are grouped in Settings.
• Service installation is enabled only when Windows confirms the service is absent.

EvoParseq Next — 1.0.0-next.1

Independent native Windows client and host

• Native H.264 hardware encoding, GPU-resident decoding and presentation.
• Private Nostr discovery, direct ICE connectivity and Cloudflare TURN fallback.
• Client-controlled video, audio, input, virtual displays and GPU selection.
• Windows host service, pairing tray and reconnectable sessions.
• Themed client, session overlay, Unicode clipboard and diagnostics.

Recent fixes

• Preserve valid DXGI pointer metadata across unchanged desktop frames.
• Give input-capture selectors enough width in Settings and the overlay.
• Reject inconsistent ACK timing and record sends before DTLS completion.
• Evaluate fresh send pressure across the complete feedback window.

Updates

The Next channel uses next-v… GitHub releases with the native-product marker.
Downloads and installation are manual. Host MSI upgrades preserve pairing, settings and logs.
The native stable channel can replace Next without offering legacy protocol packages.
