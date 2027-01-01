<p align="center">
  <img src="assets/evoparseq-wordmark.svg" width="360" alt="EvoParseq">
</p>

# EvoParseq

Stream a Windows desktop or game to a **Windows** or **[Linux](linux/README.md)** client.
Pair the two machines with public keys. No account is required.

**[Download v1.0.0-pre-alpha.4](https://github.com/EvoParseq/EvoParseq/releases/tag/v1.0.0-pre-alpha.4)** · [Quick start](#quick-start) · [Hardware requirements](#hardware-and-display-requirements)

| Branch | What to use it for |
| --- | --- |
| [main](https://github.com/EvoParseq/EvoParseq/tree/main) | Public preview. The [release tag](https://github.com/EvoParseq/EvoParseq/tree/v1.0.0-pre-alpha.4) identifies the exact source shipped with the downloads. |
| [dev](https://github.com/EvoParseq/EvoParseq/tree/dev) | Ongoing development and new pull requests. Choose matching client and host builds from the same commit when testing. |

**Available on `dev` after pre-alpha.4** — optional variable refresh rate (VRR)
on Windows and Linux, a Windows controller focus fix for the fullscreen toolbar,
and offline EvoHEVC and NVENC diagnostics. VRR defaults to off. A fixed-refresh
display may show tearing when VRR is enabled.

## License

EvoParseq's original code in this revision is licensed under the
[GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`).
The copyright holders of that code grant the
[additional permission for GPU drivers](GPU-EXCEPTION.md) under section 7.
The permission is separate from the standard GPL text and applies only
where the contributors have authorized it.

Earlier MIT releases keep their original terms. The original MIT notice,
third-party terms and attributions are in [THIRD-PARTY.txt](THIRD-PARTY.txt).
Vendored code, external libraries, imported material and bundled drivers
retain their respective licenses. See the [distribution checklist](docs/LICENSING.md)
for source access, license choices and release requirements.

## What works today

- **Direct connectivity first**, with one connection flow for LAN, VPN and
  Internet. Client-side Cloudflare TURN provides UDP, TCP and TLS fallback;
  the GUI also offers explicit carrier tests with video.
- **Automatic Nostr signaling discovery**, using public relays, signed NIP-65
  relay lists and encrypted NIP-59 messages. Relays carry signaling, not media.
  They do not automatically synchronize their stored events with each other.
- **H.264, HEVC and AV1** use native NVENC, AMF and Quick Sync encoders on supported GPUs. D3D11 converts capture surfaces to the encoder format on the GPU.
- **Windows decoding** uses AMF, Intel oneVPL or D3D11-aware Media Foundation.
  Stats identifies the active decoder. The optional EvoHEVC preview uses CPU
  entropy decoding and GPU reconstruction on Intel or AMD with a compatible NVIDIA host.
- **Linux decoding** uses Vulkan Video on Wayland. Check the [Linux requirements](linux/README.md#requirements)
  for driver, compositor, audio and desktop portal support.
- **Zero copy** optionally presents original decoder surfaces without a separate
  application conversion pass or decoded-frame copy. An unsupported request stops
  the stream. The default renderer can perform GPU conversion and scaling.
- **Client-controlled sessions**: saved defaults for resolution, FPS, bitrate,
  H.264 slices, audio, input and display. Live session controls apply supported
  changes immediately; changing the encoding GPU requires reconnecting.
- **AAC-LC or PCM stereo audio**, WASAPI loopback capture, bounded audio queues
  and application A/V scheduling using common capture timestamps.
- **Input and displays** support absolute desktop control, relative camera movement,
  game controllers and up to three virtual displays in separate windows.
  The host can enable Spectator mode to block remote keyboard, mouse and controller input.
  Enable **Fix FPS** in the session overlay to request a steady target cadence.
  Rubylight virtual displays are scoped to a session. Automatic prefers an available physical display on a compatible encoder GPU.
  If none is available or desktop capture repeatedly times out for two seconds before the first frame, Automatic tries a session-owned virtual display. EvoHEVC requires NVIDIA on the host. Explicit Physical mode never creates a virtual display.
- **Private host presence**: authenticated Online/Busy/Offline states with a
  bounded lease and Unknown when liveness cannot be established. See
  [presence and lifecycle](docs/HOST_PRESENCE_AND_SERVICE.md).
- **Persistent host process**: after disconnect, the host waits for another
  authorized connection. The optional Windows service starts before sign-in; a separate user tray manages pairing and Nostr connectivity. See [service setup](host/README.md#windows-service-and-tray).

These features are under active development. Hardware/driver support and
network conditions affect results. A 3–4 second first-image time is the setup
latency target, not a guarantee for every network. Stats distinguish requested
settings, confirmed applied state and unavailable measurements.

## Quick start

Download the host and one client from the [same release](https://github.com/EvoParseq/EvoParseq/releases/tag/v1.0.0-pre-alpha.4).
Use the accompanying `SHA256SUMS.txt` to verify your files.

| Machine | Package | First step |
| --- | --- | --- |
| Windows host | [Host MSI](https://github.com/EvoParseq/EvoParseq/releases/download/v1.0.0-pre-alpha.4/EvoParseq-Host-v1.0.0-pre-alpha.4-win64.msi) | Install the service, then open **EvoParseq Host** from Start. |
| Windows client | [Client ZIP](https://github.com/EvoParseq/EvoParseq/releases/download/v1.0.0-pre-alpha.4/EvoParseq-Client-v1.0.0-pre-alpha.4-win64.zip) | Extract the entire ZIP and run `EvoParseq.exe`. |
| Linux client | [Flatpak](https://github.com/EvoParseq/EvoParseq/releases/download/v1.0.0-pre-alpha.4/EvoParseq-Linux-v1.0.0-pre-alpha.4-x86_64.flatpak) | Install the bundle on a Wayland desktop and launch EvoParseq. |

On Linux, run these commands from the download directory.

```sh
flatpak install --user ./EvoParseq-Linux-v1.0.0-pre-alpha.4-x86_64.flatpak
flatpak run io.github.vampywiz17.EvoParseq
```

1. Open the host tray **Settings** and copy the host public key.
2. Select **Add host** on the client and paste that key.
3. Authorize the client's public key in the host settings, then select **Connect** on the client.

Exchange public keys over a trusted channel. Keep private identities on their original machines.
For upgrades, run the newer MSI directly. Uninstalling first deletes host data,
including pairing keys. See the [host installation guide](host/README.md#install-update-and-remove).

### Development builds

Use [GitHub Actions](https://github.com/EvoParseq/EvoParseq/actions) artifacts from a successful PR run.
Look for `EvoParseq-native-client-win64`, `EvoParseq-experimental-host-win64`
and `EvoParseq-Linux-Flatpak`. Compiled tests, Clippy and builds run in GitHub CI.

### Optional Windows console setup

For manual console testing:

1. On the host, create its protected identity:

   ```powershell
   .\evoparseq-host.exe init .\host-identity-p384.dpapi
   ```

   Keep the printed complete `epq1:...` public pairing key.

2. On the client, open `EvoParseq.exe`. Its own identity is created locally.
   Add the host's public key with **Add host**, then copy **Your client public
   key** for the host's allowlist.

3. On the host, create `host-settings.json` containing only authorization:

   ```json
   {
     "identity": "host-identity-p384.dpapi",
     "peer": "<complete client epq1:... public pairing key>"
   }
   ```

   The paired client controls media/device settings. Its Settings page supplies
   defaults for each connection; the host file has no resolution, FPS, bitrate,
   route or device-permission configuration.

4. Start the host from the directory containing these files, then select
   **Connect** in the client:

   ```powershell
   .\evoparseq-host.exe serve .\host-settings.json
   ```

Exchange public keys through a trusted channel. Each machine/user must create
its **own** identity. Never copy a `.dpapi` identity file between machines or
users. The host accepts only the configured client key; knowing a host's
public key alone grants no access. Restart the host after changing its key
configuration. Stop the host with Ctrl+C.

For direct tests, no Cloudflare credentials or manual relay list are needed.
For fallback, configure the Cloudflare TURN key ID and key secret in the
client's **Settings → Network**. The host needs no Cloudflare credentials.
See the [TURN test instructions](client/README.md#cloudflare-and-turn-video-tests).

## Hardware and display requirements

Use an interactive Windows desktop with a supported GPU and current vendor
driver. NVIDIA requires the supported NVENC driver API; Intel requires the
official oneVPL dispatcher runtime (`libvpl.dll`). The host reports unsupported
or failed hardware initialization rather than silently using software.
The Windows host MSI automatically checks Rubylight HID and virtual display drivers. It installs missing drivers and updates older EvoParseq versions subject to Windows approval.

For physical capture, select the GPU to which the monitor is attached. For a
virtual display, select the physical GPU used to render and encode it. Arbitrary
cross-GPU desktop transfers are not implemented. Session-created virtual
displays are cleaned up on disconnect/error; unrelated displays are preserved.
See the [media/VDD audit](docs/EVOPARSEQ_MEDIA_VDD_AUDIT.md) for API limits.

## Direct connections and router permissions

In **Settings → Network**, Automatic keeps IPv4 and IPv6 ICE checks running
alongside discovery. A paired peer may advertise a consistent port step measured
on a single socket across three STUN destinations. Two capable endpoints use
their existing UDP sockets for one ordered round with at most three predicted
ports and two checks per tentative pair within the first 1.2 seconds of ICE.
Inconsistent observations do not trigger prediction. Direct connectivity is
not guaranteed. TURN-only modes bypass these extensions.

When Automatic and TURN fallback are enabled, a direct check taking longer
than 120 ms can overlap with credential acquisition and a separate TURN/UDP
allocation. This can contact Cloudflare even if direct ICE eventually succeeds.
The relay never enters the direct checklist. Only initial unreachability permits
a new authenticated connection attempt using the prepared allocation. A direct
success releases the unused allocation. Existing TCP and TLS retries stay serial.

**Allow temporary UDP port mapping** is off by default. Enabling it requests
an inbound UDP mapping on the client's router for one ICE socket. The host can
make the same request only if its local controller also enables it in the tray
Settings window. Changes apply on the next connection. Use matching builds.
The service checks the local permission for every authenticated direct request.
This feature does not modify Windows Firewall or install permanent forwarding rules.

On Windows the optional request goes to a private IPv4 default gateway via PCP,
with NAT-PMP attempted only after an explicit unsupported-version response.
The requested lease is 120 seconds. The router controls the actual lifetime.
The app renews the lease while using the base socket and requests deletion
on close. If cleanup is lost the mapping can remain until router expiry.
A private upstream mapping, a disabled router service or carrier NAT may
prevent a usable result. Initial signaling and ordinary ICE do not wait for it.

Diagnostic logs separate interface counts, STUN observations, scheduled rounds,
router replies and the authenticated selected pair. A reported router candidate
is peer-supplied information. Only a selected candidate is shown in Stats.
A stable port observation alone says nothing about inbound filtering.

## Protocol and security

EvoParseq uses its own framing, capability negotiation and media/control
channels. Low-latency transport research informs the design; this is not a
Parsec, Phaze or lowlat/BUD wire-compatible implementation. Standard ICE, STUN,
TURN and DTLS libraries provide connectivity and transport security. A browser,
RTP/SCTP engine or central EvoParseq signaling server is not required.

The current classical security profile uses paired P-384 identities,
AES-256-GCM/SHA-384 DTLS, certificate/key pinning and an additional authenticated
P-384/AES-256-GCM signaling envelope inside Nostr's NIP-59 wrapping. Private
identities and saved client credentials on Windows use CurrentUser DPAPI.
Bounds, expiry and replay protection are enforced at the endpoints. This is
not a post-quantum profile or a claim of independent security certification.
See [security and latency](docs/evoparseq-security-and-latency.md).

Select a codec before connecting and update both endpoints together. The default is H.264. NVIDIA clients need the corresponding Windows codec transform. Native Intel decoding requires the oneVPL dispatcher. Media Foundation requires a compatible Windows transform for the requested codec and pixel format. A codec choice requires support on both machines.

AMF requests two HEVC slices or AV1 tiles. The AV1 path tries fewer optional settings before switching to full pictures. Quick Sync requests partial output through MFXVideoENCODE_Query and uses the same sync point until the picture completes. NVENC uses synchronous slice or tile offsets after encoding to avoid continuous CPU polling. Stats distinguishes this split transport from early output. Each part has its own recovery window.

Decoder submission uses complete pictures. Intel oneVPL accepts fragments but assembles them internally before decoding. AMF and the Windows transforms used here expose no verified early slice decoding contract. The client joins compressed data before validation. There is no additional decoded surface copy or polling thread. See the [oneVPL decoding guide](https://intel.github.io/libvpl/latest/architecture/VPL_decoding.html) and [NVENC API](https://github.com/FFmpeg/nv-codec-headers/blob/master/include/ffnvcodec/nvEncodeAPI.h).

### Video options

| Stream | 10-bit SDR | HDR | 4:4:4 | Zero copy |
| --- | --- | --- | --- | --- |
| H.264 | No | No | No | 4:2:0 |
| HEVC | Yes | Yes | Yes | 4:2:0, plus 8-bit SDR 4:4:4 on Linux |
| AV1 Main | Yes | Yes | No | 4:2:0 |
| EvoHEVC preview (Windows) | No | No | No | No |

These are selectable combinations. Actual support depends on the host GPU,
decoder, driver and display. HDR requires a 10-bit path and an active HDR display
or compatible virtual display on the host. HEVC can request HDR and 4:4:4 together
when both endpoints support the format. This combination requires Zero copy
to be off. Check Stats for the active path.

## Source and verification

- Root `Cargo.toml`/`Cargo.lock`: the shared-library workspace and its pinned test graph.
  Client and host remain separate workspaces, with their own locked production graphs.
- `client/` contains the shared desktop interface and Windows client adapters.
- `linux/` contains the Wayland, Vulkan Video and Flatpak integration.
- `host/`: command-line host entry point and CLI regression tests.
- `crates/evoparseq-core/`: shared protocol, discovery, security, session models
  and explicitly enabled host backends. The client does not depend on the host
  executable or its capture/encoder/device features.
- `crates/video/`: retained optional GPU decoder capabilities for future integration.
- `vendor/`: reviewed standard connectivity/security patches and optional codec bindings.
- `shared/`: common media, presentation, validation and platform source used
  directly by the relevant adapters.

The [refactor audit](docs/BRANCH_REFACTOR.md) records the cleanup scope and
functional boundaries. Media resources, focus-loss releases, HID state,
clipboard permissions and recovery behavior must survive architectural cleanup.
GitHub CI checks behavior, dependency isolation and measured coverage. The
Sonar new-code coverage requirement remains **at least 80%**; consult the
current PR results rather than badges for another branch.

Development follows [AGENTS.md](AGENTS.md). Historical protocol research and
third-party attribution remain in [Native references](docs/NATIVE_REFERENCES.md)
and the relevant license/notice files.

> [!NOTE]
> **EvoParseq is developed with substantial AI assistance.** AI generates most of the
> implementation code, while the project’s concept, architecture, scope, platform choices,
> and development priorities are defined by its human maintainer.
>
> Development remains human-led. The maintainer directs the work, tests the application on
> real hardware, investigates reported problems, and oversees patches and fixes.
> Responsibility for reviewing and accepting changes stays with the maintainer.
>
> The project owner has a formal IT education and works in Kubernetes and DevOps. The
> primary motivation for using AI is to save time and make effective use of LLM
> capabilities, allowing more effort to go into design decisions, integration, and practical
> testing.

## Native version and manual updates

The Windows client and host share the independent product version in [VERSION_NEXT](VERSION_NEXT). The client shows it in the title area and Settings → Version & updates. The host shows the tray version and the running service's reported version in its Settings window; N/A means the service version is unavailable. The host Settings window includes the same update and changelog actions. Both use their existing UI controls and styling.

A background, metadata-only GitHub check runs once when the client or ordinary-user tray starts; Check for updates retries manually. Checks never install, execute or replace files, and do not run in the service/media path. Downloads and release notes open in the browser. Close the client before replacing its ZIP installation. Run the new host MSI to upgrade while preserving identities, pairing, settings and logs; uninstall remains destructive as documented.

Native previews use `v1.0.0-pre-alpha.4`-style tags and GitHub prerelease status. The first release-body line must be `<!-- evoparseq-native-release:1 -->`. Use **EvoParseq-Client-v<version>-win64.zip**, **EvoParseq-Host-v<version>-win64.msi** and **EvoParseq-Linux-v<version>-x86_64.flatpak**. Users of next.38 need a one-time manual upgrade.

For the same numeric version the updater orders Next, pre-alpha, alpha, beta, rc and stable in that sequence. Preview numbers are compared numerically. Stable installations ignore previews. Legacy releases remain separate. Failed requests, rate limits and truncated catalogs remain an unknown check result. HTTPS uses Windows WinHTTP with certificate validation, bounded metadata and no redirects. GitHub API calls are unauthenticated public requests.

Windows Installer requires a three-part numeric version. Its monotonic **1.0.<CI revision>** is an installation/upgrade revision, separate from the displayed product SemVer. The upgrade identity is unchanged, so previous 0.1.x host installations can upgrade. Packages are built, tested and prepared only in GitHub CI; this adds no automatic publication or installer download service.
