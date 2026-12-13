# Private host presence and desktop lifecycle

Presence uses EvoParseq's authenticated P-384/AES-256-GCM signaling envelope
inside NIP-59. It does not publish NIP-38 public user statuses. NIP-40 relay
retention is not trusted as a freshness or security boundary: the encrypted
lease and enclosing signal are validated locally.

The host publishes to its own existing inbox sockets. Clients discover those
inboxes from verified NIP-65 host advertisements and subscribe for gift wraps
addressed to themselves. The presence reader never advertises a client inbox,
changes the session's relay cache, allocates ICE/TURN resources or starts video.
Sockets shared by multiple hosts are reused. Up to 64 paired hosts, two inbox
subscriptions per host, four concurrent bounded discovery jobs and one bounded
GUI update channel are permitted. Dropping the Iced subscription cancels its
network work. Relay TLS/public-address validation is the existing supported
connector. Only a pinned paired sender's inner envelope is accepted.

- Startup and the end of a session: Online.
- Accepted connection through session cleanup: Busy.
- Controlled host shutdown: best-effort Offline.
- Heartbeat: 20 seconds; encrypted lease TTL: 60 seconds.
- A fresh random presence query requests an immediate reply, independently of
  the active session ID. Query correlation lasts five seconds. Duplicate queries
  and repeated sequence numbers do not refresh a lease.
- Sequence and process-instance checks reject delayed/reordered state. Absolute
  expiry and a local monotonic deadline prevent replay and clock rollback from
  extending an old observation. A missing/new relay list or relay loss is Unknown.

A live relay does not prove that the remote host is offline. Lease expiry with
no newer authenticated response is therefore Unknown, not confirmed Offline.
Online means a recent authenticated heartbeat, not verified media reachability.
The relay still observes recipient routing tags, encrypted traffic and timing;
this is content confidentiality, not anonymity or traffic-analysis resistance.

The Settings logging switch takes effect immediately and is remembered. The
existing bounded JSONL writer starts only on the first enabled use. Its path is
shown in Settings; the optional CLI --log path remains supported. Logging
excludes credentials and media content.

The Stats client-video group measures decoded outputs and successful Present
submissions per second from existing backend counters. Decoder input bitrate
counts original compressed bytes accepted by the decoder, excluding packet
headers, repair/FEC and retransmissions. It is not the requested encoder target
or physical monitor scanout rate. A full measurement interval is required;
unavailable measurements show N/A. No decoded-frame copy or new media timer is
introduced. The existing overlay bar is 44 logical pixels high.

## Windows service integration in progress

The host service must supervise an ordinary interactive-user worker. Windows
services run in Session 0; desktop capture, the tray icon and CurrentUser DPAPI
must remain in the logged-in user's session. The broker must use documented SCM
and user-session APIs, never capture as SYSTEM or accept arbitrary launch paths.
Installation/removal require elevation; ordinary client, tray and streaming use
must not. Preserve the existing CLI until the service/tray path is verified.
Only public pairing keys belong in the tray's token dialog. The host's private
identity remains protected locally; key rotation must be an explicit action.