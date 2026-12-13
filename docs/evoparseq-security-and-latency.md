# EvoParseq security and latency investigation

Status: experimental strong classical profile implemented; PQ remains research.
Application changes remain Rust. New cryptography must use a supported Rust
implementation; no C/C++ bridge or external crypto helper is introduced.
Documented OS/graphics APIs remain platform adapters.

## What the current implementation establishes

- The epq1 pairing bundle pins independent Nostr and P-384 public keys. Nostr
  is a discovery address, not the sole endpoint trust anchor. New DPAPI identities
  contain independent OS-random Nostr, P-384 HPKE and P-384 signing secrets.
  Signing and key agreement never reuse the same private key.
- Every production application signaling message uses RFC 9180 HPKE Auth with DHKEM(P-384,
  HKDF-SHA384), HKDF-SHA384 and AES-256-GCM, inside the standard NIP-59 envelope.
  The context binds the EvoParseq profile, both ordered discovery addresses and
  both signing public keys. NIP-65 relay advertisements remain public metadata.
  Unsupported profiles, wrong pins and legacy plaintext are rejected.
- The selected ICE connection carries DTLS 1.2 with the RFC 5289
  TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 suite, P-384 ephemeral agreement,
  P-384 mutual authentication and required extended master secret. Both peers
  require the HPKE-authenticated certificate fingerprint AND the paired P-384
  certificate public key. Selection is checked against completed handshake state.
- Public-key operations occur during signaling/connection setup. Video, audio,
  input and controls share the existing DTLS bulk record layer. GCM adds the same
  8-byte explicit nonce and 16-byte tag as the previous AES-128-GCM path, with no
  additional media encryption layer, decoded-frame copies or CPU readback.
- The deterministic GCM nonce is write-IV || epoch || sequence. The write path
  fails closed before sequence 2^32; reconnecting creates fresh ECDHE/session keys.
  In-session key update/renegotiation is not implemented. HPKE messages have fresh
  sender encapsulations, but static receiver-key compromise can reveal recorded
  signaling; this is not forward secrecy for stored Nostr messages.
- Its available cipher list is not a TLS 1.3 provider. Enabling a rustls PQ
  provider for relay WSS or TURN/TLS would protect that server-facing TLS leg
  when negotiated, not replace end-to-end Nostr encryption or media DTLS.
- Neither path is post-quantum secure. HPKE 0.15.2 documents that there is no paid audit of the crate;
  its earlier version 0.8 had a Cloudflare internal review. This is a development profile requiring
  independent cryptographic review before production security assurances.

