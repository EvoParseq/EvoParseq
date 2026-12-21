# Native session input and image refresh

Off, HID absolute and HID relative use authenticated control snapshots. Both active modes require the signed Rubylight HID driver. The host opens the keyboard and mouse only for an authorized input session. The client uses foreground Raw Input for camera movement. Relative movement and explicit button edges are separate HID reports. Driver absence is reported as an input failure.

Settings saves a default capture choice (none, mouse, keyboard, both). Session
controls can change it without changing the saved default. Mouse capture confines
the hidden camera pointer to the stream client area. A visible Absolute pointer is free except during a drag. Relative mode also confines it so camera
motion does not stop at an edge. Keyboard capture forwards Escape, F11 and system
key chords instead of applying the client's local Escape/F11 actions. Windows'
secure attention sequence remains OS-owned. Focus loss, closing and disconnect
release local capture and remote held keys/buttons.

- Ctrl+Shift+G toggles HID absolute and HID relative. Leaving relative releases capture. Clicking the video resumes the keyboard and controller while keeping the pointer free in Absolute mode. Returning by shortcut restores saved capture. Off and host input denial remain authoritative.
- Ctrl+Shift+H completely hides/restores both overlay windows.
- Ctrl+Shift+O retains the existing compact/expanded overlay control.

Settings can start sessions with the overlay completely hidden. This is separate
from its compact, draggable form.

Custom OS cursors use a bounded, lossless cursor channel inside the same DTLS
session, with hotspot, premultiplied BGRA and exact monochrome AND/XOR masks.
Only the latest image is retained; fragments are acknowledged and retried,
bounded to 256x256 pixels, and use the existing sender pacer. Cursor transfer
does not read decoded video or create a video-processing pass. Unavailable or
oversized images retain the standard cursor fallback. A cursor drawn directly
by a game into its framebuffer is part of the captured video, not a separate
Windows cursor. These APIs cannot reconstruct a game cursor absent from both
the OS cursor and captured framebuffer. Animated OS cursors are sampled at the
existing control cadence, not at a promised display refresh rate.

The removed Virtual 720p display value is rejected by session validation and has
no host creation branch. Old client profiles migrate that saved value to Virtual
stream size. Display values keep stable explicit identifiers for Automatic,
Virtual stream size and Physical. No 720p cap remains in VDD creation/update.

The host pairing window accepts up to six unique, explicitly permitted client
keys, one per line. Each retains its P-384 authentication pins. The existing
single session loop pins its admitted client for the whole connection and
publishes busy presence to all permitted clients; another paired client cannot
take over an active connection. Saving the list replaces the authorization list.

## Static image refinement and Phaze comparison

The inspected `dev` Phaze adapter implements bounded FEC, packet ordering and
decoder/reference recovery. These protect compressed delivery, but the client
source does not expose the closed host's encoder quantization or idle-refresh
policy. Absence of artifacts there is not proof of a specific encoder algorithm.

The host does not synthesize unchanged frames or run an idle-quality refinement tail. The original NV12 surface lease is retained only for an explicit decoder-recovery keyframe when the desktop has not changed. This does not copy the surface. Existing encoded-frame deadlines, repair/FEC and bitrate limits remain authoritative.

## Documented Windows contracts

- [Raw Input](https://learn.microsoft.com/en-us/windows/win32/inputdev/about-raw-input)
  and [WM_INPUT cleanup](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-input).
- [Using cursors](https://learn.microsoft.com/en-us/windows/win32/menurc/using-cursors),
  [GetIconInfo ownership](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-geticoninfo)
  and [CreateIconIndirect](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-createiconindirect).
- [ClipCursor](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-clipcursor)
  and [LowLevelKeyboardProc](https://learn.microsoft.com/en-us/windows/win32/winmsg/lowlevelkeyboardproc).

These are platform APIs, not W3C/IETF protocols.

### Host-guided mouse transitions

HID absolute follows authenticated host cursor visibility, matching the dev adapters' hidden-cursor policy. A hidden host cursor requests relative camera input. A visible cursor restores absolute desktop input with counters reset. Off and host input denial remain authoritative. Explicit HID relative selection remains manual. Ctrl+Shift+G selects relative explicitly when switching back by keyboard. Cursor visibility is a policy hint rather than proof that an application is a game.

### Cursor-free monitor frames

Desktop Duplication remains primary. If it reports embedded cursor pixels, supported interactive desktops can switch to Windows Graphics Capture with cursor capture disabled. This and passes original BGRA textures to the existing GPU NV12 conversion. Its two-buffer pool is drained to the newest frame and its own capture timestamp is used. It requires Windows 10 version 2004 or later. Unsupported or restricted desktops retain Desktop Duplication. That API may already contain an OS-rendered pointer. In that case the host reports it and the client suppresses its additional cursor, leaving one host pointer. The fallback cannot promise a client-only pointer without modifying captured pixels. Neither path adds decoded-frame readback or an application-side decoded-frame copy.
