# Shared Rust media and platform source

Canonical implementations used by the independent EvoParseq client and host.
Modules are compiled in their consumer's existing namespace; this relocation
does not add an abstraction, event queue, buffer, thread or runtime dependency.

- `src/connection_settings.rs`: shared presentation/GPU selection rules.
- `src/video_*.rs`, `src/frame_timing.rs`, `src/viewport.rs`: codec inspection,
  decoder surfaces, scheduling, GPU presentation and their retained tests.
- `src/gpu_windows.rs`, `src/media_scheduling.rs`: documented Windows adapters.
- `src/cloudflare_api.rs`, `src/event_log.rs`, `src/connection_log.rs`: bounded
  credential exchange and diagnostics without an account-client dependency.
- `build/windows_resources.rs`: Windows application resources, used at build
  time only. Builds and tests run exclusively in GitHub CI.
- `fixtures/`: immutable synthetic codec parameter sets, never user video.

Moving source is not proof of changed latency or GPU behavior. Preserve the
decoder texture path, release ordering, capture/focus behavior and all codec
capabilities during subsequent cleanup. Legacy protocol framing is audited
separately from Annex B parsing and decoder functionality.
