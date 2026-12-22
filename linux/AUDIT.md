# Linux validation

GitHub CI checks the shared Iced views, compressed queues, codec fixtures, Vulkan synchronization and synthetic plane sampling. The isolated Wayland test creates the production session window under Mutter and exercises fullscreen, overlay and stop requests. GPU readback in offline fixtures uses generated samples only.

Before release, validate on real hardware with a paired host. Check input release on focus loss and device removal, pointer lock and shortcuts, explicit paste and clipboard permissions, controller disconnect, PipeWire playback, resolution changes, cancellation and reconnection. Compare the desktop and overlay with Windows at matching scale. Measure frame pacing and input latency on each supported GPU. Software Vulkan checks cannot establish hardware decoding, compositor behavior or end-to-end latency.
