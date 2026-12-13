# Experimental EvoParseq Windows host

This branch is the foundation for the next evolution of **EvoParseq**. Its
product direction is an EvoParseq-only native client with a host-key GUI and no
account login. Parsec/Phaze support may be retired in future; that decision does
not remove support from other branches. Earlier experimental builds need not
remain compatible. See the [branch development direction](../AGENTS.md).

Use the matching [Windows client](../client/README.md) with the hardware
H.264 host. The standalone recording receiver remains video-only. Historical
account-client commands below describe a separate retained adapter.

## Runtime and graphics

An independent Rust executable, with no GUI toolkit, browser, Parsec/Phaze
account, full lowlat host/SDK, video decoder or RTP/SCTP engine. Tokio
uses its single-thread runtime. A single capture worker owns COM and graphics
resources; a one-slot compressed-frame handoff bounds capture/network backlog.
The Media Foundation allocator has a fixed two-sample texture pool. No service,
driver, administrator permission or public signaling listener is installed.

DXGI Desktop Duplication supplies an attached output of the selected physical GPU.
The paired client receives host GPU identities through protected signaling and
can save a per-host encoder choice for the next connection. The capture device
and encoder share that adapter; cross-adapter pixel readback is not introduced.
D3D11 video processing converts/scales BGRA to studio-range BT.709 NV12, then
passes allocator-managed GPU samples to the hardware H.264 encoder. NVIDIA uses
its supported NVENC API 13.0 on that D3D11 device, registering the original NV12
textures. AMD uses the public AMF C API with `CreateSurfaceFromDX11Native` on
the same device, retaining each allocator sample until AMF's surface-release
callback. Intel uses the official oneVPL dispatcher, hardware/D3D11 and exact
DXGI-adapter filters, an external GPU allocator and synchronous completion of a
single in-flight frame. Its NV12 allocation is aligned to 16 pixels with the
requested visible crop. Neither path maps or uploads uncompressed pixels.
Both use H.264 High, CBR, no B frames or lookahead, and support live bitrate and
IDR requests. AMD uses ultra-low-latency usage with pre-analysis disabled;
Intel verifies the effective low-latency configuration after init/reset.
AMD/Intel encoder errors never fall back to MFT or software. Other vendors,
and builds explicitly disabling the native encoder features, retain the
asynchronous Media Foundation MFT. MFTEnum2 binds hardware-only enumeration to the
capture/D3D adapter's LUID; software and remote DXGI adapters are rejected.
NVENC uses High profile, P4 ultra-low-latency tuning, CBR, zero B-frames and no
lookahead; the driver must support API 13.0. It is loaded only from System32 and
uses no CUDA context or C/C++ helper. On MFT backends, low-latency and CBR
properties must be accepted. High profile requires an
accepted zero B-frame setting or a verified zero property readback. If this
optional driver property cannot establish zero, Baseline profile enforces no
B-slices instead, at a possible compression-efficiency cost. A rejected encoder is shut down before trying another;
there is no software encoding fallback. Format conversion/output texture writes
are necessary, so this is **GPU-resident processing**, not Zero copy mode.
Only compressed H.264 is copied into CPU memory. Property acceptance and hardware
enumeration are not measurements of latency or proof of internal driver work.

AMF requires the AMD driver's `amfrt64.dll`. Quick Sync requires Intel's official
oneVPL dispatcher `libvpl.dll` and a compatible Intel hardware runtime. Both
DLLs are loaded only from System32, with an explicit error if unavailable;
the host does not install or download a runtime. The Rust host parses pinned
MIT-licensed vendor API headers during CI to generate target-correct FFI
declarations; it builds no C/C++ helper or SDK implementation. See
[ABI provenance](crates/native-encode-sys/README.md). Client decoder backends
are unchanged. AMF/Quick Sync driver behavior and sustained live latency need
separate hardware validation; mock-driver regression tests establish API
handling and ownership, not hardware throughput. Slice rows request a bounded
slice partition; vendor adjustments are not proof of exact subframe boundaries.

