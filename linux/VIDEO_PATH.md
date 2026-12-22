# Vulkan presentation

The receiver moves compressed access units into the shared bounded queue. The presentation worker handles Wayland input, decode deadlines and Vulkan submission. The lowlat-decode library parses H.264 and HEVC parameters and reference lists. It is not a network transport.

Vulkan Video writes device images. The presentation shader samples decoder planes and writes the swapchain image with color conversion, cropping and scaling. This is GPU-resident processing. The application does not read decoded pixels back to the CPU or introduce a decoded-frame staging copy. Driver and compositor copies are unverified.

When decode slots are exhausted the worker waits on the oldest pending fence. It preserves reference frames even when display catch-up skips a presentation. Format changes retire old resources. An outdated swapchain is reconfigured and a lost surface recreated before one retry.
