# Vulkan presentation

The receiver moves compressed access units into the shared bounded queue. The presentation worker handles Wayland input, decode deadlines and Vulkan submission. The lowlat-decode library parses H.264 and HEVC parameters and reference lists. The AV1 Main path uses cros-codecs to parse bitstream syntax. EvoParseq maps the headers, reference slots and tile offsets into Vulkan Video commands and requires VK_KHR_video_decode_av1.

Connection stats distinguish encoder output, split transport and decoder submission. The host can send HEVC slices or AV1 tiles early. The shared receiver reassembles the picture before the Vulkan decoder receives it. A full-picture decode indicator can therefore appear alongside active split transport.

The stream window owns a Wayland subsurface behind the Iced controls. A compositor with wp_viewporter can resize the previous buffer while the swapchain is rebuilt. Pointer coordinates stay in logical units. The Vulkan output uses scaled pixel dimensions when that protocol is available.

Vulkan Video writes device images. The presentation shader samples decoder planes and writes the swapchain image with color conversion, cropping and scaling. This is GPU-resident processing. The application does not read decoded pixels back to the CPU or introduce a decoded-frame staging copy. Driver and compositor copies are unverified.

When decode slots are exhausted the worker waits on the oldest pending fence. It preserves reference frames even when display catch-up skips a presentation. Format changes retire old resources. An outdated swapchain is reconfigured and a lost surface recreated before one retry.

The decode residence measurement runs from submission to observed fence completion and includes polling delay. Present call time measures the application's call, not scanout. CPU and GPU load come from process CPU time and DRM per-client engine counters where available. Shared video engines are not reported as dedicated decoder engines.