References: [NIP-44](https://github.com/nostr-protocol/nips/blob/master/44.md),
[NIP-59](https://github.com/nostr-protocol/nips/blob/master/59.md),
[DTLS 1.2](https://www.rfc-editor.org/rfc/rfc6347.html),
[dtls 0.13 documentation](https://docs.rs/dtls/0.13.0/dtls/).

The custom pairing/envelope format is EvoParseq-specific; HPKE is an IRTF
Informational RFC, not an Internet Standards Track protocol. The DTLS suite
and EC certificate encodings follow their published RFCs.

References: [HPKE](https://www.rfc-editor.org/rfc/rfc9180.html),
[HPKE Rust API/audit status](https://github.com/rozbb/rust-hpke#readme),
[RFC 5289](https://www.rfc-editor.org/rfc/rfc5289.html),
[EC SubjectPublicKeyInfo](https://www.rfc-editor.org/rfc/rfc5480.html).

## Development pairing change

Update both host and client together. A legacy 64-hex Nostr key cannot authorize
the strong profile. Generate a new host identity at a NEW filename with
`evoparseq-host init host-identity-p384.dpapi`; put that filename in host settings.
Copy its complete `epq1:...` public bundle to the client's host entry.
The GUI creates `client-identity-p384.dpapi` and displays/copies its full bundle;
put that complete value in the host's `peer` setting and restart the host.
Never copy DPAPI files between computers or delete old identities as a migration
side effect. Verify both public bundles through a trusted out-of-band channel.

## Candidate profiles

A strong classical target is ephemeral P-384 key agreement and mutual pinned
P-384 endpoint authentication, with AES-256-GCM bulk confidentiality and
fresh keys per connection. P-384 is approximately 192-bit classical strength;
AES key length alone does not establish that strength for every component.
The AEAD tag is a separate authentication bound. A 256-bit classical
key-agreement target would require a suitable P-521 implementation and backend
support; it is not assumed to be available in the current transport.

For PQ migration, evaluate X25519MLKEM768 in a TLS 1.3-capable authenticated
backend. RFC 10024 defines that hybrid construction; do not invent a combiner
by concatenating ad hoc secrets. Bulk packets should retain a fast standard
AEAD and avoid public-key operations per packet or frame. Supporting both
media and control is mandatory.

Full PQ authentication also requires a trusted PQ identity (for example
ML-DSA) bound during pairing. A signature made only by the existing Nostr
secp256k1 key does not establish PQ authentication. Nostr can remain a public
discovery address, while a paired identity bundle pins the actual endpoint
keys. A signed relay advertisement is discovery, not a substitute for that pin.

Signaling confidentiality must protect candidates and session parameters before
publishing them. A PQ handshake over Nostr can initially carry public handshake
material, then carry protected application signaling; recording classical
NIP-44 messages alone must not reveal those protected parameters later.
Specify transcript binding, freshness, downgrade rejection, bounded handshake
fragmentation, replay protection, error behavior, secret erasure and rotation.
There must be no silent downgrade from a requested stronger profile.

RustCrypto ml-kem provides a pure Rust FIPS 203 implementation but explicitly
states that it has not been independently audited. The recently published
rustls-provider-rustcrypto-pq is a candidate for an isolated interoperability
evaluation, not a verified replacement for our DTLS backend. No production
dependency is added or enabled by the offline probe. A tested primitive alone
does not establish a safe authenticated transport.

References:
[NIST comparable strengths](https://nvlpubs.nist.gov/nistpubs/specialpublications/nist.sp.800-57pt1r5.pdf),
[TLS 1.3 cipher suites](https://www.rfc-editor.org/rfc/rfc8446.html),
[hybrid groups, RFC 10024](https://www.rfc-editor.org/rfc/rfc10024.html),
[ML-KEM implementation and audit warning](https://docs.rs/ml-kem/0.3.2/ml_kem/),
[Rust PQ provider](https://docs.rs/rustls-provider-rustcrypto-pq/0.1.1/rustls_provider_rustcrypto_pq/).

## Offline costs

The independent tools/pq-probe crate is never linked to host or client. It uses
synthetic bytes, zeroizable ML-KEM key types and a synthetic AES key. It emits
only public sizes and timing summaries. Tests cover a shared-secret roundtrip,
AEAD roundtrip, modified-tag rejection and report aggregation. The dependency
tree contains no ring, AWS-LC, OpenSSL, liboqs, cc or cmake build package.
The probe is separate from the newly enabled classical runtime dependencies.

One local release run on AMD Ryzen 7 8845HS, Windows x64, Rust 1.98.1 gnullvm,
256 samples, reported:

| Operation | Median | p95 |
|---|---:|---:|
| ML-KEM-768 key generation | 65.7 us | 73.5 us |
| Encapsulation | 71.9 us | 87.1 us |
| Decapsulation | 95.7 us | 108.9 us |
| AES-256-GCM seal, 1100 bytes | 0.7 us | 0.9 us |
| AES-256-GCM open, 1100 bytes | 0.8 us | 0.9 us |

The public ML-KEM-768 key is 1184 bytes and ciphertext is 1088 bytes. Those
sizes require explicit handshake budgeting/fragmentation around our datagram
limits. An AEAD adds a 16-byte tag; any additional envelope must reduce the
payload budget rather than silently cause IP fragmentation.

This is not a hybrid handshake, signature benchmark, authenticated connection
or end-to-end latency test. Scheduling, certificate exchange, Nostr relay time,
TURN framing, packet loss and key erasure are not measured. The numbers do not
prove unchanged session latency or faster H.264. Reproduce with:

```powershell
cargo test --locked --manifest-path tools/pq-probe/Cargo.toml
cargo run --locked --release --manifest-path tools/pq-probe/Cargo.toml
```

## Current video transport review

The protocol already checks pacing credit before building ordinary media
packets, prioritizes due feedback, bounds encoded frame ownership and repair,
and requests IDR when a lost reference invalidates later pictures. The shared
GPU decoder/presenter is retained. A GPU-resident conversion pass is not the
application's Zero copy mode.

Confirmed limits to investigate with fixture tests and measurements:

1. One incomplete receive frame can turn cross-frame reordering into recovery.
   A bounded second assembly slot may help, but ordering reference-dependent
   pictures and limiting memory must be demonstrated first.
2. Selective repair is only useful before the frame deadline and when an RTT
   plus decode margin fits. Extra parity can worsen congestion if its bandwidth
   is not included in pacing.
3. Ordinary writes currently permit a two-second transport timeout. Measure
   TURN TCP/TLS backpressure before choosing a deadline-aware replacement;
   changing a timeout without reference recovery can increase corruption.
4. Subframe delivery still waits for complete MFT encoder outputs. Codec names
   or slice splitting alone do not establish early HEVC subframe encoding.
5. Present-call duration is CPU submission time, not scanout or total latency.
   The overlay now also exposes existing submission-interval latest/average/
   peak measurements without adding per-frame work. Idle desktop updates can
   legitimately have long intervals; Drops=0 is not proof of no stalls.

Compare direct, TURN/UDP, TCP and TLS using the same recording and settings.
Measure first image, presentation-gap percentiles during continuous motion,
loss recovery, IDR rate, actual wire bitrate, CPU and peak memory. Include burst
loss, reordering, idle-to-motion and restricted-network backpressure. Keep live
decoded pixels on the existing GPU path; external camera measurements are
needed to establish glass-to-glass latency.

## Host evolution

The host is our independent implementation. Future work is not constrained by
Parsec/Phaze wire compatibility. Client requests should control host resolution,
FPS, bitrate, display and device capabilities after authentication, through the
EvoParseq control channel, and remain subject to the host permission policy.
Use explicit capability/version negotiation and a stream-generation boundary
for actual decoder reconfiguration. A request is not evidence that the host
accepted it; show confirmed state or unknown. Security-profile migration must
cover discovery, pairing, signaling, media and controls as one documented flow.
