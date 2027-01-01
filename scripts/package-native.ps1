# Regression fixtures for the two historical archive layouts. Product releases
# use package-next.ps1. Never stage these test files in the release directory.
param([Parameter(Mandatory)][string]$FixtureDirectory)
$ErrorActionPreference = 'Stop'
$taskRoot = Split-Path -Parent $PSScriptRoot
Push-Location $taskRoot
try {
    $taskVersion = (Get-Content VERSION_NEXT -Raw).Trim()
    if ($taskVersion -notmatch '^\d+\.\d+\.\d+(-(next|pre-alpha|alpha|beta|rc)\.[1-9]\d*)?$') { throw 'Invalid VERSION_NEXT' }
    $taskManifestVersion = [regex]::Match((Get-Content client/Cargo.toml -Raw), '(?m)^version = "([^"]+)"\r?$').Groups[1].Value
    if ($taskManifestVersion -ne $taskVersion) { throw 'Native version mismatch' }
    $taskOutput = (Resolve-Path -LiteralPath $FixtureDirectory).Path
    $taskSource = 'client/target/x86_64-pc-windows-msvc/release/evoparseq-client.exe'
    $taskBinary = [IO.File]::ReadAllBytes((Join-Path $taskRoot $taskSource))
    $taskPeOffset = [BitConverter]::ToInt32($taskBinary, 0x3c)
    if ([BitConverter]::ToUInt16($taskBinary, $taskPeOffset + 24 + 68) -ne 2) { throw 'Only the normal Windows GUI executable may be packaged' }
    # Read the documented PE32+ import table, rather than searching incidental strings.
    $taskSectionTable = $taskPeOffset + 24 + [BitConverter]::ToUInt16($taskBinary, $taskPeOffset + 20)
    $taskSectionCount = [BitConverter]::ToUInt16($taskBinary, $taskPeOffset + 6)
    function Convert-TaskRva([uint32]$TaskRva) {
        for ($taskIndex = 0; $taskIndex -lt $taskSectionCount; $taskIndex++) {
            $taskSection = $taskSectionTable + 40 * $taskIndex
            $taskStart = [BitConverter]::ToUInt32($taskBinary, $taskSection + 12)
            $taskSize = [Math]::Max([BitConverter]::ToUInt32($taskBinary, $taskSection + 8), [BitConverter]::ToUInt32($taskBinary, $taskSection + 16))
            if ($TaskRva -ge $taskStart -and $TaskRva -lt $taskStart + $taskSize) {
                return [int]([BitConverter]::ToUInt32($taskBinary, $taskSection + 20) + $TaskRva - $taskStart)
            }
        }
        throw 'Invalid executable import address'
    }
    if ([BitConverter]::ToUInt16($taskBinary, $taskPeOffset + 24) -ne 0x20b) { throw 'Expected a Windows x64 executable' }
    $taskImport = Convert-TaskRva ([BitConverter]::ToUInt32($taskBinary, $taskPeOffset + 24 + 112 + 8))
    while (($taskNameRva = [BitConverter]::ToUInt32($taskBinary, $taskImport + 12)) -ne 0) {
        $taskNameOffset = Convert-TaskRva $taskNameRva
        $taskNameEnd = $taskNameOffset
        while ($taskBinary[$taskNameEnd] -ne 0) { $taskNameEnd++ }
        $taskDll = [Text.Encoding]::ASCII.GetString($taskBinary, $taskNameOffset, $taskNameEnd - $taskNameOffset)
        if ($taskDll -match '^(vcruntime|msvcp|libopus|WebView2Loader).*\.dll$') { throw "External application runtime dependency: $taskDll" }
        $taskImport += 20
    }
    $taskBinaryText = [Text.Encoding]::Latin1.GetString($taskBinary)
    foreach ($taskMarker in @('video-hardware-probe', 'login-audit', 'synthetic-session-value', 'private-password-token-url', 'PARSEC_BUD_DIAGNOSTICS', 'cursor-visibility-trace.json', 'cursor-post-turn-output-flush', 'hid_button_report')) {
        if ($taskBinaryText.Contains($taskMarker)) { throw "Diagnostic marker in normal executable: $taskMarker" }
    }
    $taskExe = Join-Path $taskOutput 'EvoParseq.exe'
    Copy-Item -LiteralPath $taskSource -Destination $taskExe -Force
    $taskStaging = Join-Path $taskOutput ('dist/evoparseq-package-' + [guid]::NewGuid().ToString('N'))
    $taskPackageName = "EvoParseq-v$taskVersion-win64"
    $taskPackage = Join-Path $taskStaging $taskPackageName
    New-Item -ItemType Directory -Path $taskPackage -Force | Out-Null
    Copy-Item -LiteralPath $taskExe -Destination $taskPackage
    foreach ($taskFile in @('README.md','CHANGELOG.md','MIGRATION.md')) { Copy-Item -LiteralPath $taskFile -Destination $taskPackage }
    & (Join-Path $PSScriptRoot 'package-licenses.ps1') -Destination $taskPackage
    Copy-Item vendor/webrtc-util-0.12.0/LICENSE-MIT (Join-Path $taskPackage 'WEBRTC-UTIL-LICENSE-MIT.txt')
    Copy-Item vendor/webrtc-util-0.12.0/LICENSE-APACHE (Join-Path $taskPackage 'WEBRTC-UTIL-LICENSE-APACHE.txt')
    Copy-Item vendor/webrtc-util-0.12.0/LOCAL-CHANGES.md (Join-Path $taskPackage 'WEBRTC-UTIL-LOCAL-CHANGES.md')
    Copy-Item src-native/vendor/webrtc-0.14.0/LICENSE-MIT (Join-Path $taskPackage 'WEBRTC-LICENSE-MIT.txt')
    Copy-Item src-native/vendor/webrtc-0.14.0/LICENSE-APACHE (Join-Path $taskPackage 'WEBRTC-LICENSE-APACHE.txt')
    Copy-Item vendor/dtls-0.13.0/LICENSE-MIT (Join-Path $taskPackage 'DTLS-LICENSE-MIT.txt')
    Copy-Item vendor/dtls-0.13.0/LICENSE-APACHE (Join-Path $taskPackage 'DTLS-LICENSE-APACHE.txt')
    Copy-Item vendor/dtls-0.13.0/EVOPARSEQ.md (Join-Path $taskPackage 'DTLS-LOCAL-CHANGES.md')
    Copy-Item src-native/vendor/webrtc-0.14.0/LOCAL-CHANGES.md (Join-Path $taskPackage 'WEBRTC-LOCAL-CHANGES.md')
    Copy-Item vendor/webrtc-ice-0.14.0/LOCAL-CHANGES.md (Join-Path $taskPackage 'ICE-LOCAL-CHANGES.md')
    Copy-Item vendor/turn-0.11.0/LOCAL-CHANGES.md (Join-Path $taskPackage 'TURN-LOCAL-CHANGES.md')
    Copy-Item src-native/crates/lowlat/vendor/lowlat-client/LICENSE (Join-Path $taskPackage 'LOWLAT-LICENSE.txt')
    Copy-Item src-native/crates/lowlat/vendor/lowlat-client/EVOPARSEQ.md (Join-Path $taskPackage 'LOWLAT-LOCAL-CHANGES.md')
    Copy-Item src-native/crates/lowlat/vendor/lowlat-net/EVOPARSEQ.md (Join-Path $taskPackage 'LOWLAT-NET-LOCAL-CHANGES.md')
    Copy-Item crates/video/LICENSE-lowlat (Join-Path $taskPackage 'GPU-LOWLAT-LICENSE.txt')
    $taskCargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $taskCell = Get-ChildItem -Path (Join-Path $taskCargoHome 'registry/src/*/self_cell-1.3.0') -Directory | Select-Object -First 1
    if (!$taskCell) { throw 'GPU lifetime helper license directory missing' }
    Copy-Item (Join-Path $taskCell.FullName 'LICENSE-APACHE') (Join-Path $taskPackage 'SELF-CELL-LICENSE-APACHE.txt')
    $taskOpus = Get-ChildItem -Path (Join-Path $taskCargoHome 'registry/src/*/libopus_sys-0.3.3') -Directory | Select-Object -First 1
    if (!$taskOpus) { throw 'Bundled Opus license directory missing' }
    Copy-Item (Join-Path $taskOpus.FullName 'LICENSE') (Join-Path $taskPackage 'LIBOPUS-SYS-LICENSE.txt')
    Copy-Item (Join-Path $taskOpus.FullName 'opus/COPYING') (Join-Path $taskPackage 'OPUS-LICENSE.txt')
    $taskSymphonia = Get-ChildItem -Path (Join-Path $taskCargoHome 'registry/src/*/symphonia-core-0.6.1') -Directory | Select-Object -First 1
    if (!$taskSymphonia) { throw 'Symphonia AAC license directory missing' }
    Copy-Item (Join-Path $taskSymphonia.FullName 'LICENSE') (Join-Path $taskPackage 'SYMPHONIA-MPL-2.0.txt')
    'Symphonia 0.6.1 AAC decoder, core, common and metadata: Copyright (c) The Project Symphonia Developers. MPL-2.0. Unmodified open-source dependencies; source: https://github.com/pdeljanov/Symphonia/tree/v0.6.1 and https://crates.io/crates/symphonia-codec-aac/0.6.1 (also symphonia-core, symphonia-common and symphonia-metadata at version 0.6.1). See SYMPHONIA-MPL-2.0.txt. No native Phaze code or libraries are included.' | Set-Content (Join-Path $taskPackage 'SYMPHONIA-NOTICE.txt') -Encoding utf8
    if ((Get-ChildItem -LiteralPath $taskPackage -Filter '*.exe').Count -ne 1) { throw 'Single executable package violated' }
    $taskZip = Join-Path $taskOutput "dist/$taskPackageName.zip"
    Compress-Archive -LiteralPath $taskPackage -DestinationPath $taskZip -Force
    # Legacy ParsecWebTurn updaters recognize this exact asset name. The ZIP
    # carries the identical native executable under the existing shortcut name.
    $taskTransitionName = "ParsecWebTurn-v$taskVersion-win64"
    $taskTransition = Join-Path $taskStaging $taskTransitionName
    New-Item -ItemType Directory -Path $taskTransition | Out-Null
    Get-ChildItem -LiteralPath $taskPackage -File | Where-Object Extension -ne '.exe' | Copy-Item -Destination $taskTransition
    Copy-Item -LiteralPath (Join-Path $taskPackage 'EvoParseq.exe') -Destination (Join-Path $taskTransition 'ParsecWebTurn.exe')
    if ((Get-ChildItem -LiteralPath $taskTransition -Filter '*.exe').Count -ne 1) { throw 'Single executable transition package violated' }
    if ((Get-FileHash (Join-Path $taskTransition 'ParsecWebTurn.exe')).Hash -ne (Get-FileHash $taskExe).Hash) { throw 'Transition executable differs from native build' }
    $taskTransitionZip = Join-Path $taskOutput "dist/$taskTransitionName.zip"
    Compress-Archive -LiteralPath $taskTransition -DestinationPath $taskTransitionZip -Force
    @(
        "$((Get-FileHash $taskExe -Algorithm SHA256).Hash.ToLowerInvariant())  EvoParseq.exe"
        "$((Get-FileHash $taskZip -Algorithm SHA256).Hash.ToLowerInvariant())  $taskPackageName.zip"
        "$((Get-FileHash $taskTransitionZip -Algorithm SHA256).Hash.ToLowerInvariant())  $taskTransitionName.zip"
    ) | Set-Content (Join-Path $taskOutput 'dist/SHA256SUMS.txt') -Encoding ascii
} finally { Pop-Location }
