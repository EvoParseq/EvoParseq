param(
  [Parameter(Mandatory)][string]$Wix,
  [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
  [Parameter(Mandatory)][string]$Output
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $root 'host/target/x86_64-pc-windows-msvc/release'
foreach ($name in 'evoparseq-host.exe','evoparseq-host-tray.exe') {
  if (-not (Test-Path -LiteralPath (Join-Path $bin $name) -PathType Leaf)) { throw "Missing release binary: $name" }
}
& $Wix build (Join-Path $root 'host/installer/host.wxs') -arch x64 -ext WixToolset.UI.wixext/7.0.1 -d "ProductVersion=$Version" -d "BinDir=$bin" -d "SourceDir=$root" -d "LicenseRtf=$(Join-Path $root 'host/installer/license.rtf')" -o $Output
if ($LASTEXITCODE -ne 0) { throw 'MSI packaging/validation failed' }
