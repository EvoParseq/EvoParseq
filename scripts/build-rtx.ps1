# Optional build-time SDK. Nothing is installed and proprietary SDK files are
# not committed. The app separately installs the runtime only with Settings opt-in.
param([Parameter(Mandatory=$true)][string]$Destination)
$ErrorActionPreference = 'Stop'
$archive = Join-Path $Destination 'RTX_Video_SDK_v1.1.0.zip'
$sdk = Join-Path $Destination 'sdk'
New-Item -ItemType Directory -Force -Path $Destination | Out-Null
$expected = 'ABF4F34E2B5A618E355B0D5A0365D8ECC3DB4396E756E4C850A867E1AE2ED69E'
if (!(Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $expected) {
    # NGC may return a metadata response with an explicit HTTPS archive URL.
    # Keep this known-working build-time negotiation; do not save the API body as ZIP.
    $response = Invoke-WebRequest -Uri 'https://api.ngc.nvidia.com/v2/models/nvidia/multimedia/dlpp/versions/1.5/files/RTX_Video_SDK_v1.1.0.zip'
    $location = $response.Headers['Location']
    if (!$location) { throw 'NVIDIA SDK download location missing' }
    Invoke-WebRequest -Uri ([string]$location[0]) -OutFile $archive
}
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $expected) { throw 'RTX Video SDK checksum mismatch' }
Expand-Archive -LiteralPath $archive -DestinationPath $sdk -Force
$env:EVOPARSEQ_RTX_VIDEO_SDK = (Resolve-Path -LiteralPath $sdk).Path
$env:RUSTFLAGS = '-C target-feature=+crt-static'
$env:CARGO_TARGET_DIR = Join-Path $Destination 'target'
cargo build --manifest-path client/ngx-bridge/Cargo.toml --release --target x86_64-pc-windows-msvc --offline
if ($LASTEXITCODE) {throw 'RTX bridge failed'}
$bridge = Join-Path $env:CARGO_TARGET_DIR 'x86_64-pc-windows-msvc/release/evoparseq_ngx_bridge.dll'
$runtime = Join-Path $sdk 'bin/Windows/x64/rel/nvngx_vsr.dll'
$license = (Get-ChildItem $sdk -Recurse -Filter NVIDIA_RTX_Video_SDK_License.pdf).FullName
if ((Get-Item $license).Length -ne 136535 -or (Get-Item $runtime).Length -ne 19140144) {throw 'Unexpected RTX package layout'}
$out = Join-Path $Destination 'component.evortx'
$file = [IO.File]::Create($out)
try {
    foreach ($path in @($license,$runtime,$bridge)) {
        $file.Write([IO.File]::ReadAllBytes((Resolve-Path $path).Path))
    }
} finally { $file.Dispose() }
$hash = (Get-FileHash $out -Algorithm SHA256).Hash.ToLowerInvariant()
Rename-Item $out "EvoParseq-RTX-$hash.evortx"
"EVOPARSEQ_RTX_SHA256=$hash" | Out-File -FilePath $env:GITHUB_ENV -Encoding utf8 -Append
