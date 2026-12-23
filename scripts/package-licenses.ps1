# Both Windows ZIPs and the MSI must ship the same notices. Without a
# destination return MSI File records for the existing Documentation component.
param([string]$Destination)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$notices = @(
    @{Id='License'; Name='LICENSE'},
    @{Id='GpuPermission'; Name='GPUPERM.MD|GPU-EXCEPTION.md'},
    @{Id='Dependencies'; Name='THIRDP.TXT|THIRD-PARTY.txt'}
)
foreach ($notice in $notices) {
    $filename = $notice.Name.Split('|')[-1]
    $file = Get-Item -LiteralPath (Join-Path $root $filename)
    if ($file.Length -eq 0) { throw "Empty license file: $filename" }
    $notice.Component = 'Documentation'
    $notice.Path = $file.FullName
}

if ($PSBoundParameters.ContainsKey('Destination')) {
    if (-not (Test-Path -LiteralPath $Destination -PathType Container)) {
        throw "License destination must be an existing directory: $Destination"
    }
    foreach ($notice in $notices) {
        Copy-Item -LiteralPath $notice.Path -Destination $Destination
    }
} else {
    $notices
}
