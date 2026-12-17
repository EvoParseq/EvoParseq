# EvoParseq common core

Shared protocol, authenticated discovery, ICE/DTLS connectivity, bounded media
transport, session policy and control models. The client and host consume this
crate directly; neither application depends on the other's executable package.

The default graph is receiver-capable and has no host capture implementation,
vendor encoder ABI or Rubylight device dependency. `host-capture` enables the
Windows capture/session entry point. `devices`, `nvenc` and `native-encoders`
enable the existing host adapters and imply `host-capture`.

These are compile-time boundaries, not runtime switches. The host enables its
adapters explicitly; the client leaves them disabled. No transport timing,
wire/storage format, resource ownership or pixel path changes are introduced by
this extraction. The repository workspace contains shared libraries only and
uses the root Cargo.lock. Client and host explicitly own separate workspaces
and locks: a workspace-wide library check cannot enable adapters in a product.

GitHub CI checks/tests both receiver-only and host-adapter configurations, then
checks the resolved production dependency graph for each executable. Builds and
compilation-requiring tests must not run locally.
