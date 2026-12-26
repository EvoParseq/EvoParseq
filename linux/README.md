# EvoParseq for Linux

The Flatpak is a Wayland client for a paired EvoParseq host. The executable uses the Windows client's Iced views and shared Rust settings, signaling, session and input models. Linux supplies the window, storage, clipboard, controller, audio and presentation adapters. No host is installed.

## Requirements

- A Wayland desktop with a Secret portal and PipeWire.
- A Vulkan Video driver that exposes the selected codec and image formats. Choose H.264 or HEVC on GPUs without AV1 Main decoding. For HDR, enable HDR on the desktop and use a 10-bit HEVC or AV1 stream with an HDR10-capable display and compositor. The client requires an HDR10 swapchain and offers no software decoder or EvoHEVC mode.
- Pointer constraints and the relative pointer protocol for relative mouse mode. The compositor controls shortcut inhibition and top-level placement.

## Wi-Fi background scans

In **Settings → Network**, enable **Pause background Wi-Fi scans during streaming** and save before connecting. The option is off by default. The direct method requires a running wpa_supplicant with a per-network `simple` policy and permission to read and update it over D-Bus. Flatpak requests access to wpa_supplicant and NetworkManager. EvoParseq never prompts for root or changes system permissions.

The client uses the authenticated stream's local address to select a Wi-Fi adapter. With Ethernet, an ambiguous route, an unsupported policy or denied access, streaming continues without changing the radio settings. Pausing background scans may delay roaming. Manual scans, other applications and firmware can still initiate scans.

An unprivileged helper restores the previous value on disconnect, network change or client crash. If both processes stop, the next launch checks the saved undo record against the same bus, service and network object. Recovery requires continued D-Bus access and leaves externally changed policies alone. With logging enabled, look for `linux_wifi_guard` and `paused` to confirm that the service accepted the change.

When direct access is unavailable, the switch can offer a NetworkManager reconnect instead. Enable it explicitly on the supported Wi-Fi connection. This interrupts connectivity for all applications before and after the stream. The helper reuses the active WPA-PSK or SAE key in memory, pins a volatile profile to the current access point and requests activation of the unchanged original profile on exit. NetworkManager removes the temporary connection if its D-Bus client disappears. If the helper itself is killed, reconnecting then depends on normal system autoconnect. Ethernet, concurrent routes, enterprise authentication and unavailable saved keys skip this option.

For NetworkManager, `linux_wifi_guard` logs `network_manager_pinned` after activation. On exit, `network_manager_restored` confirms the original profile is active on that device after the helper requested restoration. `network_manager_original_already_active` means it was already back. Other outcomes distinguish a different selection, no active connection, missing confirmation and restoration errors.

With diagnostics enabled at guard launch, the independent helper appends each result directly to the existing client log. Check for records after `application_stopped` when closing the UI during a stream. `location_paused` confirms the GNOME key was read back as disabled. `location_paused_and_restored` confirms it was enabled again. Neither event establishes that every Wi-Fi scan was suppressed. Logging is best effort if storage fails or the helper itself is terminated.

The single **Reduce background scans while streaming over Wi-Fi** switch requires a new opt-in after upgrading from Wi-Fi-only builds. It is enabled when at least one control is available. The two status lines describe Wi-Fi scan control and GNOME location control separately. A Wi-Fi session can use either or both. The helper verifies the applied Wi-Fi configuration. Location control requires GNOME/Zorin, an available GeoClue service, a dconf writer and an explicit boolean value for `/org/gnome/system/location/enabled`. The helper reads back that key and never requests coordinates. Flatpak's dconf permissions cover more settings than this key. No host command execution, administrator rights or separate installation are required.

The pause affects all apps in your desktop session. If the setting was already off it stays off. After a client crash the independent helper restores the previous value. The next launch checks for pending restoration if the helper also exited unexpectedly. If the user database has changed since the pause, automatic restoration conservatively leaves location off. An interrupted write without a verified undo record leaves the current value untouched and reports `location_restore_skipped_unverified_write` when logging is enabled. Other scan sources can remain active.

## Gamepads

Connect the USB receiver before opening a session. For a controller with multiple modes, use its PC gamepad mode. Enable input on the host and focus the stream window. Check **Connection stats → Gamepads** to see how many controllers the client is forwarding.

The Flatpak requests the [input device permission](https://docs.flatpak.org/en/latest/sandbox-permissions.html#device-access). It requires Flatpak 1.15.6 or newer. Use a recent stable release such as 1.16. Check the installed version and permissions with

```sh
flatpak --version
flatpak info --show-permissions io.github.vampywiz17.EvoParseq
```

Look for `input` in the `devices` list. On Flatpak 1.14, `devices=dri;` gives the client graphics access only. Update Flatpak using your distribution's supported packages, reinstall the bundle and check again. The package does not request unrestricted device access.

If the pad still fails, enable logging and reconnect. The `controller_sandbox` event reports the Flatpak version and declared input access. In `controller_discovery`, compare the joystick, mapped controller and opened controller counts. The `linux_session_sample` event reports host negotiation, focus and active pads. These events omit button and axis values.

The fields `input_permission`, `pad_negotiated` and `pad_active` are tri-state. True and false indicate a reported decision. Null indicates missing information, including an unreadable permission record or a host status packet that omits its optional gamepad capability. The client only forwards input with explicit host permission and focus.

## Checks

GitHub Actions runs the desktop and Vulkan contract tests, starts a disposable Mutter compositor for the session window and builds the offline Flatpak. See [video path](VIDEO_PATH.md) and [validation](AUDIT.md).
