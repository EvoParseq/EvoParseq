param(
  [Parameter(Mandatory)][ValidateRange(1,21844)][int]$BuildNumber
)
# Destructive lifecycle tests run only on a disposable GitHub Windows runner.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Disposable GitHub Windows runner required' }
$root = Split-Path $PSScriptRoot -Parent
$hostProfilePath = Join-Path $env:ProgramData 'EvoParseqHost'
$program = Join-Path $env:ProgramFiles 'EvoParseqHost'
$hostExe = Join-Path $root 'host/target/x86_64-pc-windows-msvc/release/evoparseq-host.exe'
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
if ((Get-Service EvoParseqHost -ErrorAction SilentlyContinue) -or (Test-Path $hostProfilePath) -or (Test-Path $program)) { throw 'Expected a clean disposable runner' }
function Install-Msi([string]$Path, [string]$Mode, [int]$Expected = 0) {
  $log = [IO.Path]::ChangeExtension($Path, "$Mode.log")
  $start = [Diagnostics.ProcessStartInfo]::new('msiexec.exe')
  $start.UseShellExecute = $false
  $start.CreateNoWindow = $true
  foreach ($arg in @("/$Mode",$Path,'/qn','/norestart','/L*v',$log)) { $start.ArgumentList.Add($arg) }
  $process = [Diagnostics.Process]::Start($start)
  if (-not $process.WaitForExit(120000)) { throw 'MSI lifecycle timed out' }
  if ($Expected -eq 1603 -and -not (Select-String -LiteralPath $log -SimpleMatch 'CustomAction TestFailure returned actual error code 1' -Quiet)) {
    Get-Content -LiteralPath $log -Tail 160
    throw 'The test MSI failed before reaching its controlled rollback hook'
  }
  if ($process.ExitCode -ne $Expected) {
    Get-Content -LiteralPath $log -Tail 100
    throw "MSI $Mode returned $($process.ExitCode), expected $Expected"
  }
}
function Assert-Installed([switch]$LegacyFeatures) {
  foreach ($line in Get-Content (Join-Path $root 'host/drivers.sha256')) {
    $name,$hash=$line.Split(' ')
    if ((Get-FileHash (Join-Path $program $name)).Hash -ne $hash) { throw "Driver payload mismatch: $name" }
  }
  (Get-Service EvoParseqHost).WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
  foreach ($name in 'evoparseq-host.exe','evoparseq-host-tray.exe') {
    if ((Get-FileHash (Join-Path $program $name)).Hash -ne (Get-FileHash (Join-Path $root "host/target/x86_64-pc-windows-msvc/release/$name")).Hash) { throw 'Installed binary differs from the CI release build' }
  }
  $registration = @(Get-ChildItem 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall' | Get-ItemProperty | Where-Object DisplayName -eq 'EvoParseq Host')
  if ($registration.Count -ne 1) { throw 'Expected one Windows Installed apps entry' }
  $msi = New-Object -ComObject WindowsInstaller.Installer
  try {
    $product = [string]$registration[0].PSChildName
    # Use indexed COM properties explicitly. PowerShell's synthetic Count can
    # describe the COM wrapper instead of the published feature list.
    $get = [Reflection.BindingFlags]::GetProperty
    $type = $msi.GetType()
    $features = $type.InvokeMember('Features',$get,$null,$msi,@($product))
    try {
      $count = $features.GetType().InvokeMember('Count',$get,$null,$features,$null)
      $expectedCount = if ($LegacyFeatures) { 3 } else { 1 }
      $state = $type.InvokeMember('FeatureState',$get,$null,$msi,@($product,'HostFeature'))
      if ($count -ne $expectedCount -or $state -ne 3) { throw "Expected $expectedCount features with local HostFeature, got count=$count state=$state" }
      foreach ($component in @(
        @('VDisplay','{F4C4D423-7B7B-4A99-9421-61F9B47F0182}','rubylight_vdisplay.inf'),
        @('VInput','{2491F6EC-CCF0-4D05-BDAA-D6365C9129A2}','rubylight_vgamepad.inf')
      )) {
        if ($LegacyFeatures -and $type.InvokeMember('FeatureState',$get,$null,$msi,@($product,$component[0])) -ne 3) { throw 'Legacy driver feature not installed' }
        # The MSI declares the INF file as the key path of each driver component.
        $path = $type.InvokeMember('ComponentPath',$get,$null,$msi,@($product,$component[1]))
        if ($path -ine (Join-Path $program $component[2])) { throw "Wrong registered driver key path: $path" }
      }
    } finally { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($features) }
  } finally { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($msi) }
  if ((Get-Service EvoParseqHost).Status -ne 'Running') { throw 'Service not running' }
  if ((Get-CimInstance Win32_Service -Filter "Name='EvoParseqHost'").StartMode -ne 'Manual') { throw 'Update changed the existing startup policy' }
  $rule = @(Get-NetFirewallRule -DisplayName 'EvoParseq Host - installed UDP' -ErrorAction Stop)
  if ($rule.Count -ne 1 -or $rule[0].Direction -ne 'Inbound' -or $rule[0].Action -ne 'Allow') { throw 'Missing scoped host firewall rule' }
  $application = $rule[0] | Get-NetFirewallApplicationFilter
  if ($application.Program -ine (Join-Path $program 'evoparseq-host.exe')) { throw 'Wrong firewall executable scope' }
  if (-not (Test-Path (Join-Path $env:ProgramData 'Microsoft/Windows/Start Menu/Programs/EvoParseq Host/EvoParseq Host.lnk'))) { throw 'Missing Start Menu shortcut' }
}
function Assert-Preserved {
  foreach ($item in $script:snapshot) {
    $bytes = [IO.File]::ReadAllBytes($item.Path)
    if ($item.Log) {
      if ($bytes.Length -lt $item.Bytes.Length -or ([Convert]::ToHexString($bytes,0,$item.Bytes.Length) -ne [Convert]::ToHexString($item.Bytes))) { throw 'Existing log prefix was not preserved' }
    } elseif ((Get-FileHash -LiteralPath $item.Path).Hash -ne $item.Hash) { throw "Persistent data changed: $([IO.Path]::GetFileName($item.Path))" }
  }
}
$legacy = Join-Path $env:RUNNER_TEMP 'EvoParseq-host-old-features.msi'
& (Join-Path $root 'scripts/package-host.ps1') -Version '0.1.0' -Output $legacy
$first = Join-Path $env:RUNNER_TEMP 'EvoParseq-host-old.msi'
$output = Join-Path $root 'host/EvoParseqHost-win64.msi'
$bad = Join-Path $env:RUNNER_TEMP 'EvoParseq-host-rollback.msi'
& (Join-Path $root 'scripts/package-host.ps1') -Version "0.1.$($BuildNumber*3)" -Output $first
& (Join-Path $root 'scripts/package-host.ps1') -Version "1.0.$($BuildNumber*3+1)" -Output $output
& (Join-Path $root 'scripts/package-host.ps1') -Version "1.0.$($BuildNumber*3+2)" -Output $bad
# Inject a controlled failure only into a disposable test MSI, never the artifact.
$installer = New-Object -ComObject WindowsInstaller.Installer
# Model the previous MSI with both driver features installed, using the
# original component GUIDs. Only change the disposable predecessor database.
$db = $installer.OpenDatabase($legacy, 1)
foreach ($id in 'VDisplay','VInput') {
  foreach ($sql in @(
    "INSERT INTO Feature (Feature, Title, Display, Level, Attributes) VALUES ('$id', '$id', 2, 1, 0)",
    "DELETE FROM FeatureComponents WHERE Component_ = '$id'",
    "INSERT INTO FeatureComponents (Feature_, Component_) VALUES ('$id', '$id')"
  )) {
    $view=$db.OpenView($sql)
    try { $view.Execute(); $view.Close() }
    finally { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view) }
  }
}
$db.Commit()
[Runtime.InteropServices.Marshal]::FinalReleaseComObject($db) | Out-Null
$db = $installer.OpenDatabase($bad, 1)
foreach ($sql in @(
  "INSERT INTO CustomAction (Action, Type, Source, Target) VALUES ('TestFailure', 3074, 'InstallerActions', 'installer invalid-ci-fixture')",
  "INSERT INTO InstallExecuteSequence (Action, Condition, Sequence) VALUES ('TestFailure', 'NOT REMOVE', 6570)"
)) {
  $view=$db.OpenView($sql)
  try { $view.Execute(); $view.Close() }
  finally { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view) }
}
$db.Commit()
[Runtime.InteropServices.Marshal]::FinalReleaseComObject($db) | Out-Null
[Runtime.InteropServices.Marshal]::FinalReleaseComObject($installer) | Out-Null
# First-install failure must leave no service or owned rule.
Install-Msi $bad 'i' 1603
if (Get-Service EvoParseqHost -ErrorAction SilentlyContinue) { throw 'Rollback left a new service' }
if (Get-NetFirewallRule -DisplayName 'EvoParseq Host - installed UDP' -ErrorAction SilentlyContinue) { throw 'Rollback left a new firewall rule' }
# Adopt the existing manual installation, including its DPAPI key and preferences.
& $hostExe install $sid
if ($LASTEXITCODE -ne 0) { throw 'Manual migration fixture failed' }
(Get-Service EvoParseqHost).WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
Stop-Service EvoParseqHost
Set-Service EvoParseqHost -StartupType Manual
$policyPath=Join-Path $hostProfilePath 'control.json'
$policy=Get-Content $policyPath -Raw | ConvertFrom-Json
$policy.connect=$false
$policy | ConvertTo-Json | Set-Content $policyPath
[IO.File]::WriteAllText((Join-Path $hostProfilePath 'host-settings.json'), '{"fixture":"preserve this configuration"}')
[IO.File]::WriteAllText((Join-Path $hostProfilePath 'host-connection.jsonl'), ('{"fixture":"preserve old log"}'+[Environment]::NewLine))
$script:snapshot=@(Get-ChildItem $hostProfilePath -File | ForEach-Object {
  @{Path=$_.FullName;Hash=(Get-FileHash -LiteralPath $_.FullName).Hash;Bytes=[IO.File]::ReadAllBytes($_.FullName);Log=$_.Extension -eq '.jsonl'}
})
Install-Msi $legacy 'i'
Assert-Installed -LegacyFeatures
Assert-Preserved
Install-Msi $first 'i'
Assert-Installed
Assert-Preserved
# Repair must restore a missing driver package on the disposable runner.
Remove-Item -LiteralPath (Join-Path $program 'rubylight_vdisplay.inf')
Install-Msi $first 'fa'
Assert-Installed
Assert-Preserved
foreach ($notice in 'LICENSE','GPU-EXCEPTION.md','THIRD-PARTY.txt') {
    if ((Get-FileHash (Join-Path $program $notice)).Hash -ne (Get-FileHash (Join-Path $root $notice)).Hash) {
        throw "Installed licensing file differs from source: $notice"
    }
}
[IO.File]::AppendAllText((Join-Path $program 'README.md'), 'CI update replacement fixture')
Install-Msi $output 'i'
if ((Get-FileHash (Join-Path $program 'README.md')).Hash -ne (Get-FileHash (Join-Path $root 'host/README.md')).Hash) { throw 'Upgrade did not replace an outdated installed payload' }
Assert-Installed
Assert-Preserved
# A failed update must restore the prior MSI, service, firewall and profile.
Install-Msi $bad 'i' 1603
Assert-Installed
Assert-Preserved
Install-Msi $output 'x'
if (Get-Service EvoParseqHost -ErrorAction SilentlyContinue) { throw 'Uninstall left the service' }
if (Get-NetFirewallRule -DisplayName 'EvoParseq Host - installed UDP' -ErrorAction SilentlyContinue) { throw 'Uninstall left the owned firewall rule' }
foreach ($path in @($hostProfilePath,$program,(Join-Path $env:ProgramData 'Microsoft/Windows/Start Menu/Programs/EvoParseq Host'))) {
  if (Test-Path -LiteralPath $path) { throw "Uninstall left host-owned state: $path" }
}
if (Get-ChildItem 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall' | Get-ItemProperty | Where-Object DisplayName -eq 'EvoParseq Host') { throw 'Uninstall left the Installed apps entry' }
Write-Output 'MSI first-install rollback, manual migration, repair, upgrade, failed-upgrade rollback and full uninstall passed'
