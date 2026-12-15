# Native session input and image refresh

Windows input now offers Off, Windows absolute, and Windows relative. The
Alluno VHID option is hidden while its signed-driver backend is unresolved;
its platform implementation is retained. Relative input uses foreground-only
Win32 Raw Input and cumulative signed counters, delivered through the existing
authenticated control snapshots to the ordinary Windows input adapter. It does
not require the Alluno HID driver. Games that reject injected Windows input or
require a particular signed driver may still reject this path.

Settings saves a default capture choice (none, mouse, keyboard, both). Session
controls can change it without changing the saved default. Mouse capture confines
the pointer to the stream client area. Relative mode also confines it so camera
motion does not stop at an edge. Keyboard capture forwards Escape, F11 and system
key chords instead of applying the client's local Escape/F11 actions. Windows'
secure attention sequence remains OS-owned. Focus loss, closing and disconnect
release local capture and remote held keys/buttons.

- Ctrl+Shift+G releases capture, preserves Off, and returns relative input to Windows absolute with reset coordinates.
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

The native host previously stopped idle refinement after a small compressed
sample, although a skipped-block predictive frame cannot prove image quality.
It also retained idle input only for immediate-output native encoders, leaving
asynchronous Media Foundation without this path. Refinement now retains the
existing NV12 allocator lease for either kind, waits for pending output before
resubmission, updates timestamps and performs a bounded eight-pass predictive tail.
The final refined image stays on screen. Unconditional periodic and tail-final
IDRs are avoided because a tightly budgeted fresh intra frame can overwrite a
better refined reference. Explicit decoder-recovery and initial keyframes remain.
Existing congestion, encoded frame deadlines, repair/FEC and bitrate limits remain authoritative.

The retained host encoder texture is reused read-only and its single allocator lease remains available for an explicit decoder-recovery request even after the bounded idle tail. There is no additional
decoded-frame copy, CPU readback, media thread or independent refinement timer.
This encoder refinement is additional GPU encoder work, not the application's
Zero copy presentation mode. Image quality and game-specific behavior require
live validation on the target GPU/driver; synthetic CI does not establish them.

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

Windows absolute follows authenticated host cursor visibility, matching the dev adapters' hidden-cursor policy. A hidden host cursor requests relative camera input. A visible cursor restores absolute desktop input with counters reset. Off and host input denial remain authoritative. Explicit Windows relative selection remains manual. Ctrl+Shift+G suspends automatic reacquisition until an input mode is selected again. Cursor visibility is a policy hint rather than proof that an application is a game.

### Cursor-free monitor frames

On supported interactive desktops Windows Graphics Capture disables cursor capture and passes original BGRA textures to the existing GPU NV12 conversion. Its two-buffer pool is drained to the newest frame and its own capture timestamp is used. It requires Windows 10 version 2004 or later. Unsupported or restricted desktops retain Desktop Duplication. That API may already contain an OS-rendered pointer. In that case the host reports it and the client suppresses its additional cursor, leaving one host pointer. The fallback cannot promise a client-only pointer without modifying captured pixels. Neither path adds decoded-frame readback or an application-side decoded-frame copy.
