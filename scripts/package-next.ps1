param([Parameter(Mandatory)][ValidateSet('Client','Host')][string]$Component)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Native release packaging runs only in GitHub Windows CI' }
$root = Split-Path $PSScriptRoot -Parent
$version = (Get-Content (Join-Path $root 'VERSION_NEXT') -Raw).Trim()
if ($version -notmatch '^\d+\.\d+\.\d+(-(next|pre-alpha|alpha|beta|rc)\.[1-9]\d*)?$') { throw 'Invalid native product version' }
foreach ($product in @('client','host')) {
  $manifest = Get-Content (Join-Path $root "$product/Cargo.toml") -Raw
  if ($manifest -notmatch ('(?m)^version = "'+[regex]::Escape($version)+'"\r?$')) { throw "$product version differs from VERSION_NEXT" }
}
$directory = Join-Path $root 'dist/next-release'
[IO.Directory]::CreateDirectory($directory) | Out-Null
$notes = Get-Content (Join-Path $root 'CHANGELOG_NEXT.md') -Raw
if (-not $notes.Contains($version)) { throw 'Missing versioned native changelog' }
$tag = if ($version.Contains('-next.')) { 'next-v'+$version } else { 'v'+$version }
$notes = ($notes -split '(?m)(?<=\n)(?=EvoParseq (?:Next .+ )?\d+\.\d+\.\d+)', 2)[0].Trim()
[IO.File]::WriteAllText((Join-Path $directory 'RELEASE_NOTES.md'), "<!-- evoparseq-native-release:1 -->"+[Environment]::NewLine+$notes)
$asset = "EvoParseq-$Component-v$version-win64"+$(if ($Component -eq 'Client') {'.zip'} else {'.msi'})
$target = Join-Path $directory $asset
if ($Component -eq 'Client') {
  $source = Join-Path $root 'dist/experimental-client'
  Copy-Item (Join-Path $root 'CHANGELOG_NEXT.md') $source
  foreach ($notice in 'LICENSE','GPU-EXCEPTION.md','THIRD-PARTY.txt') {
    Copy-Item (Join-Path $root $notice) $source
  }
  Compress-Archive -Path (Join-Path $source '*') -DestinationPath $target
} else {
  Copy-Item (Join-Path $root 'host/EvoParseqHost-win64.msi') $target
}
$hash = Get-FileHash -LiteralPath $target -Algorithm SHA256
[IO.File]::WriteAllText((Join-Path $directory "$Component-SHA256.txt"), $hash.Hash.ToLowerInvariant()+"  "+$asset+[Environment]::NewLine)
$sha = git -C $root rev-parse HEAD
if ($LASTEXITCODE -ne 0) { throw 'Release source lookup failed' }
@{product='evoparseq-native';version=$version;tag=$tag;prerelease=$version.Contains('-');component=$Component;asset=$asset;sha256=$hash.Hash.ToLowerInvariant();source=$sha;automaticInstall=$false} | ConvertTo-Json | Set-Content (Join-Path $directory "$Component-RELEASE.json") -Encoding utf8
Write-Output "Prepared $asset for $tag; publication remains manual."
