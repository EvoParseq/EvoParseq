$ErrorActionPreference = 'Stop'
$taskRoot = Split-Path -Parent $PSScriptRoot
Push-Location $taskRoot
try {
    cargo fmt --manifest-path src-native/Cargo.toml -- --check
    if ($LASTEXITCODE -ne 0) { throw 'Formatting failed' }
    cargo test --locked --manifest-path src-native/Cargo.toml -- --test-threads=1
    if ($LASTEXITCODE -ne 0) { throw 'EvoParseq tests failed' }
    Write-Output 'Legacy regression checks completed. Download current desktop builds from GitHub Actions.'
} finally { Pop-Location }
