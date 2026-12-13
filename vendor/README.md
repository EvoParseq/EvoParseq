# Retained upstream source

These reviewed libraries serve the independent EvoParseq products or retained
codec backends. Package names and original license notices identify upstream
work; they are not product protocol choices.

- `webrtc-ice-0.14.0`, `webrtc-util-0.12.0`, `turn-0.11.0`: standard ICE,
  STUN/TURN connectivity and bounded transport support. The independent client
  does not depend on the full `webrtc` streaming application stack.
- `dtls-0.13.0`: DTLS transport with the explicitly selected classical
  EvoParseq security profile. Keep its regression tests, extensions and notices.
- `lowlat-drivers`: optional GPU codec/driver bindings retained by
  `crates/video`. This is not a lowlat/BUD network implementation and is not
  linked into the current Iced client or host products.

Local modifications and upstream attribution are documented in each package.
Do not rename upstream identities/licenses to imply original authorship.
Generated offline dependency mirrors belong in a separate CI staging directory,
not over this tracked source tree.
