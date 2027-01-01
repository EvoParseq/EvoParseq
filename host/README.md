# EvoParseq Windows host

The Windows host is the capture/encoding endpoint for the independent
[EvoParseq client](../client/README.md). Use matching host and client builds from
the same [release](https://github.com/EvoParseq/EvoParseq/releases) or the same development commit.
The host tray manages pairing and service controls without an account login.
The paired client controls media, input, audio and display settings.

## Install, update and remove

Download **EvoParseqHost-win64.msi** from a successful matching GitHub CI host
artifact. Double-click it and approve the Windows administrator prompt. It
installs the LocalSystem service (automatic before sign-in), the ordinary-user
tray and a Start Menu shortcut. The existing UDP firewall exception is scoped
to the installed host executable. No Cloudflare credentials belong on the host.
Open **EvoParseq Host** from Start to pair the client using the tray.

- Program files: `%ProgramFiles%\EvoParseqHost`.
- Private keys, authorization/configuration and logs: `%ProgramData%\EvoParseqHost`,
  with the same SYSTEM/Administrators protection as before. Ordinary users use
  the authenticated tray controller rather than opening private files.
- **Update:** run the newer MSI directly; do not uninstall first. Existing keys,
  client authorization, controller owner, connect preference, service startup
  preference and existing logs are retained. The service is stopped while its
  files are replaced, so an active session disconnects. MSI rollback restores
  the previous installation if the update fails.
- **Repair:** run the same MSI again and select Repair.
- **Remove:** Windows Settings → Apps → Installed apps → **EvoParseq Host** →
  Uninstall. Final removal deletes the service, owned UDP exception, installed
  files, Start Menu shortcut, and **all host keys, settings and logs**. A later
  clean install needs pairing again. Unrelated firewall rules/drivers are not
  removed. During a major upgrade, the old package's removal never purges data.

The MSI also adopts an existing manual service at the same protected path,
without requiring a manual uninstall or copying its DPAPI files. Unexpected
writable/reparse directories or a conflicting service/firewall rule are rejected
rather than trusted. Native driver installation remains separate.

Unattended administrator deployment uses standard Windows Installer commands:

```powershell
msiexec.exe /i .\EvoParseqHost-win64.msi /qn /norestart
msiexec.exe /x .\EvoParseqHost-win64.msi /qn /norestart
```

MSI authoring uses the documented Windows Installer Automation API and the
Windows cabinet tool in GitHub CI only; no external installer runtime is bundled. The application and custom installer actions remain Rust. CI tests
exercise real first-install rollback, manual migration, repair, upgrade,
failed-upgrade rollback and final removal on disposable Windows runners.
The package uses documented [MSI tables](https://learn.microsoft.com/en-us/windows/win32/msi/database-tables),
[Automation](https://learn.microsoft.com/en-us/windows/win32/msi/installer-object)
and [transactional major upgrades](https://learn.microsoft.com/en-us/windows/win32/msi/removeexistingproducts-action).
Upgrade removal is scheduled after InstallExecute and before InstallFinalize;
keep component GUIDs and key paths stable when updating the same resources.

## Pair and run

Create a protected host identity once:

```powershell
.\evoparseq-host.exe init .\host-identity-p384.dpapi
```

Add the printed complete `epq1:...` public pairing bundle to the client's
**Add host** dialog. Copy that client's own public pairing key to the host
configuration. Exchange public keys through a trusted channel.

`host-settings.json` contains authorization only:

```json
{
  "identity": "host-identity-p384.dpapi",
  "peer": "<complete permitted client epq1:... public pairing key>"
}
```

Start from the directory containing the configuration and identity:

```powershell
.\evoparseq-host.exe serve .\host-settings.json
```

The host accepts one authorized session at a time and waits for the next
connection after disconnect, rejection or session failure. It closes the
session's media/transport resources before accepting another client. Stop with
Ctrl+C. Restart after changing the identity or permitted client key. Initial
startup errors are reported to the caller; an idle signaling-inbox failure
has a bounded reopen delay.

Each endpoint creates its own CurrentUser-DPAPI identity. Never copy protected
identity files between machines/users. A file that cannot be decrypted is not
automatically replaced. Knowing a public host key alone grants no access.

Old host operational fields (`video`, `route`, `permissions`, `slice_rows`,
manual relays) are rejected by `serve`. The client's Settings page supplies
connection defaults; its overlay changes the running session. The explicitly
permitted client is trusted to control the host's supported session devices.

## Connectivity

Automatic public Nostr discovery needs no hand-maintained relay list. Signed
NIP-65 peer lists locate the recipient's inbox; encrypted NIP-59 messages carry
signaling. Relays do not automatically synchronize events. Redundant public
bootstrap relays provide discovery, without an uptime guarantee. Ten healthy
inbox relays is a maintenance target, not a requirement to delay startup until
ten are available. Discovery and pool expansion run independently of live media.

Initial candidates start ICE checks while gathering continues. One connection
policy covers LAN, VPN and Internet: direct first, then client Cloudflare TURN
UDP/TCP/TLS when policy and supported failure evidence permit a retry.
Authentication/protocol errors do not silently trigger transport fallback.
An established session is not silently moved to another route.

The host uses full ICE with host/server-reflexive candidates and can reach the
client's TURN allocation. **No Cloudflare key, credentials or allocation are
required on the host.** Configure fallback or explicit carrier tests in the
[client's Network settings](../client/README.md#cloudflare-and-turn-video-tests).
A carrier test permits only its selected relay transport and still presents video.

Confirmed route labels require selected ICE-pair evidence after DTLS
authentication; missing evidence remains unknown. An empty candidate set does
not establish a typed reachability failure. Public relay availability, DNS/TLS,
TURN allocation and hardware initialization can increase setup time. The
first-image target is 3–4 seconds, not a universal deadline guarantee.

Fresh host-instance IDs and endpoint replay checks reject retained connection
requests from earlier host starts before allocating ICE or waiting for answers.
Signaling expiry and bounded queues remain enforced even if a public relay
retains events longer than requested. See the [session audit](../docs/evoparseq-session-audit.md)
for transport bounds and remaining limitations.

## Capture and hardware encoding

Run the portable `serve` command in an interactive Windows desktop session. Windows service hosting is
also available as described below. The portable host installs no driver or service and ordinary streaming
does not require administrator rights.

DXGI Desktop Duplication captures an attached output of the selected physical
GPU. D3D11 video processing converts/scales BGRA to studio-range NV12 using a
bounded texture pool. Hardware backends use documented APIs:

| GPU | H.264 backend | Runtime |
| --- | --- | --- |
| NVIDIA | Direct NVENC D3D11 | Driver supporting NVENC API 13.0 |
| AMD | AMF native D3D11 surface submission | AMD driver `amfrt64.dll` |
| Intel | Quick Sync/oneVPL D3D11 surface submission | Official `libvpl.dll` and compatible Intel hardware runtime |

Vendor runtime DLLs are loaded through the existing restricted System32 path.
AMD/Intel failures do not silently fall back to Media Foundation or software.
The existing hardware-only MFT backend remains for other supported vendors;
software encoding fallback is disabled. AAC audio still uses Media Foundation.
No C/C++ implementation/helper is added: the application and ABI bindings are
Rust, using vendor driver runtimes and their documented APIs.

For **Physical** display, select the GPU to which the monitor is attached.
For **Virtual**, the selected physical GPU renders and encodes the session VDD.
Changing the per-host GPU preference requires reconnecting. The host reports
physical GPU identities to the authorized client. Arbitrary cross-adapter
pixel transfers are not implemented.

These are GPU-resident processing paths, including color conversion and
necessary output writes; they are not the application's Zero copy mode.
No live decoded-frame CPU readback is introduced. Actual backend/driver support
must be validated on the target hardware; successful initialization alone does
not measure sustained throughput or end-to-end latency.

## Live controls, audio and input

Saved client defaults apply at connection setup. Supported resolution, FPS,
bitrate and H.264 slice changes apply during streaming. Resolution/FPS changes
rebuild capture/encoding on the owning media thread; bitrate-only changes use
the active backend's documented control. Generation-tagged encoded frames keep
their original configuration across the bounded handoff. Rejected changes
attempt to restore the prior capture; failed restoration ends the session.
Requested, pending, applied and rejected states remain distinct.

H.264 is the current host codec. Low-delay operation avoids B-frames/lookahead.
The client can request slice rows; zero asks for encoder defaults. Unsupported
slice control may use defaults and reports the effective value. Packetization
can align existing coded slices, but full access units are currently submitted:
partial-frame encode/decode and HEVC streaming are future work.

Audio is optional **AAC-LC** (128 kbps) or **PCM16**, 48 kHz stereo. WASAPI
loopback captures the default render endpoint, including other applications;
there is no microphone path. AAC's 1024-sample block spans 21.33 ms before
additional backend/queue/network costs. Audio queues are bounded, without
retransmission. Common capture timestamps support application A/V scheduling;
they do not measure display scanout or speaker/DAC latency.

**HID absolute** is the default desktop input, with capture-origin and
letterboxing-aware coordinates and cursor shapes. Focus loss and the input
timeout release held keys/buttons. Failed devices are released and may reopen
on fresh snapshots after a bounded retry delay. Short best-effort taps are not
guaranteed delivery. HID relative uses foreground camera input. See [session controls](../docs/native-session-controls.md).

## Xbox controllers

With the bundled 8.1.6 input package, the interactive SYSTEM worker tries one session-scoped Xbox 360 XInput device per connected controller (up to four). The same authenticated snapshots and two motor bytes serve Windows and Linux. A missing driver interface, failed plug or submission switches that slot to the existing Xbox One VHF profile. Disconnect or expired input releases the device. Host logs identify each backend. Windows assigns the final player index.

For a hardware check, use a Windows or Linux client, connect two controllers, verify independent sticks, triggers and rumble in an XInput game, disconnect one and reconnect. Verify release after loss of focus, stream end and a new connection. Repeat with the old HID package for VHF compatibility.

## Automatic signed driver setup

Install, upgrade and Repair check Rubylight HID (keyboard, mouse and controllers) and virtual display (Windows 11 23H2 or later). Setup installs missing devices and updates older EvoParseq drivers. Equal or newer versions stay in place. The former display package identified as 10.0.28000.2526 predates 8.1.6. Windows ranks compatible packages. An unreadable version blocks replacement. Devices owned by other installers are checked for compatibility and left under their original management.

For silent deployments, run `evoparseq-host.exe installer driver-status` after setup and any required restart. Exit code 0 confirms both devices are started and current. A nonzero code means readiness could not be confirmed. MSI success alone confirms host installation only.

Windows may request administrator or publisher approval. No certificates are imported. If policy blocks a driver or silent setup cannot obtain approval, the host remains installed. Run interactive Repair and check Device Manager before relying on remote input or virtual displays. The host worker runs as SYSTEM in the interactive session. The input driver restricts control to privileged processes. Windows manages the shared driver store. Uninstall removes only the private device instances created for EvoParseq.

Automatic mode prefers an available physical target compatible with the selected encoder. It tries a session virtual display if there is no such target or repeated capture timeouts prevent the first desktop frame for two seconds. EvoHEVC requires an NVIDIA adapter. Selecting Physical explicitly disables this fallback. Each session virtual display receives the selected render adapter, resolution and refresh rate. Its owner sends a heartbeat and removes it on disconnect. See [capture trade-offs](../docs/EVOPARSEQ_MEDIA_VDD_AUDIT.md).

## Security and protocol

EvoParseq defines its own versioned framing, length-delimited capability TLVs,
media channels, bounds, ACK/recovery and pacing. Unknown mandatory capabilities
fail closed; unknown optional ones can be ignored. H.264 is the only advertised
video codec. Standard ICE/STUN/TURN/DTLS provide connectivity and security; this
is not Parsec, Phaze, lowlat/BUD, RTP or SCTP wire compatibility.

Paired P-384 signing identities and DTLS certificate/key pinning authenticate
both endpoints. The profile requires AES-256-GCM/SHA-384 and Extended Master
Secret, with an additional authenticated P-384/AES-256-GCM signaling envelope
inside NIP-59. This is classical cryptography, not post-quantum security.
Relays still observe IP addresses, recipient tags and traffic timing; signaling
does not claim forward secrecy. See the [security profile](../docs/evoparseq-security-and-latency.md)
and [third-party notices](THIRD_PARTY_NOTICES.md).

## Diagnostics and verification

Use the CI artifact `EvoParseq-experimental-host-win64`. Builds, compiled tests,
Clippy and coverage run only in GitHub CI. The shared core is tested both with
host backends and in the receiver-only configuration; CLI tests remain in
`host/tests`. No local compilation is part of this branch's workflow.

Opt-in setup/backend diagnostics (stderr):

```powershell
.\evoparseq-host.exe serve .\host-settings.json --diagnostics
```

For latency comparisons, run without verbose diagnostics. Logs redact secret
keys, credentials and signaling payloads; avoid sharing private configuration
or identity files. Client logs can be enabled with `EvoParseq.exe --log` and
compared by timestamp and stage. Stats show measured values and
N/A for missing telemetry, separately from requested settings.

An isolated local recording command captures 1–600 submitted frames through
the selected default hardware backend and refuses to overwrite an existing file:

```powershell
.\evoparseq-host.exe capture .\diagnostic.h264 120
```

It records desktop contents deliberately; use only appropriate test material.
`receive` is a separate video-only CLI recording diagnostic, not the GUI and
not a production host configuration interface. Run without arguments for its
usage. It requires its own receiver identity/settings; ordinary users should
use the GUI for full video/audio/input and TURN tests.

## Windows service and tray

The CI host bundle contains `evoparseq-host.exe` and `evoparseq-host-tray.exe`.
Keep both together. Start the tray as your ordinary Windows user and choose
**Install service**; Windows requests administrator approval for installation.
Alternatively, from an elevated terminal belonging to the controlling user:

```powershell
.\evoparseq-host.exe install
```

Installation copies both binaries into the protected Program Files directory,
registers the LocalSystem service, and enables automatic startup before sign-in.
`install-manual` registers a demand-start service instead. The tray's **Settings → Start with
Windows** option changes the actual service startup type. Installation and removal
require administrator rights; normal tray control does not.

The installer creates **EvoParseq Host - installed UDP**, an inbound UDP allow
rule scoped to the protected installed host executable. It accepts any remote
address on Domain, Private and Public profiles; dynamic ICE ports therefore work
without a manually maintained VPN/NAT source list. Peer authentication and the
permitted-client-key policy still apply. The installer does not alter global
firewall policy, other programs' rules or outbound policy. Explicit block rules,
Group Policy and upstream firewalls can still prevent direct connectivity; TURN
remains the fallback. If Windows refuses the rule, installation reports a failure
and rolls back a newly created rule/service. Uninstall removes only its owned
rule; manually created test rules are not removed automatically.

This uses the documented Windows [INetFwRules API](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nn-netfw-inetfwrules).
Tests construct detached native rule objects and use an isolated rule collection;
they never register exceptions in the CI runner's real firewall.


The tray's pairing window shows the service's public host key and accepts the
permitted client public keys, one per line (up to six). Only one authenticated client session can be active; additional permitted clients observe busy status. The service uses a **new identity**, protected by
LocalSystem's CurrentUser DPAPI in the restricted `%ProgramData%\EvoParseqHost`
directory. Add this new public host key to the client. Portable user identities
are neither copied nor overwritten. Private keys never pass through the tray.
The installation owner, administrators and SYSTEM alone can control the local,
remote-client-rejecting named pipe; both pipe endpoints verify the other process.

Connect, Disconnect and Reconnect control Nostr/session availability. Disconnect
ends the current session gracefully, including virtual-display cleanup, while
leaving the service running. A service restart or reboot resumes automatic
connection. The tray distinguishes Nostr connection state from an active media
session; an unavailable status channel displays unknown status. Closing the
standalone tray does not stop the service.

The service broker stays in Session 0. A separate LocalSystem media worker runs
in the active **console** session, including before sign-in. Capture and input
threads use the current input desktop through documented Windows APIs and recover
from desktop switches. Capture checks the input-desktop identity without rebinding
while old GPU resources are alive, then recreates capture through the existing
bounded recovery path. A capture INVALID_CALL is recoverable only with positive
desktop-switch evidence; unrelated encoder errors remain errors. No extra media
queue, frame copy or CPU readback is introduced. This follows the documented
[desktop-duplication lifecycle](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-acquirenextframe)
and [thread desktop binding](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddesktop).
The ordinary-user tray appears after the installation
owner signs in. Other console users cannot manage the service through that tray.
There is no general RDP-session selection in this version.

During an authenticated media session the capture thread requests
`ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED` before creating its
virtual display. Its previous execution state is restored after capture and
session-owned VDD cleanup, including initialization failure. Idle signaling does
not keep displays awake. This is a documented Windows power request, not a
power-plan/lock-screen change or simulated user input; manual sleep and screen
savers remain under Windows policy. A physically powered-off DP monitor is not
required for the virtual-display path.

Client diagnostics include `capture_health`: `Preparing` means capture/encoder
initialization is incomplete, `WaitingDesktop` means duplication is ready but
has not returned a frame, and `Captured` means DXGI returned at least one frame
in this capture generation. `timeouts` counts DXGI frame-wait timeouts and resets
when capture is reopened. Missing telemetry remains unknown; these states do not
prove an encoder output or successful client presentation. The existing encode
and client presentation measurements provide that evidence separately.

Secure-desktop capture requires LocalSystem according to the documented DXGI
contract. CI validates isolated platform and lifecycle behavior; actual sign-in,
lock-screen, UAC, driver and GPU transitions require live hardware validation.
No Windows security policy or desktop ACL is weakened. Sending the secure
attention sequence (Ctrl+Alt+Del) is **not implemented**; a machine requiring it
before password entry needs another supported way to invoke it.

To remove the service, run `evoparseq-host.exe uninstall` elevated. Pairing data
and installed files remain for deliberate retention; no recursive data deletion
is performed. To replace the installed binary bundle, uninstall and install the
new CI bundle. The existing protected service identity remains stable.

### Signing in during an active stream

Desktop Duplication can be invalidated while Winlogon hands over to the user
DWM desktop. Capture recreation retries desktop-scoped access-denied and
unsupported-mode errors, plus disconnected/transient DXGI output states, for a
bounded recovery window (50 attempts, 100 ms between attempts). Initial output
creation keeps its existing 20-attempt budget. The authenticated media session
and session-owned VDD remain alive during capture recreation; capture bounds are
cleared until the replacement output is ready. Encoder activation failures are
not reclassified as desktop permission/mode failures. Persistent failure still
ends the session with the original error. Live Winlogon/GPU validation is required.

HID absolute mode wakes the virtual mouse when the capture bounds become available. Host virtual-desktop coordinates are mapped to the device's 15-bit absolute axes. HID relative uses signed deltas and never warps the pointer on the host.

### Cursor and failed-route observations

Host cursor visibility and standard cursor shape are reported separately. HID
absolute desktop mode renders a local pointer even when a headless host reports
its cursor hidden; known resize/text shapes still follow the host. HID/relative
mode continues to honor explicit hiding. Unknown/custom shapes are not reported
as recognized system shapes.

Opt-in failed ICE diagnostics report the actual candidate-pair state and validated
STUN response count, with local and remote address families only. The pinned
ICE getter does not measure its advertised request-send counter, so that value is
explicitly N/A, not a reported zero. At most 32 pairs are logged, and snapshot
collection has a 100 ms diagnostic-only budget. Disabled logging skips collection.
These observations do not prove an active route or identify a firewall by themselves.
The direct ICE deadline and TURN fallback policy remain unchanged.


### Service diagnostic file (opt-in)

Logging defaults to off. In tray **Settings**, toggle **Save service and connection logs**.
The controller saves the choice across restarts. The media worker checks it on
its next status report (normally one second), and the service on its next wake.
Neither requires a reconnect. Elevated PowerShell also supports
`evoparseq-host.exe diagnostics on` and `diagnostics off`. The media worker writes `%ProgramData%\EvoParseqHost\host-connection.jsonl`. Read it from an elevated
PowerShell with `Get-Content "$env:ProgramData\EvoParseqHost\host-connection.jsonl" -Tail 100`.
Existing logs and pairing
are retained. The protected service profile ACL remains unchanged.

This reuses the bounded asynchronous client diagnostic sink (128 pending events,
5 MiB rotation) and controlled metadata whitelist. Upstream transport logs, secrets
and media content are excluded. New logs omit IPs, ports, cursor coordinates,
device names and session identifiers. Older logs may contain these values.
The selected ICE pair describes the authenticated transport. A host pair alone
cannot distinguish LAN from VPN. A mapping observation or a scheduled check
is not evidence that a predicted port was selected. Stats combines the local
selection with the host's authenticated selection flag.
A diagnostic setup failure does not prevent the host session.

Windows 11 client windows request compositor-managed rounded corners, without a
binary custom window region or a second painted outer outline. The OS controls
the corner radius and may override rounding by policy (for example maximized
windows). Older systems retain explicit region clipping, which cannot provide
compositor antialiasing. Live desktop validation is required for visual edges.

With diagnostics enabled, a separate
`host-service.jsonl` in the same protected directory records worker replacement
conditions (console validity, session/policy changes and measured exit code).
It does not change session eligibility or restart timing. Media and client logs
record controlled DTLS error categories and available Windows HRESULT values;
arbitrary underlying error text remains excluded from these files.

Owned VDD creation and live changes now advertise the requested driver mode,
select its enumerated Windows timing, test/apply it only on that output, and wait
for current-mode readback before reopening capture. Changes are temporary; no
physical-output mode, primary monitor or persistent topology is changed. The
existing rollback path restores the prior request after rejection. Driver and
Winlogon mode changes still require live validation.

Audio stats include received codec-payload bitrate (kb/s), excluding transport
headers. A/V alignment (queue) is a signed video scheduling offset relative to
the observed audio-render queue, with one-second expiry. It is an application
queue estimate, not measured display scanout or speaker/DAC latency. Unavailable
clocks/data remain N/A. No extra media timer or decoded-frame copy is added.

Collapsed session controls have a centred default anchor, a drag handle and a
separate expand button; dragging remains relative to the same centred anchor.


## Default real-time recovery (EvoParseq wire v2)

The host and client must be updated together. The authenticated capability exchange
and media header now require major version 2. Bounded reassembly, deadline-aware
recovery, adaptive P/Q parity and congestion adaptation are always part of the
media path. There are no additional GUI or configuration switches.

The receiver retains at most sixteen compressed access units, with an aggregate
8 MiB encoded-capacity ceiling. Fragment metadata and at most eight cached parity
groups per unit have separate fixed bounds. Out-of-order completion can require
one temporary compressed-unit reorder buffer (at most 4 MiB), as in the previous
single-unit assembler. No decoded-frame copy or CPU readback is introduced.
Complete frames leave immediately in decoding dependency order. Slots do not
allocate decoded surfaces or impose a fixed playout delay. An entirely unobserved
reference gets a short 10–50 ms gap grace rather than waiting the full WAN budget.
A lost reference
or expired dependency requires a keyframe; arbitrary reference frames are never
skipped. A new stream generation flushes previous-generation dependencies.

Known same-host capture age consumes the frame budget before transmission;
missing source-clock observations retain the bounded queue-entry fallback.
Each video packet carries the sender's remaining lifetime in the existing 10 ms
header field. A receiver can shorten, but never extend, an already observed
frame deadline. Transit time is not inferred from unrelated machine clocks.
Selective feedback includes at most eight observed holes, after reordering grace;
these can request packets beyond the ACK bitmap. Sender repair history retains
at most sixteen units and 8 MiB of compressed capacity, plus the active unit. Expired
or no-longer-useful repairs are omitted. An inline four-datagram repair outbox
shares pacing with fresh video and audio; protection never increases the wire cap.

The adaptive parity mode uses small GF(256) P/Q groups of up to ten data packets.
One row repairs one erasure, two rows repair any two erasures. Lengths are coded
alongside the payload. This is EvoParseq's packet format, not a claim of RFC 5510
wire compatibility. Clean feedback steps protection back down; it is not an
operator toggle. ACK-derived delivery rate, in-flight accounting, pacing delay,
Karn-safe RTT samples and a bounded audio-wire reservation refine the existing
controller. Missing feedback/history remains unknown rather than measured loss.

Application media deadlines reach the existing one-slot DTLS outgoing queue and
are checked before encryption/transport handoff. Handshake, alerts and existing
ICE/STUN/TURN timing are unchanged. Once a datagram is handed to the underlying
carrier/OS, it cannot be recalled. In particular TURN/TCP/TLS writes are not
cancelled mid-frame: stream framing, record ordering and connection integrity
must be preserved. This does not claim to eliminate TCP head-of-line blocking.
Audio keeps its source timestamps, codec and existing two-slot channel; expired
blocks are omitted and no new media thread or decoded-frame queue is created.

Validation is GitHub-CI-only. Deterministic fixtures cover all one/two-packet
P/Q erasures, variable lengths, malformed symbols, inter-frame reordering,
dependency expiry, generation reset, memory bounds, selective retransmission,
wire-budget sharing and encrypted transport backpressure. These establish
behavior and bounds, not a measured live WAN/GPU performance improvement.

Version and manual updates: the ordinary-user tray menu and Settings window display the product version, running service version and update status. Download opens the tested MSI on GitHub; installation is manual and preserves persistent state during upgrades. See [native update policy](../README.md#native-version-and-manual-updates) and [changelog](../CHANGELOG_NEXT.md).

The compact tray menu contains Settings, the product version, connection status, Connect/Disconnect/Reconnect and service installation. Pairing keys, startup preference and update/changelog actions live in Settings. Install is enabled only when the Windows service manager confirms the service is absent; stopped or unqueryable services do not enable installation. Settings stays accessible when the service is offline, with pairing controls disabled until the authenticated local controller is available.

### Virtual display color mode

For each session-owned display, the host requests Windows HDR only for an HDR stream. SDR, including 10-bit SDR, turns HDR off on that target. The host checks the DXGI output color space before starting capture. Physical display settings are left unchanged. The signed Rubylight 8.1.6 driver always advertises HDR capability in its EDID, so Windows can still show the HDR switch when SDR is active.
