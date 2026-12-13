# Offline Rust PQ primitive probe

This independent crate is not linked into EvoParseq host/client. It is not a
protocol, pairing implementation or post-quantum security mode. RustCrypto
ml-kem 0.3.2 explicitly documents the absence of an independent audit.

Run cargo test --locked and cargo run --locked --release with this manifest.
Only synthetic data and public sizes/timing summaries are used. No network,
production identities, profile or live video is accessed. See
[the investigation](../../docs/evoparseq-security-and-latency.md).
