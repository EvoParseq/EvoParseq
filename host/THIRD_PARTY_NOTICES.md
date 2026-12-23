# Experimental host/client Nostr dependency notices

The manually paired Nostr signaling implementation uses `nostr 0.45.10`
(MIT). Its rust-bitcoin hashing/encoding and secp256k1 dependencies declare
`CC0-1.0` in their published Cargo metadata. The repository records narrowly
versioned license approvals in `deny.toml`, covering:

- bitcoin-consensus-encoding 1.3.0
- bitcoin-internals 0.6.0 and 0.7.0
- bitcoin_hashes 1.2.0
- hex-conservative 1.3.0
- secp256k1 0.30.0
- secp256k1-sys 0.10.1

This does not approve an unspecified future version, disable vulnerability or
source checks, or change the licenses of these components. Published package
metadata and the upstream [rust-bitcoin license](https://github.com/rust-bitcoin/rust-bitcoin/blob/master/LICENSE)
and [Rust secp256k1 license](https://github.com/rust-bitcoin/rust-secp256k1/blob/master/LICENSE)
were checked for this integration. The published `hex-conservative`,
`secp256k1` and `secp256k1-sys` CC0 LICENSE files share SHA-256
`7179683e8000e6bdc9bbc60d85edf0a4ac8e76f951857f54fcb775d5886f1309`.

The following components carry the MIT permission text reproduced below:

- `nostr 0.45.10`: Copyright (c) 2022-2023 Yuki Kishimoto;
  Copyright (c) 2023-present Nostr Dev Kit Developers.
- `faster-hex 2.1.0`: Copyright (c) 2018 Nervos Foundation.
- Optional Windows host NVENC ABI: `mini-nvcodec 0.2.0` and
  `mini-cuda 0.2.2`, MIT option: Copyright (c) 2025 Adrian Eddy.
- NVENC interface declarations: Copyright (c) 2010-2026 NVIDIA Corporation,
  MIT-licensed interface headers (not the proprietary driver implementation).
- Bundled C secp256k1 in `secp256k1-sys`, `depend/secp256k1/COPYING`:
  Copyright (c) 2013 Pieter Wuille.

Optional NVENC loader `libloading 0.9.1` uses the ISC license:

Copyright © 2015, Simonas Kazlauskas

Permission to use, copy, modify, and/or distribute this software for any purpose
with or without fee is hereby granted, provided that the above copyright notice
and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH
REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY
AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT,
INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM
LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR
OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR
PERFORMANCE OF THIS SOFTWARE.

MIT permission and disclaimer (retain the applicable copyright notices above):

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.

## Native client Cloudflare HTTP dependencies

The native client additionally uses the following MIT-licensed components
(choosing MIT where dual/triple licensed). The MIT permission and disclaimer
above apply with these retained copyright notices:

- reqwest 0.12.28: Copyright (c) 2016-2025 Sean McArthur.
- hyper 1.13.1: Copyright (c) 2014-2026 Sean McArthur.
- hyper-util 0.1.22: Copyright (c) 2023-2025 Sean McArthur.
- hyper-rustls 0.27.10: Copyright (c) 2016 Joseph Birr-Pixton <jpixton@gmail.com>.
- http-body 1.1.0 and http-body-util 0.1.5: Copyright (c) 2019-2026 Sean McArthur & Hyper Contributors.
- tower 0.5.3: Copyright (c) 2019 Tower Contributors.
- tower-http 0.6.11: Copyright (c) 2019-2021 Tower Contributors.
- tracing 0.1.44: Copyright (c) 2019 Tokio Contributors.
- base64 0.23.1: Copyright (c) 2025 Alice Maz, Marshall Pierce.

## Rubylight 7.9.6 display and virtual HID

The host links the two Rust driver protocol crates. The optional MSI payloads contain the unchanged signed driver packages from [Rubylight v7.9.6](https://github.com/RamazanKara/Rubylight/releases/tag/v7.9.6). The display package is used under the MIT option. The gamepad package supplies keyboard, mouse and gamepad HID endpoints. The Rubylight host is not included.

MIT License

Copyright (c) 2026 unom - Enrico Bühler

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

MIT License

Copyright (c) 2026 Chase Payne (Nonary/libvirtualgamepad)
Copyright (c) 2026 Ramazan Kara and contributors (Rubylight UMDF driver port)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

## Classical signaling

HPKE 0.15.2 (MIT or Apache-2.0; MIT selected): Copyright (c) 2020 Michael Rosenberg.
The MIT permission and disclaimer reproduced above apply. HPKE and the newly
used RustCrypto P-384/ECDSA/HKDF/SHA-384 components are Rust implementations;
their upstream license files remain in the Cargo source distribution. The HPKE
upstream documents no paid crate audit, with an earlier internal review of version 0.8.

## Native AMD/Intel encoder API declarations

AMF v1.5.2 API headers, copyright (c) 2016 Advanced Micro Devices, Inc.
All rights reserved. Intel libvpl v2.16.0 API headers, copyright (c) 2020
Intel Corporation. Both use the MIT permission and disclaimer reproduced
above. Exact upstream licenses are retained in
`crates/native-encode-sys/vendor/amf/LICENSE.txt` and
`crates/native-encode-sys/vendor/vpl/LICENSE` in the source distribution.
Only API declarations are used; no AMD/Intel SDK implementation or FFmpeg
library is compiled or bundled. Vendor driver/dispatcher DLLs are separate
runtime prerequisites. AMD's standards notice does not grant codec patent
licenses. Bindgen 0.72.1 (BSD-3-Clause) is a CI build tool, not a runtime library.
