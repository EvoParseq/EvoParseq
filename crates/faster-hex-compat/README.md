Nostr 0.45.10 requires faster-hex ^0.10. Upstream 0.10.1 uses an unsupported
`cfg(not(feature = "alloc"))` Cargo target dependency on heapless ^0.8, leaving
the affected package in std dependency graphs (RUSTSEC-2026-0574..0582).

This explicitly local, unpublished compatibility package forwards only Nostr's
three used APIs to pinned faster-hex 2.1.0, with its heapless feature disabled.
It contains no encoding, SIMD, cryptography or unsafe implementation. Production
code is upstream maintained code. Remove this patch when Nostr adopts the newer
upstream dependency. Both root manifests must select the same adapter. Host
regression tests check known vectors, exact lengths and malformed bytes, while
real Nostr signing/encryption/roundtrips exercise the integration.
