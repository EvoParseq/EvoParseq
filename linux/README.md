# EvoParseq for Linux

The Flatpak is a Wayland client for a paired EvoParseq host. The executable uses the Windows client's Iced views and shared Rust settings, signaling, session and input models. Linux supplies the window, storage, clipboard, controller, audio and presentation adapters. No host is installed.

## Requirements

- A Wayland desktop with a Secret portal and PipeWire.
- A Vulkan Video device supporting the selected H.264 or HEVC profile and the required presentation formats. Select SDR. This backend does not implement AV1, HDR output or EvoHEVC.
- Pointer constraints and the relative pointer protocol for relative mouse mode. The compositor controls shortcut inhibition and top-level placement.

## Checks

GitHub Actions runs the desktop and Vulkan contract tests, starts a disposable Mutter compositor for the session window and builds the offline Flatpak. See [video path](VIDEO_PATH.md) and [validation](AUDIT.md).
