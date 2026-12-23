param(
  [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
  [Parameter(Mandatory)][string]$Output
)
# Author standard Windows Installer tables using its supported Automation API.
# No third-party installer executable/custom-action runtime is distributed.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'MSI packaging runs only in GitHub Windows CI' }
$root = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $root 'host/target/x86_64-pc-windows-msvc/release'
$work = Join-Path $env:RUNNER_TEMP ('evo-msi-'+[Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($work) | Out-Null
$payload = @(
  @{Id='HostExe';Component='Host';Name='HOST.EXE|evoparseq-host.exe';Path=(Join-Path $bin 'evoparseq-host.exe')},
  @{Id='TrayExe';Component='Tray';Name='HOSTTRAY.EXE|evoparseq-host-tray.exe';Path=(Join-Path $bin 'evoparseq-host-tray.exe')},
  @{Id='Readme';Component='Documentation';Name='README.md';Path=(Join-Path $root 'host/README.md')},
  @{Id='Notices';Component='Documentation';Name='NOTICES.MD|THIRD_PARTY_NOTICES.md';Path=(Join-Path $root 'host/THIRD_PARTY_NOTICES.md')},
  @{Id='Changelog';Component='Documentation';Name='CHANGES.MD|CHANGELOG_NEXT.md';Path=(Join-Path $root 'CHANGELOG_NEXT.md')},
  @{Id='GpuPermission';Component='Documentation';Name='GPUPERM.MD|GPU-EXCEPTION.md';Path=(Join-Path $root 'GPU-EXCEPTION.md')},
  @{Id='Dependencies';Component='Documentation';Name='THIRDP.TXT|THIRD-PARTY.txt';Path=(Join-Path $root 'THIRD-PARTY.txt')},
  @{Id='License';Component='Documentation';Name='LICENSE';Path=(Join-Path $root 'LICENSE')}
)
# Only the two upstream driver packages are distributed. Never execute upstream scripts.
$driverCache = Join-Path $env:RUNNER_TEMP 'evoparseq-rubylight-7.9.6'
[IO.Directory]::CreateDirectory($driverCache) | Out-Null
$archive = Join-Path $driverCache 'release.zip'
if (-not (Test-Path -LiteralPath $archive)) {
  Invoke-WebRequest -Uri 'https://github.com/RamazanKara/Rubylight/releases/download/v7.9.6/rubylight-7.9.6-windows-x64.zip' -OutFile $archive -MaximumRetryCount 3
}
if ((Get-FileHash -LiteralPath $archive).Hash -ne '97eb1e1fff0778c125654fede1cbefb58ed171d3303e22aed5e93d8b7be5cdb7') { throw 'Unexpected driver release digest' }
$bundle = [IO.Compression.ZipFile]::OpenRead($archive)
try {
  foreach ($line in Get-Content (Join-Path $root 'host/drivers.sha256')) {
    $filename, $expected = $line.Split(' ')
    $display = $filename.StartsWith('rubylight_vdisplay.')
    $kind = if ($display) { 'display' } else { 'gamepad' }
    $component = if ($display) { 'VDisplay' } else { 'VInput' }
    $ext = [IO.Path]::GetExtension($filename).Substring(1)
    $source = Join-Path $work $filename
    $entry = $bundle.GetEntry("butterpollo-rust-release/drivers/rubylight-$kind/$filename")
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry,$source)
    if ((Get-FileHash -LiteralPath $source).Hash -ne $expected) { throw "Driver digest mismatch: $filename" }
    if ($ext -in 'dll','cat') {
      $sig = Get-AuthenticodeSignature -LiteralPath $source
      if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Thumbprint -ne '78D6AF811EC589A4379D6A5ED0084691EB0D2D13') { throw "Invalid driver signature: $filename" }
    }
    $payload += @{Id="$component$ext"; Component=$component; Name="$component.$ext|$filename"; Path=$source}
  }
} finally { $bundle.Dispose() }
foreach ($file in $payload) {
  if (-not (Test-Path -LiteralPath $file.Path -PathType Leaf)) { throw "Missing MSI payload: $($file.Id)" }
}
$ddf = @('.OPTION EXPLICIT','.Set CabinetNameTemplate=payload.cab',('.Set DiskDirectoryTemplate="'+$work+'"'),'.Set Cabinet=ON','.Set Compress=ON','.Set CompressionType=LZX','.Set MaxDiskSize=0',('.Set InfFileName="'+(Join-Path $work 'payload.inf')+'"'),('.Set RptFileName="'+(Join-Path $work 'payload.rpt')+'"'))
$ddf += $payload | ForEach-Object { '"'+$_.Path+'" '+$_.Id }
$ddfPath = Join-Path $work 'payload.ddf'
$ddf | Set-Content -LiteralPath $ddfPath -Encoding ascii
& "$env:windir/System32/makecab.exe" /F $ddfPath
if ($LASTEXITCODE -ne 0) { throw 'Windows cabinet creation failed' }
if (Test-Path -LiteralPath $Output) { throw 'Preserve existing MSI output; use a new output path' }
$installer = New-Object -ComObject WindowsInstaller.Installer
$db = $installer.OpenDatabase([IO.Path]::GetFullPath($Output), 3)
function New-Table([string]$Name,[string]$Columns,[string[]]$Keys) {
  $primary = ($Keys | ForEach-Object { '`'+$_+'`' }) -join ', '
  $view = $db.OpenView('CREATE TABLE `'+$Name+'` ('+$Columns+' PRIMARY KEY '+$primary+')')
  try { [void]$view.Execute() } finally { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view) }
}
function Add-Row([string]$Table,[object[]]$Values) {
  $view = $db.OpenView('SELECT * FROM `'+$Table+'`')
  $record = $installer.CreateRecord($Values.Count)
  try {
    [void]$view.Execute()
    for ($i=0; $i -lt $Values.Count; $i++) {
      if ($null -eq $Values[$i]) { continue }
      if ($Values[$i] -is [int]) { $record.IntegerData($i+1) = $Values[$i] }
      else { $record.StringData($i+1) = [string]$Values[$i] }
    }
    $view.Modify(1,$record)
  } finally {
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($record)
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view)
  }
}
function Add-Stream([string]$Table,[string]$Name,[string]$Path) {
  $view=$db.OpenView('SELECT * FROM `'+$Table+'`')
  $record=$installer.CreateRecord(2)
  try {
    [void]$view.Execute()
    $record.StringData(1)=$Name
    $record.SetStream(2,$Path)
    $view.Modify(1,$record)
  } finally {
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($record)
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view)
  }
}
# Schemas follow the documented Windows Installer standard tables.
New-Table Property '`Property` CHAR(72) NOT NULL, `Value` CHAR(0) NOT NULL LOCALIZABLE' @('Property')
New-Table Directory '`Directory` CHAR(72) NOT NULL, `Directory_Parent` CHAR(72), `DefaultDir` CHAR(255) NOT NULL LOCALIZABLE' @('Directory')
New-Table Component '`Component` CHAR(72) NOT NULL, `ComponentId` CHAR(38), `Directory_` CHAR(72) NOT NULL, `Attributes` SHORT NOT NULL, `Condition` CHAR(255), `KeyPath` CHAR(72)' @('Component')
New-Table Feature '`Feature` CHAR(38) NOT NULL, `Feature_Parent` CHAR(38), `Title` CHAR(64) LOCALIZABLE, `Description` CHAR(255) LOCALIZABLE, `Display` SHORT, `Level` SHORT NOT NULL, `Directory_` CHAR(72), `Attributes` SHORT NOT NULL' @('Feature')
New-Table FeatureComponents '`Feature_` CHAR(38) NOT NULL, `Component_` CHAR(72) NOT NULL' @('Feature_','Component_')
New-Table File '`File` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL, `FileName` CHAR(255) NOT NULL LOCALIZABLE, `FileSize` LONG NOT NULL, `Version` CHAR(72), `Language` CHAR(20), `Attributes` SHORT, `Sequence` SHORT NOT NULL' @('File')
New-Table MsiFileHash '`File_` CHAR(72) NOT NULL, `Options` SHORT NOT NULL, `HashPart1` LONG NOT NULL, `HashPart2` LONG NOT NULL, `HashPart3` LONG NOT NULL, `HashPart4` LONG NOT NULL' @('File_')
New-Table Media '`DiskId` SHORT NOT NULL, `LastSequence` SHORT NOT NULL, `DiskPrompt` CHAR(64) LOCALIZABLE, `Cabinet` CHAR(255), `VolumeLabel` CHAR(32), `Source` CHAR(72)' @('DiskId')
New-Table Binary '`Name` CHAR(72) NOT NULL, `Data` OBJECT NOT NULL' @('Name')
New-Table CustomAction '`Action` CHAR(72) NOT NULL, `Type` SHORT NOT NULL, `Source` CHAR(72), `Target` CHAR(255), `ExtendedType` LONG' @('Action')
New-Table InstallExecuteSequence '`Action` CHAR(72) NOT NULL, `Condition` CHAR(255), `Sequence` SHORT' @('Action')
New-Table InstallUISequence '`Action` CHAR(72) NOT NULL, `Condition` CHAR(255), `Sequence` SHORT' @('Action')
New-Table Upgrade '`UpgradeCode` CHAR(38) NOT NULL, `VersionMin` CHAR(20), `VersionMax` CHAR(20), `Language` CHAR(255), `Attributes` LONG NOT NULL, `Remove` CHAR(255), `ActionProperty` CHAR(72) NOT NULL' @('UpgradeCode','VersionMin','VersionMax','Language','Attributes')
New-Table LaunchCondition '`Condition` CHAR(255) NOT NULL, `Description` CHAR(255) NOT NULL LOCALIZABLE' @('Condition')
New-Table ServiceInstall '`ServiceInstall` CHAR(72) NOT NULL, `Name` CHAR(255) NOT NULL, `DisplayName` CHAR(255) LOCALIZABLE, `ServiceType` LONG NOT NULL, `StartType` LONG NOT NULL, `ErrorControl` LONG NOT NULL, `LoadOrderGroup` CHAR(255), `Dependencies` CHAR(255), `StartName` CHAR(255), `Password` CHAR(255), `Arguments` CHAR(255), `Component_` CHAR(72) NOT NULL, `Description` CHAR(255) LOCALIZABLE' @('ServiceInstall')
New-Table ServiceControl '`ServiceControl` CHAR(72) NOT NULL, `Name` CHAR(255) NOT NULL, `Event` SHORT NOT NULL, `Arguments` CHAR(255), `Wait` SHORT, `Component_` CHAR(72) NOT NULL' @('ServiceControl')
New-Table Shortcut '`Shortcut` CHAR(72) NOT NULL, `Directory_` CHAR(72) NOT NULL, `Name` CHAR(128) NOT NULL LOCALIZABLE, `Component_` CHAR(72) NOT NULL, `Target` CHAR(255), `Arguments` CHAR(255), `Description` CHAR(255) LOCALIZABLE, `Hotkey` SHORT, `Icon_` CHAR(72), `IconIndex` SHORT, `ShowCmd` SHORT, `WkDir` CHAR(72), `DisplayResourceDLL` CHAR(255), `DisplayResourceId` SHORT, `DescriptionResourceDLL` CHAR(255), `DescriptionResourceId` SHORT' @('Shortcut')
New-Table RemoveFile '`FileKey` CHAR(72) NOT NULL, `Component_` CHAR(72) NOT NULL, `FileName` CHAR(255) LOCALIZABLE, `DirProperty` CHAR(72) NOT NULL, `InstallMode` SHORT NOT NULL' @('FileKey')
New-Table TextStyle '`TextStyle` CHAR(72) NOT NULL, `FaceName` CHAR(32) NOT NULL, `Size` SHORT NOT NULL, `Color` LONG, `StyleBits` SHORT' @('TextStyle')
New-Table Dialog '`Dialog` CHAR(72) NOT NULL, `HCentering` SHORT NOT NULL, `VCentering` SHORT NOT NULL, `Width` SHORT NOT NULL, `Height` SHORT NOT NULL, `Attributes` LONG, `Title` CHAR(128) LOCALIZABLE, `Control_First` CHAR(50), `Control_Default` CHAR(50), `Control_Cancel` CHAR(50)' @('Dialog')
New-Table Control '`Dialog_` CHAR(72) NOT NULL, `Control` CHAR(50) NOT NULL, `Type` CHAR(20) NOT NULL, `X` SHORT NOT NULL, `Y` SHORT NOT NULL, `Width` SHORT NOT NULL, `Height` SHORT NOT NULL, `Attributes` LONG, `Property` CHAR(72), `Text` CHAR(0) LOCALIZABLE, `Control_Next` CHAR(50), `Help` CHAR(50) LOCALIZABLE' @('Dialog_','Control')
New-Table CheckBox '`Property` CHAR(72) NOT NULL, `Value` CHAR(64)' @('Property')
New-Table ControlEvent '`Dialog_` CHAR(72) NOT NULL, `Control_` CHAR(50) NOT NULL, `Event` CHAR(50) NOT NULL, `Argument` CHAR(255), `Condition` CHAR(255), `Ordering` SHORT' @('Dialog_','Control_','Event','Argument','Condition')
$upgrade='{14CE465F-A411-482A-BC73-162678C98A82}'
$properties=@{
  ProductCode=('{'+[Guid]::NewGuid().ToString().ToUpperInvariant()+'}'); ProductName='EvoParseq Host'; ProductVersion=$Version; ProductLanguage='1033'; Manufacturer='EvoParseq'; UpgradeCode=$upgrade;
  INSTALLLEVEL='1'; ALLUSERS='1'; ARPNOMODIFY='1'; ARPCOMMENTS='EvoParseq Host service and tray controller'; REINSTALLMODE='amus'; DefaultUIFont='DefaultFont';
  SecureCustomProperties='OLDPRODUCTS;NEWERPRODUCTS;REINSTALL;REINSTALLMODE;REMOVE'
}
foreach($key in $properties.Keys) { Add-Row Property @($key,$properties[$key]) }
Add-Row Directory @('TARGETDIR',$null,'SourceDir')
Add-Row Directory @('ProgramFiles64Folder','TARGETDIR','.')
Add-Row Directory @('INSTALLFOLDER','ProgramFiles64Folder','EVOPAR~1|EvoParseqHost')
Add-Row Directory @('ProgramMenuFolder','TARGETDIR','.')
Add-Row Directory @('HostMenu','ProgramMenuFolder','EVOPAR~1|EvoParseq Host')
foreach($component in @(@('Host','{A06887E8-D5B7-4396-AD94-9D150A45F350}','HostExe'),@('Tray','{87B3F9B8-0B98-41C5-9773-18DCD6982AFA}','TrayExe'),@('Documentation','{0162C246-1EDC-4996-A726-A32DF138A57D}','Readme'))) {
  Add-Row Component @($component[0],$component[1],'INSTALLFOLDER',256,$null,$component[2])
  Add-Row FeatureComponents @('HostFeature',$component[0])
}
Add-Row Feature @('HostFeature',$null,'EvoParseq Host','Windows host service and tray',1,1,$null,0)
foreach ($option in @(@('VDisplay','{F4C4D423-7B7B-4A99-9421-61F9B47F0182}','Virtual display'),@('VInput','{2491F6EC-CCF0-4D05-BDAA-D6365C9129A2}','Virtual keyboard and mouse'))) {
  $id=$option[0]
  Add-Row Component @($id,$option[1],'INSTALLFOLDER',256,$null,($id+'inf'))
  Add-Row Feature @($id,$null,$option[2],'Signed Rubylight driver package',2,2,$null,0)
  Add-Row FeatureComponents @($id,$id)
}
$sequence=0
foreach($file in $payload) {
  $sequence++
  Add-Row File @($file.Id,$file.Component,$file.Name,[int](Get-Item -LiteralPath $file.Path).Length,$null,$null,512,$sequence)
  $hash=$installer.FileHash($file.Path,0)
  try { Add-Row MsiFileHash @($file.Id,0,$hash.IntegerData(1),$hash.IntegerData(2),$hash.IntegerData(3),$hash.IntegerData(4)) }
  finally { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($hash) }
}
Add-Row Media @(1,$sequence,$null,'#payload.cab',$null,$null)
Add-Stream Binary InstallerActions (Join-Path $bin 'evoparseq-host.exe')
# _Streams is a built-in MSI table, not a separately created SQL table.
Add-Stream _Streams payload.cab (Join-Path $work 'payload.cab')
# VersionMaxInclusive + MigrateFeatures. Higher versions are detect-only.
Add-Row Upgrade @($upgrade,$null,$Version,$null,513,'ALL','OLDPRODUCTS')
Add-Row Upgrade @($upgrade,$Version,$null,$null,2,$null,'NEWERPRODUCTS')
Add-Row LaunchCondition @('Installed OR VersionNT64','64-bit Windows is required.')
Add-Row LaunchCondition @('NOT NEWERPRODUCTS','A newer EvoParseq Host is already installed.')
Add-Row LaunchCondition @('NOT RollbackDisabled','Windows Installer rollback must be enabled to preserve host state and complete removal.')
# Vital, own-process LocalSystem service; start/stop/delete are owned by MSI.
Add-Row ServiceInstall @('HostService','EvoParseqHost','EvoParseq Host',16,2,32769,$null,$null,'LocalSystem',$null,'service','Host','Private Nostr signaling and authenticated console-session media host.')
Add-Row ServiceControl @('HostControl','EvoParseqHost',171,$null,1,'Host')
Add-Row Shortcut @('TrayShortcut','HostMenu','EVOPAR~1|EvoParseq Host','Tray','HostFeature',$null,'EvoParseq Host tray controller',$null,$null,$null,1,'INSTALLFOLDER',$null,$null,$null,$null)
Add-Row RemoveFile @('RemoveProgramFolder','Host',$null,'INSTALLFOLDER',2)
Add-Row RemoveFile @('RemoveHostMenu','Tray',$null,'HostMenu',2)
# EXE/Binary (2) + deferred (1024) + no impersonation (2048).
$deferred=3074; $rollback=$deferred+256; $commit=$deferred+512
foreach($action in @(@('RollbackProfile',$rollback,'installer rollback'),@('PrepareProfile',$deferred,'installer prepare [UserSID]'),@('ConfigureHost',$deferred,'installer configure'),@('RemoveHostRule',$deferred,'installer remove-rule'),@('CommitProfile',$commit,'installer commit'),@('PurgeProfile',$commit,'installer purge'))) {
  Add-Row CustomAction @($action[0],$action[1],'InstallerActions',$action[2],$null)
}
# Upgrade removal follows InstallExecute, inside the rollback transaction.
# Keep component GUIDs/key paths stable for unchanged installed resources.
$execute=@(
  @('FindRelatedProducts',$null,25),@('LaunchConditions',$null,100),@('CostInitialize',$null,800),@('FileCost',$null,900),@('CostFinalize',$null,1000),@('MigrateFeatureStates',$null,1200),
  @('InstallValidate',$null,1400),@('InstallInitialize',$null,1500),@('RollbackProfile','NOT UPGRADINGPRODUCTCODE',1501),@('PrepareProfile','NOT UPGRADINGPRODUCTCODE',1502),
  @('ProcessComponents',$null,1600),@('UnpublishFeatures',$null,1800),@('StopServices',$null,1900),
  @('RemoveHostRule','REMOVE~="ALL" AND NOT UPGRADINGPRODUCTCODE',1910),@('DeleteServices',$null,2000),@('RemoveShortcuts',$null,3200),@('RemoveFiles',$null,3500),
  @('InstallFiles',$null,4000),@('CreateShortcuts',$null,4500),@('InstallServices',$null,5800),@('ConfigureHost','NOT REMOVE~="ALL"',5801),@('StartServices',$null,5900),
  @('RegisterUser',$null,6000),@('RegisterProduct',$null,6100),@('PublishFeatures',$null,6300),@('PublishProduct',$null,6400),
  @('PurgeProfile','REMOVE~="ALL" AND NOT UPGRADINGPRODUCTCODE',6500),@('CommitProfile','NOT REMOVE~="ALL"',6510),@('InstallExecute',$null,6540),@('RemoveExistingProducts',$null,6550),@('InstallFinalize',$null,6600)
)
foreach($action in $execute) { Add-Row InstallExecuteSequence $action }
foreach ($choice in @('display','input','both')) {
  Add-Row CustomAction @(('Ask'+$choice),66,'InstallerActions',('installer driver-prompt '+$choice),$null)
}
Add-Row InstallUISequence @('Askdisplay','VDD AND NOT VHID AND NOT REMOVE',1310)
Add-Row InstallUISequence @('Askinput','VHID AND NOT VDD AND NOT REMOVE',1320)
Add-Row InstallUISequence @('Askboth','VDD AND VHID AND NOT REMOVE',1330)
foreach($action in @(@('FindRelatedProducts',$null,25),@('LaunchConditions',$null,100),@('CostInitialize',$null,800),@('FileCost',$null,900),@('CostFinalize',$null,1000),@('MigrateFeatureStates',$null,1200),@('MaintenanceDialog','Installed',1250),@('SetupDialog','NOT Installed',1260),@('ExecuteAction',$null,1300),@('CompleteDialog',$null,-1))) { Add-Row InstallUISequence $action }
Add-Row TextStyle @('DefaultFont','Segoe UI',9,$null,$null)
function Add-Text([string]$Dialog,[string]$Id,[int]$Y,[int]$Height,[string]$Text) { Add-Row Control @($Dialog,$Id,'Text',20,$Y,330,$Height,3,$null,$Text,$null,$null) }
function Add-Button([string]$Dialog,[string]$Id,[int]$X,[int]$Y,[string]$Text,[string]$Next) { Add-Row Control @($Dialog,$Id,'PushButton',$X,$Y,70,20,3,$null,$Text,$Next,$null) }
function Add-Event([string]$Dialog,[string]$Control,[string]$Event,[string]$Argument,[int]$Order) { Add-Row ControlEvent @($Dialog,$Control,$Event,$Argument,'1',$Order) }
Add-Row Dialog @('SetupDialog',50,50,370,198,3,'EvoParseq Host','DisplayOption','Install','Cancel')
Add-Text SetupDialog Title 12 20 ('Install EvoParseq Host '+(Get-Content (Join-Path $root 'VERSION_NEXT') -Raw).Trim())
Add-Text SetupDialog Details 39 48 'Installs the host service and tray controller. Updating preserves existing keys, settings and logs. Administrator approval is required.'
Add-Row CheckBox @('VDD','1')
Add-Row CheckBox @('VHID','1')
Add-Row Control @('SetupDialog','DisplayOption','CheckBox',20,90,330,16,3,'VDD','Rubylight virtual display (Windows 11 23H2+)','InputOption',$null)
Add-Row Control @('SetupDialog','InputOption','CheckBox',20,109,330,16,3,'VHID','Rubylight HID (required for remote keyboard and mouse)','Install',$null)
Add-Text SetupDialog Approval 131 30 'Windows may ask you to approve the selected signed drivers after host installation. No trusted publishers are added.'
Add-Row ControlEvent @('SetupDialog','Install','AddLocal','VDisplay','VDD',1)
Add-Row ControlEvent @('SetupDialog','Install','AddLocal','VInput','VHID',2)
Add-Button SetupDialog Install 205 166 'Install' Cancel
Add-Button SetupDialog Cancel 285 166 'Cancel' DisplayOption
Add-Event SetupDialog Install EndDialog Return 3
Add-Event SetupDialog Cancel EndDialog Exit 1
Add-Row Dialog @('MaintenanceDialog',50,50,370,219,3,'EvoParseq Host','Repair','Repair','Cancel')
Add-Text MaintenanceDialog Title 15 20 'Maintain EvoParseq Host'
Add-Text MaintenanceDialog Details 45 65 'Repair preserves pairing and settings. Remove deletes the host service, its firewall rule, program files, keys, settings and logs.'
Add-Row Control @('MaintenanceDialog','DisplayOption','CheckBox',20,97,330,16,3,'VDD','Install or retry Rubylight virtual display with Repair','InputOption',$null)
Add-Row Control @('MaintenanceDialog','InputOption','CheckBox',20,116,330,16,3,'VHID','Install or retry Rubylight keyboard and mouse with Repair','Repair',$null)
Add-Text MaintenanceDialog Approval 139 33 'If Windows requests approval, check the publisher before accepting. Removal preserves unrelated devices.'
Add-Button MaintenanceDialog Repair 125 184 Repair Remove
Add-Button MaintenanceDialog Remove 205 184 Remove Cancel
Add-Button MaintenanceDialog Cancel 285 184 Cancel DisplayOption
Add-Event MaintenanceDialog Repair '[REMOVE]' '{}' 1
Add-Event MaintenanceDialog Repair '[REINSTALLMODE]' amus 2
Add-Row ControlEvent @('MaintenanceDialog','Repair','[REINSTALL]','ALL','NOT VDD AND NOT VHID',3)
Add-Row ControlEvent @('MaintenanceDialog','Repair','AddLocal','VDisplay','VDD',4)
Add-Row ControlEvent @('MaintenanceDialog','Repair','AddLocal','VInput','VHID',5)
Add-Event MaintenanceDialog Repair EndDialog Return 6
Add-Event MaintenanceDialog Remove '[REMOVE]' ALL 1
Add-Event MaintenanceDialog Remove EndDialog Return 2
Add-Event MaintenanceDialog Cancel EndDialog Exit 1
Add-Row Dialog @('CompleteDialog',50,50,370,120,3,'EvoParseq Host','Close','Close','Close')
Add-Text CompleteDialog Details 20 45 'EvoParseq Host setup completed successfully.'
Add-Button CompleteDialog Close 280 85 Close Close
Add-Event CompleteDialog Close EndDialog Return 1
$summary=$db.SummaryInformation(20)
$summary.Property(1)=1252
$summary.Property(2)='Installation Database'
$summary.Property(3)='EvoParseq Host'
$summary.Property(4)='EvoParseq'
$summary.Property(7)='x64;1033'
$summary.Property(9)='{'+[Guid]::NewGuid().ToString().ToUpperInvariant()+'}'
$summary.Property(14)=500
$summary.Property(15)=2 # Compressed source; elevation is required (LUA bit remains clear).
$summary.Property(18)='EvoParseq native MSI packaging'
$summary.Property(19)=2
$summary.Persist()
$db.Commit()
[void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($summary)
[void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($db)
[void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($installer)
Write-Output "Created $Output (version $Version) using Windows Installer and makecab"
