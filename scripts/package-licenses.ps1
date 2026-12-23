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
    if ($PSBoundParameters.ContainsKey('Destination')) {
        Copy-Item -LiteralPath $file.FullName -Destination $Destination
    } else {
        $notice.Component = 'Documentation'
        $notice.Path = $file.FullName
        $notice
    }
}
