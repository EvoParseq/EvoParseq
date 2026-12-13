# Targeted DTLS cryptography patch

MIT/Apache-2.0 `dtls` 0.13.0 from crates.io, upstream revision
`a1f8f1919235d8452835852e018efd654f2f8366` (`dtls/`). Original licenses and
source tests are retained; no alternate DTLS engine is added.

Local changes:

- P-256 and P-384 0.14, elliptic-curve 0.14 and SEC1 0.8 replace the DTLS
  curve dependencies. The resolved crypto-bigint is 0.7.10 (the fix for
  RUSTSEC-2026-0387 is available from 0.7.6).
- The two NIST curves use the documented fallible `Generate::try_generate`
  system-RNG API. RNG failure returns a handshake error for those NIST curves.
  No random generator or curve arithmetic is implemented here.
- Enable ECDH, the existing precomputed-table optimization and standard/system
  RNG support only; unused curve ECDSA/PEM features are omitted. DTLS signing
  and signature verification continue to use the existing ring implementation.
- Tests compare wire-format points and shared secrets with ring for P-256,
  P-384 and X25519, and reject malformed/off-curve NIST public keys.

The active DTLS 0.13 connection API, record ciphers, certificate/fingerprint validation,
curve identifiers/order, ICE integration, SCTP, retransmission timers and
queues are unchanged. AES/SHA/HMAC record processing keeps its existing
versions. This is not a dimpl migration and makes no throughput/latency claim.

The application and isolated TURN tests both select this patch.

## Dalek AVX-512 advisory update

`x25519-dalek` 3 replaces version 2 so the active DTLS graph can resolve
`curve25519-dalek` 5.1.0, the patched release for
[RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620.html).
The application's Phaze provider already uses the compatible 5.x line; all active
application/adapter/test lockfiles select the patched 5.1.0 implementation.

X25519 key generation now calls the documented `StaticSecret::random()` API
with the upstream `getrandom` feature. It continues to use OS randomness and
the upstream secret type's zeroization; as with the old `OsRng`-based call,
OS entropy failure is not replaced with weak or zero randomness. The obsolete
direct `rand_core` 0.6 dependency is removed. Public keys, shared secrets and
TLS curve IDs/formats remain unchanged. The retained ring comparison tests cover
all three curves, and the isolated WebRTC suite covers direct and TURN UDP,
TCP and TLS. No audit exception, backend override or protocol-engine migration
is introduced.

API source: [x25519-dalek 3.0.0](https://github.com/dalek-cryptography/curve25519-dalek/blob/x25519-3.0.0/x25519-dalek/src/x25519.rs).

The upstream `src-native/vendor/webrtc-0.14.0/Cargo.lock` is a retained reference
snapshot, not an active application/test lockfile: Cargo uses the consuming
workspace's lockfile when that vendored crate is a dependency. The five active
graphs above were checked independently with `cargo tree --locked`.

The crypto workflow checks the harness's dev dependency edge too, and rejects
an empty DTLS/curve tree. Sonar imports measured DTLS coverage from the retained
ring cross-comparison and snapshot fixtures; no production code is excluded from
analysis or coverage to meet the unchanged 80% new-code threshold.

## Omitted binary state export/import

`State::marshal_binary` and `State::unmarshal_binary` have no callers in the
application, vendored WebRTC transport or retained DTLS sources/tests. They
export/import a local connection snapshot; they are not DTLS record/handshake
parsers. Those two unused methods and their exclusive `bincode` dependency
are omitted, together with the unused serde derives on `SerializedState`.
This is a deliberate reduction of the vendored API, not a serialization-format
migration. External binary-state export consumers cannot use this patch.

The internal `State::clone` -> `serialize`/`deserialize` snapshot remains
unchanged: `DTLSConn::connection_state` uses it, including during the WebRTC
remote-certificate/fingerprint checks. `init_cipher_suite`, key export and
`KeyLogData` serialization also remain. A regression test verifies snapshot
identity, exported key material and independent sequence/certificate storage.

The BUD dependency now uses the same pinned lowlat credentials/record source
without its unrelated browser-certificate module. See
`src-native/crates/bud/vendor/lowlat-crypto/EVOPARSEQ.md`. No advisory exception
or replacement crypto implementation is added.
