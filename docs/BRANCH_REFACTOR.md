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
| Display | Alluno ownership/cleanup, physical/virtual selection, live configuration and reconnect GPU choice |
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