Initial stream settings come from the client Settings page, not host configuration.
A new client starts with 1920x1080, 60 FPS, 20 Mbit/s H.264 High (Baseline when
the driver's zero-B-frame property is unavailable), 8-bit 4:2:0.
Desktop changes drive capture; unchanged frames are not duplicated. Rotated
outputs, HDR, display hotplug recovery, pointer composition and multiple outputs
are not implemented. Unsupported resources/configurations fail explicitly.
Driver behavior and live encoding still require validation on physical GPUs.

## Own application protocol, standard security/connectivity

The application protocol is **EvoParseq v1** (`EVPQ`), not wire-compatible with
BUD or Phaze. These projects inform the design, rather than define its wire
contract: independent channels, selective acknowledgments, bounded recovery
windows, explicit frame generations and avoiding indefinite video retransmission.
See [the project's provenance record](../docs/NATIVE_REFERENCES.md).

Video datagrams retain major version 1. Capability negotiation is now 1.7,
with Trickle ICE, live video configuration and timed audio required; encrypted signaling uses schema version 5. A matching
new host and client are required. Initial candidates start ICE immediately;
ordered cumulative updates and end-of-candidates travel over authenticated
Nostr messages while gathering continues. Duplicate/reordered updates are
bounded and candidates are added once through the supported ICE API. The
current Agent API has no remote end-of-candidates setter: that marker is tracked
by the signaling adapter, as with the library's WebRTC wrapper, without private
ICE engine changes.

The current live video path fragments complete Annex B H.264 access units into
at most 1100-byte application datagrams inside DTLS. Its 32-byte header contains
major version, channel, flags, packet/frame indices, fragment indices, sender
monotonic timestamp and encoder generation. Reassembly retains one incomplete
access unit, has byte/fragment/time limits, rejects conflicting duplicates and
requests a new IDR after missing reference video. Timestamp differences between
different machines are not reported as one-way latency.

Capability messages use length-delimited TLVs: codec lists, independently
identified optional/required features and a negotiated datagram cap. Unknown
optional TLVs/codecs/features can coexist with an older peer; an unknown mandatory
TLV/feature or incompatible major version fails closed. Minor versions are
additive. Identifiers are never reused for a different meaning. H.264 is the
only advertised codec. HEVC and Subframe HEVC are separate capabilities and are
**not implemented or advertised**. Adding a codec requires its actual backend,
profile/format negotiation and receiver support; this is not runtime code loading.

Authenticated ACK bitmaps now drive bounded adaptive video rate control:
start at up to 5 Mbps, increase on clean acknowledged traffic, and back off on
delay inflation, unacknowledged pressure or missing feedback. These signals do
not establish packet loss or available path capacity. Bitrate commands execute
on the capture thread through documented ICodecAPI. An unimplemented
`IsModifiable` query (`E_NOTIMPL`) leaves support unknown; the host then attempts
the documented `SetValue` operation and requires `S_OK`. An explicit read-only
query, a failed write or `SetValue`'s `S_FALSE` is not accepted. Repeated commands
for the already applied bitrate are no-ops. An unsupported dynamic
bitrate change fails explicitly. Pacing permits at most 20 ms of accumulated
credit (or one packet at low rates), accommodating coarse Windows timers.
Already-due sends are immediately ready; only future pacing deadlines register
a timer, avoiding an extra Windows timer tick for every fragment. A 256 KiB
synthetic IDR regression exercises paced delivery and complete DTLS reassembly.
The pacer checks credit before encoding each fragment header and payload.
ACKs are emitted after 32 new datagrams or 10 ms, whichever occurs first;
packets never covered by an ACK report retain unknown delivery status. History
grows on demand up to 32768 records (768 KiB on 64-bit targets).
A missing feedback interval backs off once until a new send arms another
deadline. Idle desktops cannot repeatedly reduce the rate on one stale gap.
In-order video fragments append to a contiguous encoded buffer. Reordered
frames use a second bounded buffer for sorting. See the [transport and client
audit](../docs/evoparseq-session-audit.md) for remaining limits.
Frame assembly deadlines account for serialization and RTT; frames that cannot
fit within one second at the operator cap fail explicitly. An already-encoded
frame that no longer fits after adaptive backoff is dropped and requests an IDR
at the updated encoder rate, without ending the session. The adaptive-feedback capability is
mandatory, so older receivers reject it instead of misreading the wire format.
Recovery uses authenticated IDR requests and suppresses dependent frames until
an IDR is accepted by the decoder. The session-channel extension is mandatory. A selective ACK gap with two
later packets can trigger one paced retry from the in-flight or preceding
access unit if the remaining sender budget exceeds half the measured RTT
plus 3 ms. This is a scheduling estimate. Absence of feedback is not proof
of loss. RTX is opportunistic, with no waiting on expired data. Gaps and
IDR requests enable XOR parity for two seconds. Each group of 2–10 original
parts can recover one missing part when parity arrives after the others.
Parity uses spare pacing credit. Audio and control use separate sequence
spaces. The congestion controller tracks smoothed RTT variation in its
queue threshold. The reliable-window primitive is not used by live video.
No claim of outperforming lowlat/BUD/Phaze is made. Until live validation and
end-to-end latency/quality comparisons are complete,
live validation are complete, keep this prototype to controlled test networks.

ICE, STUN and TURN use the existing standards implementations. The Rust DTLS
backend adds an opt-in AES-256-GCM/SHA-384 suite and P-384 group/signing support
without changing its legacy default suite list. Nostr NIP-59/NIP-44 envelopes
carry only encrypted signaling between manually paired public keys. Both
endpoints verify DTLS certificates against the authenticated signaling
fingerprints AND the separately paired P-384 signing public key, and require
Extended Master Secret. Application signaling has an additional authenticated
P-384/AES-256-GCM HPKE envelope. Identity keys are stored
with CurrentUser DPAPI, never as plaintext configuration. Expiring session IDs,
bounded messages and replay suppression are enforced locally: relay retention
or NIP-40 deletion is not trusted as an authorization control. Nostr does not
offer signaling forward secrecy or conceal a client's IP from its relays.

Automatic initial routing attempts direct ICE, then Cloudflare TURN over UDP,
TCP and TLS. Each retry has fresh ephemeral DTLS agreement and a session ID; the paired signing
certificate can be reused and valid client credentials may be cached. Only ICE
reachability failures permit a retry; authentication/protocol failures and an
established-session failure do not silently select another route. Route output
comes from the selected ICE pair, only after authenticated DTLS succeeds.
The attempt's sole TURN URL determines its relay carrier. An empty gathered
candidate set has an unknown cause: it is not classified as a reachability
timeout and does not trigger a retry. The ICE library does not expose a complete
typed allocation-failure reason to this adapter. In particular, if UDP allocation
produces no candidate, select `turn-tcp` or `turn-tls` explicitly for testing;
automatic carrier recovery for that case still needs supported error evidence.
Live Cloudflare
UDP/TCP/TLS validation for this new host remains outstanding; the existing
Phaze client's successful TURN test does not validate this new protocol.

## Build and deliberate diagnostics

```powershell
cargo build --locked --release --manifest-path host/Cargo.toml
cargo test --locked --manifest-path host/Cargo.toml
cargo clippy --locked --manifest-path host/Cargo.toml --all-targets --no-deps -- -D warnings
```

The binary is `host/target/x86_64-pc-windows-msvc/release/evoparseq-host.exe`
when using the repository's Windows target configuration. It is not bundled into
the existing client releases.

```powershell
# Run independently on both test endpoints; exchange only the printed PUBLIC key.
evoparseq-host init host-identity-p384.dpapi

# Explicit local desktop recording; never overwrites an existing file.
evoparseq-host capture diagnostic.h264 120

# Fill in the permitted client public key and protected host identity path.
evoparseq-host serve host-settings.json

# On the paired diagnostic receiver, use its own identity and the host's public key.
evoparseq-host receive host-settings.json received.h264
```

## Existing native client, minimal opt-in adapter

```powershell
cargo build --locked --release --manifest-path src-native/Cargo.toml --features experimental-host
# Use this receiver's protected identity and the host's public key in the file.
.\src-native\target\x86_64-pc-windows-msvc\release\evoparseq.exe --experimental-host client-settings.json
```

CI publishes this as `EvoParseq-experimental-client-win64`, separately from the
normal client. The viewer has a native window, existing H.264 inspection,
decoder/presentation workers and their GPU path, local fullscreen/disconnect
shortcuts and decoder IDR feedback. No extra decoded-frame queue, CPU readback
or decoder-surface copy is added by this adapter. This does not establish zero
copy or hardware execution on an untested device. It uses the same experimental
Nostr pairing, ICE/DTLS implementation and explicit routing policy as the host's
diagnostic receiver, rather than duplicating protocol logic. Closing the window
cancels signaling/media and closes the active DTLS/ICE connection. The GUI requests Windows absolute input by default. Only the pinned paired
client is authorized; that client controls input, system playback capture and
virtual displays. See [optional host devices](#optional-host-devices).

Settings (no secrets):

```json
{
  "identity": "host-identity-p384.dpapi",
  "peer": "REPLACE_WITH_COMPLETE_EPQ1_PAIRING_BUNDLE"
}
```

Omitting `relays` enables automatic public-relay discovery on both peers. Keep
separate identities and pair their complete `epq1:...` public bundles. The automatic
inbox targets ten relays: reachable shared bootstrap relays take priority, and
the remaining slots use the lowest locally measured median of three WebSocket
Ping/Pong round trips among at most 64 candidates. Ten is a target, not a
guarantee of availability or a claim of the globally lowest latency.
Cold startup races bootstrap and up to ten cached candidates, with one
Ping/Pong sample plus anonymous gift-wrap ACK/readback per candidate. The first
verified socket advances immediately. After a 250 ms startup hedge, catalogues
also supply candidates without waiting for known probes to time out. At most
17 probes and three catalogue tasks are in flight; dropping the startup task
set cancels losing work. A single eight-second deadline includes the signed
advertisement, preventing a sequence of eight-second batches from holding up
startup for over a minute. This does not guarantee success on an unreachable
network. Background maintenance expands the inbox and uses three-sample medians.

Signed NIP-66 reports from `wss://relay.nostr.watch/`, `wss://relaypag.es/` and
`wss://monitorlizard.nostr1.com/` provide candidate addresses; their monitor-side
latencies are not used as local measurements. Each candidate must accept an
anonymous, random self-addressed synthetic NIP-59 gift wrap and return both an
acknowledgment and the same event through its subscription. Optional AUTH
challenges do not disqualify an otherwise public relay. Private/special IP
addresses, credentials and URL query strings are rejected; DNS is resolved
once and the public TCP destination is pinned while TLS validates the original
hostname. No HTTP scraping or paid nostr.watch query service is used.

The public, signed NIP-65 `kind:10002` inbox list is published to redundant
bootstrap relays: `wss://relay.primal.net/`, `wss://nostr-01.yakihonne.com/` and
`wss://relay.coinos.io/`. These are organizationally operated candidates, **not
verified year-long uptime commitments**; Primal and Coinos also share a
Cloudflare front end. The latest valid list must match the pinned peer key;
an empty newer list revokes an older cached list. Encrypted signaling is sent
to the recipient's read relays, so both inboxes need not contain the same ten
relays. Nostr relays do not automatically synchronize. First contact still
needs a mutually reachable discovery path; no finite public bootstrap set can
guarantee this on every network.

Maintenance checks live WebSocket Ping/Pong and closed subscriptions every
15 seconds, probes at most four candidates per round, retries failures after
a bounded cooldown, and refreshes catalogue/measurements every 15 minutes.
It opens replacement subscriptions before publishing their list and dropping
the old inbox. Catalogue/probe work runs in an owned background task while the
live receiver keeps draining requests. Only that receiver persists the cache;
handoff preserves replay guards, early signals and outstanding publication tasks.
Catalogue churn retains actual live inbox candidates even when monitors omit them.
An unchanged, currently advertised pool keeps its existing sockets and ping state;
background policy results do not trigger a replacement or repeat advertisement.
Heartbeat writes run concurrently within the existing one-second write bound.
A signaling outage does not stop established DTLS video. During a bounded
per-session offer/answer wait, no new maintenance round starts, but a round
already advertising its replacement inbox is consumed without losing replies.
Publication advances after the first matching successful ACK from
an eligible destination (a bootstrap for inbox advertisements). Other attempts
continue as owned async tasks on the existing runtime, within their unchanged
eight-second I/O window; at most 26 tasks/completion records are retained.
Mailbox teardown cancels them. A late ACK for an older event cannot validate a
new event. Signed peer-list queries and the primary publication ACK reuse the
inbox WebSockets. Each automatic inbox also keeps a standard NIP-65 subscription
for the pinned peer. After a valid signed list has actually been observed in this
process, subsequent signals reuse it while an inbox/list subscription on a shared
bootstrap remains live. Non-anchor-only inboxes still query the anchors explicitly:
their own unrelated relays cannot be assumed to receive the peer's future lists.
Already readable updates are drained before sending; newer observed signed
empty lists revoke the cache. A disk cache alone does not enable this fast path.
Missing or closed list subscriptions retain explicit signed-query fallback.
This removes a fresh list query from every Connect/Offer/Answer/candidate message.
When no bootstrap socket is
available, the first valid signed lookup response advances discovery. The newest
signed list actually observed is retained; globally newest metadata cannot be
guaranteed across unreachable or unsynchronized relays. A newer signed empty
list still revokes a cached list. At most eight authenticated early signals are buffered; ACKs
remain correlated to the exact event and relay slot. ICE/STUN gathering runs
alongside connection establishment rather than holding up the first candidate
offer. Its maximum lifetime and ICE/DTLS deadlines are unchanged. External
relay reachability, TURN allocation and GPU setup can still delay the first image.
When recipient relays do not overlap the local inbox, the first eligible ACK also
retains its publication socket for reuse; slower fanout completions cannot replace
that socket. There is at most one such cached socket per mailbox.
Completed fanout is also collected during idle and offer waits, releasing losing
sockets without waiting for another send. Reuse requires
an exact current destination match and a last-use age below 15 seconds. A closed
cached connection can reconnect and resend the same event within the existing
eight-second publication budget; a negative ACK is not retried. All ACKs still
match the exact event. Automatic and manual Nostr TCP connections use documented
TCP_NODELAY support before TLS/WebSocket protocol I/O. This affects signaling,
not ICE/TURN or media transport settings.
Discovery uses async control-plane I/O, no capture-thread logging or extra
media buffers/threads. A bounded public cache beside the identity file
(`identity.dpapi.evoparseq-relays.json`) retains candidate URLs and the signed
peer list; it contains no secret keys or ICE/TURN credentials.

Signaling v4 binds `Connect` to a random host instance ID generated on each
mailbox/serve start. An application-specific `evoparseq-instance` tag in the
signed NIP-65 list provides it on the automatic path, without an extra handshake
round trip. This is EvoParseq metadata, not a standardized NIP-65 authentication
field. The pinned peer signature remains the authorization boundary. Historical
requests carrying an earlier instance ID are ignored before opening ICE or
waiting for an answer, even when their 60-second lifetime has not expired.
Manual relay configurations obtain the instance through encrypted
`Discover`/`Challenge` messages before sending `Connect`. If an automatic offer
has not arrived after 750 ms, the client makes that same authenticated liveness
exchange once and can correct a stale instance within the original 30-second
offer budget. A query crossing an already valid offer does not abort answer
handling. The optional discovery publications use the existing bounded owned
task set without waiting for their ACKs before receiving the original offer;
normal Connect/Offer/Answer publications still require a matching successful ACK.
Ordinary fast offers incur no extra round trip. No persistent secret
or replay-cache file is added. A shortened SHA-256 attempt token (`trace`) lets
host/client setup logs be correlated without exposing the actual session ID.
`peer_list_source` distinguishes subscription reuse from explicit lookup.
`relay_socket_open` separates DNS, TCP and TLS/WebSocket setup times without
printing peer keys, relay URLs, credentials or message contents.

The inbox list is public. ICE credentials and session messages remain
NIP-44/NIP-59 encrypted; video remains on DTLS, outside Nostr. Relay operators
can still observe network IPs, recipient tags and traffic timing. References:
[NIP-65](https://github.com/nostr-protocol/nips/blob/master/65.md),
[NIP-66](https://github.com/nostr-protocol/nips/blob/master/66.md),
[nostr.watch feeds](https://nostr.watch/llms.txt).

For compatibility, explicitly specifying `"relays": ["wss://relay-one.example",
"wss://relay-two.example"]` retains the previous manual two-to-four-relay
behavior. Use automatic mode on both ends for automatic key-only discovery.
Public relay availability, retention and free usage are not guaranteed. Host
settings cap the resolution/FPS/bitrate a paired receiver may request. `direct`
and `relay` are explicit test modes; `turn-udp`, `turn-tcp` and `turn-tls` pin one
carrier without retrying another. The host can wait indefinitely while idle;
an active signaling transaction has a 30-second response deadline. Unrelated
relay traffic is processed in bounded batches without terminating the listener.

Leave `serve` running between attempts. One paired client can stream at a
time. After rejection, setup failure, disconnect or terminal ICE failure,
the process returns to the same authenticated inbox. Each session gets fresh
ICE, DTLS, congestion and capture state. The host closes media before accepting
the next client. If the idle inbox fails, it retries opening after two seconds.
Initial startup errors are reported to the caller. Use Ctrl+C to stop the
console process and restart it after changing the settings or paired key.

TURN is allocated only by the receiver. Configure Cloudflare and select UDP,
TCP or TLS in the [native client Network settings](../client/README.md).
The host uses normal full ICE with host/server-reflexive candidates and reaches
the client's relay; it needs no Cloudflare token or TURN environment variables.
`serve` ignores the configuration's `route` field; the client selects its mode.
That field remains available for the isolated command-line receiver diagnostics.
Only that diagnostic receiver accepts temporary credentials through
`EVOPARSEQ_CF_TURN_USERNAME`, `EVOPARSEQ_CF_TURN_PASSWORD` and Unix expiry
`EVOPARSEQ_CF_TURN_EXPIRES`. Never put real credentials/profiles in CI.
Signaling v4 no longer carries TURN credentials. Matching new builds are required.

## Optional host devices

Install compatible signed AllunoVHID and AllunoVDD drivers independently when
needed. The host uses pinned Rust user-mode APIs and never installs a driver,
changes the primary display, moves windows, or removes unrelated monitors.
It still runs in the interactive desktop session; Windows service hosting is
future work.

Production `serve` settings contain only `identity` and the explicitly permitted
`peer` pairing bundle. The authenticated paired client is trusted to control
input, audio and display. Old operational fields such as `video`, `permissions`,
`route` and `slice_rows` are rejected in the host file. The client Settings page
stores defaults for the next connection. Overlay controls change the current
session without replacing those saved defaults. No input or live session-control snapshots travel through Nostr; protected
signaling includes initial media/GPU
selection, while live controls use DTLS.

Live resolution/FPS changes rebuild capture/encoding on the existing media
thread. Bitrate-only requests use ICodecAPI. Generation-tagged encoded frames
retain their original configuration across the one-slot handoff. The congestion
cap changes without discarding ACK history. Rejected changes attempt to restore
the previous capture; a failed restoration ends the session explicitly.
Requested, pending, applied/adjusted and rejected settings are separate telemetry.

Windows absolute is the default desktop input. Focus loss releases keys/buttons;
the 750 ms input timeout remains active. A failed input device is released and
can reopen on fresh snapshots after a bounded retry delay. Failure/recovery
counters are reported. This does not turn best-effort snapshots into reliable
delivery of every short tap. Windows relative is not a selectable input mode;
Alluno VHID relative retains its desktop-coordinate limitation.

Automatic display selection prefers an active physical connector. Confirmed
headless operation can create one session VDD. Unknown/failed topology queries
are not treated as headless. A selected encoder must own the physical output;
otherwise choose a virtual display rendered by that GPU. GPU selection applies
on reconnect. Session-owned VDD monitors are removed by GUID when the source
drops on disconnect, cancellation or error. Global `remove_all` is never used.
Runtime VDD mode changes use the driver's documented API; the pinned driver
internally recreates its monitor, so duplication is reacquired.

The Alluno render-adapter setting and watchdog are global. Existing VDD use is
checked before changing the render adapter; conflicting use is rejected.
Watchdog timeout is inspected, not silently changed. A disabled watchdog cannot
provide crash cleanup. See the [API and GPU-path audit](../docs/EVOPARSEQ_MEDIA_VDD_AUDIT.md)
for version checks, global ownership limits and required AMD/NVIDIA validation.

The client controls H.264 macroblock rows per slice; zero requests encoder
defaults. An unsupported slice setting may fall back to encoder defaults and the
effective value is reported. The packetizer aligns coded slices when present.
The current MFT returns complete access units: partial-frame encoding/decoding
and HEVC are not implemented.

Audio offers PCM16 or AAC-LC, 48 kHz stereo. AAC-LC uses the documented Media
Foundation encoder/decoder and raw access units, at 128 kbps. Its 1024-sample
coding block alone spans 21.33 ms. Audio is bounded best effort without
retransmission; capture includes other playback on the default render endpoint.
Capture timestamps use the same host QPC domain as video. Audio fragmentation
fits negotiated datagram bounds. The client's audio-render queue anchors local
video scheduling in the existing compressed queue; no decoded-frame copy or
extra video queue is added. Queue-based A/V alignment is an estimate, not a
speaker/display scanout measurement. Late audio is dropped rather than queued
without bound. PCM remains an explicit alternative if AAC is unavailable.

Stats reports capture/encode, RTT/jitter, repair counters, actual device modes,
decoder/presentation timing and audio status. Missing samples remain N/A.
Separate CPU-stage durations are not summed into a glass-to-glass latency claim.

## Validation and release boundary

### Opt-in connection and hardware-initialization diagnostics

The experimental client entry point has its own opt-in log switch; the normal
account UI's logging setting does not enable this separate entry point:

```powershell
.\EvoParseq.exe --log .\client-connection.jsonl
Get-Content .\client-connection.jsonl -Tail 40
```

Use a separate `.jsonl` file. The existing bounded asynchronous writer rotates
at 5 MiB and drains on exit, including errors. No logger thread is started by
the experimental entry point unless `--log` is supplied. Upstream transport
debug logging is filtered out; `RUST_LOG` is not a supported switch here.

For host-side setup/MFT diagnostics, append `--diagnostics`. Its controlled
JSON metadata goes to stderr, optionally captured with PowerShell:

```powershell
.\evoparseq-host.exe serve .\host-settings.json --diagnostics 2>&1 | Tee-Object -FilePath .\host-diagnostics.log
```

These flags require the updated diagnostic build. Connection records distinguish
`identity_load`, `nostr_connect`, `nostr_connect_request`, `nostr_offer_wait`,
`ice_agent_create`, `ice_initial_candidates`, `nostr_answer_publish`, `ice_connect`,
`dtls_handshake` and `video_receive`. Stages report start/completion/failure and
elapsed milliseconds. An unfinished stage can also mean cancellation; it does
not establish a network failure. An authenticated selected route is logged only
after DTLS succeeds. Relay control replies distinguish socket writes from relay
publication acknowledgements, subscription closure, rate limits and unsupported
AUTH challenges. Rejected encrypted envelopes have an unclassified cause.

First encoded/sent/received/assembled frame milestones report only counts and
flags, never payloads. The experimental client additionally samples its actual
video queue/decoder/presentation counters at most five times, at one-second
intervals on its existing UI lifecycle tick, plus a final session summary.
Sampling is opt-in and does not add a per-frame log, timer or worker thread.
Any terminal decoder/presentation failure is propagated by this experimental
adapter; the normal client's existing native-failure filter remains unchanged.

Host diagnostics additionally report the selected DXGI adapter's vendor/device
IDs, the number of enumerated hardware H.264 MFTs, each MFT configuration stage
and a rejected candidate's HRESULT when available. Hardware availability does
not establish that an MFT accepts this device/configuration. Adapter
identity is required for encoder binding; a failed identity query stops setup.
The selected H.264 profile and zero-B-frame evidence are reported. Hardware-only,
low latency and zero-B-frame requirements remain unchanged.
Only the first successful dynamic bitrate update is reported. Later successful
updates do not write to the console from the capture thread; failures still
propagate with the MFT update stage. For latency/quality comparisons, run without
`--diagnostics`: synchronous diagnostic output can perturb capture scheduling.

Records contain no public/private identity keys, IP addresses, relay URLs,
candidate strings, ICE/TURN credentials, certificates, arbitrary relay text or
media. New connection instrumentation is confined to setup/session boundaries; no per-frame logging,
packet capture, routing/timer changes or software fallback is introduced.

Offline tests cover wire limits, reordering/duplicates, missing frame recovery,
sequence wrapping, selective ACKs, reliable byte/count/deadline limits, RTT sample
eligibility, pacing, additive negotiation, paired Nostr encryption, DPAPI and a
real local ICE/DTLS exchange. These do not establish live hardware encoding,
public relay availability, Internet routing or input-to-photon performance.
The Sonar new-code coverage gate stays at 80%; actual host execution must be
included in CI, with no production-source exclusions. This branch remains
under development while required checks, coverage and physical-GPU/live-route tests remain.

Supported interface references checked during implementation:

- [DXGI Desktop Duplication](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api)
- [Hardware MFT enumeration and ownership](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenumex)
- [Hardware MFT binding to a DXGI adapter](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenum2)
- [CodecAPI modifiability query](https://learn.microsoft.com/en-us/windows/win32/api/strmif/nf-strmif-icodecapi-ismodifiable)
- [CodecAPI property writes and read-only status](https://learn.microsoft.com/en-us/windows/win32/api/strmif/nf-strmif-icodecapi-setvalue)
- [Keyframe request requires ULONG/VT_UI4](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avencvideoforcekeyframe)
- [Asynchronous MFT events and shutdown](https://learn.microsoft.com/en-us/windows/win32/medfound/asynchronous-mfts)
- [D3D11-aware MFT device-manager contract](https://learn.microsoft.com/en-us/windows/win32/medfound/mf-sa-d3d11-aware)
- [NIP-44 limitations](https://github.com/nostr-protocol/nips/blob/master/44.md) and [NIP-59](https://github.com/nostr-protocol/nips/blob/master/59.md)
- [Cloudflare TURN carriers](https://developers.cloudflare.com/realtime/turn/) and [temporary credentials](https://developers.cloudflare.com/realtime/turn/generate-credentials/)
- [ICE RFC 8445](https://www.rfc-editor.org/rfc/rfc8445), [TURN RFC 8656](https://www.rfc-editor.org/rfc/rfc8656), [DTLS RFC 6347](https://www.rfc-editor.org/rfc/rfc6347)
### Strong classical development pairing

Both endpoints now require an independent P-384 public pin in an `epq1:...` bundle.
Use `init` with a **new identity filename**, update `identity` and `peer` in the host
configuration, and pair the full public bundles in both directions. The new GUI
creates its own `client-identity-p384.dpapi`; never transfer DPAPI files between PCs.
See [security profile and migration](../docs/evoparseq-security-and-latency.md).
