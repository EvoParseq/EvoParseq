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

Enable the desired [host permissions](../host/README.md#optional-host-devices)
and restart the host. Connect and choose Settings on the floating session
bar, then choose Keyboard and mouse, Host audio or Display.
The controls remain disabled until the host grants the matching permission.
Changes apply immediately to this session. The telemetry below the controls
shows effective host state, which may differ from the requested state.

* For desktop work select **Windows absolute** (the first Windows choice). This optional mode maps the
  displayed video to the captured monitor, including nonzero origins. Clicks
  in black bars are ignored. Drags clamp to the nearest video edge.
  The host reports standard cursor identities, including resize, text, hand
  and busy shapes. Custom cursor bitmaps remain unsupported and use the local
  arrow. Visibility is reported separately from unknown shape.
* Alluno VHID relative requires
  a compatible signed bus driver. Relative motion uses window coordinates
  and stops at desktop edges. F11 and Escape stay local.
* Stereo PCM relays the host default render endpoint via WASAPI loopback.
  It includes other applications playing on that endpoint. The format is
  48 kHz, stereo, 16-bit, about 1.54 Mbps before transport overhead. Audio
  is best effort with bounded queues and no retransmission. No microphone.
* Virtual modes require AllunoVDD. Choosing Physical releases the session
  monitor. Virtual mode failure may return to physical capture.
* Connection stats shows selected-route evidence, host values and the
  client's latest decoder residence, Present call time and dropped frames.
  Missing timing samples remain N/A. These samples are asynchronous.
  Do not sum them as a glass-to-glass measurement.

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
forces LAN setup to wait for complete gathering. Signaling v4 and the required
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

Build with Rust 1.98.1 and the Windows SDK:

```powershell
cargo build --locked --release --manifest-path client/Cargo.toml
```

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

For a forced video test choose **TURN test: UDP**, **TURN test: TCP** or
**TURN test: TLS**, save, then connect to the normal host. Each test permits
only its selected relay carrier, with no silent direct or carrier fallback.
The selected authenticated ICE connection must have a local relay candidate.
UDP uses port 3478, TCP 3478 and TLS 443. Client and host must both be updated
for signaling v4. Leave the host running between tests.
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
and the dark view includes its selected-host detail card.
The main window supports native edge/corner resize cursors and caption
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
and is draggable by its left status area. Switching to another application does
not hide it. Its eye button folds it into a small clickable menu; it never disappears
completely. Click the small menu, press Ctrl+Shift+O over the video, or use the
main window's session-control action to expand it. Input controls remain gated by the
host's explicit permissions. Desired and actual host states can differ.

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
access, build the opt-in diagnostic example. It writes eight BMP screenshots
and COMPLETE.txt in the explicitly supplied output directory.

```powershell
cargo run --locked --manifest-path client/Cargo.toml --features ui-preview --example desktop_preview -- .host-tools/iced-preview
```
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

```powershell
cargo run --locked --manifest-path client/Cargo.toml --features ui-preview --example overlay_smoke -- .host-tools/iced-overlay-smoke
```
Security/latency research and the isolated Rust cost probe are documented in
[the investigation](../docs/evoparseq-security-and-latency.md). No PQ mode is enabled.
The strong classical build requires a complete `epq1:...` host public bundle.
It creates a separate `client-identity-p384.dpapi` and exposes the corresponding
full client bundle for the host allowlist. Update both executables and pair again;
see [security profile and migration](../docs/evoparseq-security-and-latency.md).
