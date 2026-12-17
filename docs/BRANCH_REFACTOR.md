# EvoParseq branch refactor

Scope confirmed by the maintainer: Windows EvoParseq client and host are the
products on this branch. Retain reusable Linux/Android media and platform
adapters for later ports; their earlier account/protocol applications are not
products of this branch. Other branches/releases are unchanged.

## Baseline and acceptance

Baseline `5b95fab6d67e7db4e6239fff0c66b7a8bc864376`: 25 successful GitHub checks,
136 host tests, 114 client tests, Sonar new-code coverage 84.5% with an 80%
threshold. The GitHub-built host passed a three-frame Radeon 780M AMF smoke
test. This does not establish sustained throughput or Intel hardware execution.

Preserve these implemented behaviors and their meaningful regression tests:

| Boundary | Required behavior |
| --- | --- |
| Pairing/security | Independent protected identities, permitted-client policy, authenticated signaling and pinned transport |
| Connectivity | Nostr discovery/replay checks, unified direct preference and client Cloudflare TURN UDP/TCP/TLS fallback |
| Video | D3D11 capture/conversion, NVENC/AMF/Quick Sync, original decoder surfaces, codec parsing and recovery |
| Audio | AAC/PCM, WASAPI and common capture timestamps/A/V scheduling |
| Input | Absolute/relative/HID, focus-loss releases, cursor styles and coordinates |
| Display | Rubylight ownership/cleanup, physical/virtual selection, live configuration and reconnect GPU choice |
| UI/storage | Iced themes/overlay, window geometry/resize/restore, saved defaults, host book and protected credentials |
| Diagnostics | Real measurements, existing event identifiers, bounds and secret redaction |

Protocol, timing, wire formats and pixel paths are not redesigned as a side
effect of cleanup. Historical names in persisted identifiers, upstream package
names/licenses and provenance references are not evidence of an unused runtime.

## Steps

1. Move shared media/platform source out of the former application's source
   tree. Keep implementations and ownership semantics unchanged. Update every
   consumer and synthetic fixture path, preserving coverage on relocated code.
2. Isolate common EvoParseq protocol/session services from the host executable
   and make host-only backend dependencies explicit.
3. Retain reusable platform/codec adapters, then remove obsolete application
   entry points, authentication/protocol adapters, build products and dependencies.
4. Align CI, packaging and documentation with the actual products. Preserve
   functional tests and measured coverage; obsolete-product tests are not a
   substitute for tests of the current application.
5. Inspect the final source/dependency graph, review the diff, run required
   GitHub checks and verify matching artifacts. Keep PR #68 open and non-draft;
   no merge/release is part of this refactor.

No local compilation or local build cache creation is permitted. No coverage
threshold reduction, production-source analysis exclusion, warning suppression
or disabled required check is an acceptable shortcut.

## Implementation progress

The shared source extraction and common-core split are implemented. The client
and host no longer import source or package manifests from `src-native`.
Standard connectivity/security patches now live in `vendor/`; optional GPU
codec capabilities live in `crates/video`, with original licenses and package
identities retained. The ICE socket adapter lives in `crates/socket-qos`.
These relocations preserve implementation text and do not establish a speedup.

The root README and client/host setup guides now describe the independent
Windows products, public-key pairing, client-controlled settings and CI-only
builds. They separate implemented behavior from future codecs and hardware validation. Windows service hosting is documented in `host/README.md`.

Application retirement and final packaging cleanup remain a separate step:
the earlier application trees still support retained platform-validation
fixtures during extraction. Their presence is not a claim that those apps are
products of this branch. Complete the platform/backend boundary before deleting
source needed by future ports; then verify the final resolved product graphs
and measured Sonar gate. Do not mark the entire refactor finished based only on
successful documentation or relocation checks.

The compressed-video queue's optional drop-newest policy and its tests now
use transport-independent names. Queue bounds, frame ownership, default
recovery and watchdog behavior are unchanged. The overflow event name remains
`video_queue_overflow_drop`; its descriptive reason is now
`compressed_queue_full_drop_newest`.

The current client's CI builds/tests the Iced product and retains optional
GPU decoder contract tests. It no longer packages the earlier Windows account
application or its migration alias. Other retained backend validation remains
until the platform extraction is complete.

At `5d8a93f`, GitHub ran 136 host-feature core tests and 115 receiver-only core
tests successfully. The thin host then identified a hex-fixture ownership
error: the integration test still belonged to the executable after its helper
dependency moved to the core. The fixture is moved intact to the core tests;
this is not a disabled test. Final-head CI/Sonar validation remains required.

The shared Annex B inspector now contains codec syntax/statistics only. The
old application's metadata parser and its four regression tests are isolated
in that application's source; they are not compiled into the independent
client. A new codec-only regression verifies observed keyframe/statistics
behavior and the absence of transport-specific metadata fields. Existing
H.264/HEVC geometry, parameter-cache, format and recovery tests remain.
This temporary fixture adapter is retired with the old applications; it is not
a compatibility mode of the EvoParseq product or a new protocol layer.

At `4579528`, all build/test jobs passed, including the independent client and
host. Matching GitHub artifacts passed archive-digest/source association and
offline version checks. Sonar reported 61.2% new coverage: relocated DTLS source
had only 7.5% measured coverage because its explicit measurement ran only the
EvoParseq-specific test filter. The complete existing DTLS suite is restored to
that measurement, through the locked core graph and its correct fixture cwd.
No coverage threshold or analyzed production-source scope is reduced.

Seven new security findings identify missing ancestor Cargo.lock files after
library extraction. Shared libraries now belong to a real root workspace with
one canonical lock. Product manifests explicitly own independent workspaces;
metadata confirms client core features remain empty and host core features are
`devices,host-capture,native-encoders,nvenc`. Their production lockfiles are
unchanged. Cargo workspace membership exclusions do not exclude Sonar source.

The retained Vulkan backend no longer returns an Eframe type from device
creation or names the application's concrete Playback type in GPU backlog
registration. The presentation adapter transfers the same four initial opaque
handles. A static Backlog interface delegates to the existing bounded queue and
single coalesced wakeup; a hardware-free regression checks pending/ready/retired
wakeup behavior. No pixels, GPU commands, timeline checks or buffers change.

The shared-library root is the actual Cargo workspace used by library CI;
member-local lockfiles are superseded by its canonical lock. Independent
products/fixtures and upstream package roots have explicit membership bounds.
Metadata validation creates no local target directory. The offline retained
platform fixture includes the root manifests and vendors both locked graphs.
The product graph guard now rejects multi-member product workspaces as well
as leaked host features, with a dedicated malformed-membership regression.

The SDK ABI generator remains a separate locked dependency rather than a
primary handwritten-library Clippy target. Its Rust declarations are generated
unchanged from pinned vendor headers. The host job explicitly runs all generated
ABI layout tests; the handwritten encoder facade retains strict Clippy and its
fake-driver regressions. No new lint allowance or Sonar exclusion is added.

Earlier Windows/Linux/Android README entry points are explicitly marked as
historical extraction references and link to the current Windows setup. Their
retained backend descriptions do not advertise old applications or protocols as
products of this branch.
