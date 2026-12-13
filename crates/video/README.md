# Optional GPU decoder backends

Retained Rust D3D11/vendor decoder and presentation capabilities, including
HEVC Main10/range-extension surface handling and optional GPU processing.
This crate is not currently enabled by the independent Iced client and is not
a host encoder. Its presence does not advertise an EvoParseq HEVC stream mode.

The `lowlat-decode`, `lowlat-drivers`, `lowlat-common` and transitive
`lowlat-core` package identities
refer to pinned upstream codec/driver code. They do not bring the lowlat
client, host, transport or account runtime. Preserve upstream license notices
and the documented original-surface lifetime behavior.

GitHub CI retains the synthetic format, decoder selection, surface ownership
and optional Intel processing contract tests. Hardware execution still requires
validation on supported devices. Builds and compiled tests run in CI only.
