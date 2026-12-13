# Shared Rust media and platform source

Canonical reusable media and platform implementations. The independent Windows
products compile the modules they use; optional codec/platform helpers are
retained for future ports without adding their dependencies to either product.
Modules are compiled in their consumer's existing namespace; this relocation
does not add an abstraction, event queue, buffer, thread or runtime dependency.

- `src/connection_settings.rs`: shared presentation/GPU selection rules.
- `src/video_*.rs`, `src/frame_timing.rs`, `src/viewport.rs`: codec inspection,
  decoder surfaces, scheduling, GPU presentation and their retained tests.
- `src/audio_*.rs`: retained audio layout, bounded callback/recovery and raw
  Opus codec helpers for platform backends. The current EvoParseq wire codec
  remains AAC/PCM; retaining Opus code does not negotiate an Opus session.
- `src/video_format.rs`, `src/cursor_pixels.rs`: reusable format and cursor models.
- `src/gpu_windows.rs`, `src/media_scheduling.rs`: documented Windows adapters.
- `src/cloudflare_api.rs`, `src/event_log.rs`, `src/connection_log.rs`: bounded
  credential exchange and diagnostics without an account-client dependency.
- `build/windows_resources.rs`: Windows application resources, used at build
  time only. Builds and tests run exclusively in GitHub CI.
- `fixtures/`: immutable synthetic codec parameter sets, never user video.

Moving source is not proof of changed latency or GPU behavior. Preserve the
decoder texture path, release ordering, capture/focus behavior and all codec
capabilities during subsequent cleanup. `video_stream.rs` handles codec syntax
only; the earlier application fixtures keep their metadata adapter in their
own source tree until retirement. The product imports no such adapter.
