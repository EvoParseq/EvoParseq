# Licensing and distribution

EvoParseq's original code uses GNU GPL version 3 only. Read [LICENSE](../LICENSE)
together with the [section 7 GPU permission](../GPU-EXCEPTION.md). The Cargo
identifier records the base license. The separate permission is removable
under section 7. Changes in this revision cover licensing, notices and
distribution. The original MIT terms for earlier portions remain in
[THIRD-PARTY.txt](../THIRD-PARTY.txt). Keep them when redistributing that code.

## Before the first GPL release

1. Confirm authority over first-party changes, including the GPU permission.
   Record contributor approval where needed. Keep third-party licenses and
   change notices for imported code and assets. Check any separately licensed
   contributions before relying on the permission.
2. Review the actual Windows, Linux and Android dependency graphs for the
   target, features and versions shipped. The lockfile inventory also covers
   tooling, optional packages, other targets and both Rubylight driver builds.
   Verify the Android release runtime graph and any required AAR notices.
3. Review the vendor terms for the actual runtime interfaces. Leave NVIDIA
   NVENC, AMD AMF and Intel GPU implementations with the installed drivers.
   The permission does not authorize bundling proprietary runtimes or grant
   third-party codec patents. Evaluate patent obligations separately.
4. Distribute the three top-level files LICENSE, GPU-EXCEPTION.md and
   THIRD-PARTY.txt with each build. Publish readable copies next to the
   portable EXE. Its `--licenses` option also prints all three documents.
   Keep the program-specific notices, driver notices, icon licenses and
   modification history with their respective packages.
5. For each binary, provide equivalent download access at no extra charge
   to its complete Corresponding Source under GPLv3 section 6(d). Link it
   directly beside the binaries. Retain the immutable revision and asset
   hashes. Do not rely on an expiring Actions artifact, a moving branch or
   a bare commit identifier as the public source offer.

## Assembling the source

The Windows client workflow prepares `EvoParseq-project-source.zip` from
the exact build commit. It includes tracked files, patches, scripts and
lockfiles. It is the project portion of the source distribution. For each
release, collect the required external sources too, including the exact Git
revisions, Cargo crates, relevant Gradle sources and modified build inputs.
Preserve the vendor source configuration needed to resolve them, build and
installation instructions and any interface definition or generation files.
Verify that each binary corresponds to the same revision as its source.
Test rebuilding in a clean CI environment. Include Installation Information
where section 6 requires it for a User Product. Never publish private signing
credentials as routine build inputs.

## Reviewing the notice index

* Each registry row identifies a package, version, SHA-256 from the lockfile,
  license expression and the applicable text identifiers. Each identifier
  is the first 16 hexadecimal digits of SHA-256 of the UTF-8 notice after
  normalizing line endings to LF and trimming trailing horizontal whitespace
  and surrounding blank lines. Identical texts are shared. The index is a
  conservative inventory across products, not a list of libraries linked
  into one executable.
* When a package changes, verify the upstream archive against its lockfile
  digest. Inspect Cargo.toml, license files, nested native code and NOTICE
  files. Retain required attributions even for crates without bundled license
  files. Use the upstream project text or the applicable standard terms.
  Retain each applicable text for AND licenses. Where offered, Apache-2.0
  is selected for self_cell, MIT for Rubylight display and the mini-nvcodec
  bindings. Preserve the CDLA-Permissive-2.0 agreement for webpki-roots.
* For Symphonia retain the MPL-2.0 text and the exact unmodified source
  links in the inventory. Make the covered source available, including
  any future modifications. Check secondary-license eligibility on update.
* For a driver upgrade, recheck both upstream driver Cargo.lock files, the
  actual driver licenses, corresponding protocol crates, INF/DLL/CAT digests
  and signature checks. Keep the separately supplied drivers under their
  original terms. No license to the entire upstream application is claimed.
* Keep the indexed local notices synchronized with the original files.
  The offline CI test checks content hashes and registry coverage. It cannot
  establish ownership, prove that all third-party notices have been supplied
  or determine the legal status of a binary combination.
