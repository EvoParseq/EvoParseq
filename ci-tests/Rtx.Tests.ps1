Describe 'Optional RTX test component' {
    It 'pins the exact release DLL, bridge and original license without embedding them in the client' {
        $root = Join-Path $env:RUNNER_TEMP 'rtx-measured'
        & (Join-Path $PSScriptRoot '../scripts/build-rtx.ps1') -Destination $root
        $files = @(Get-ChildItem -LiteralPath $root -Filter '*.evortx')
        $files.Count | Should -Be 1
        $hash = (Get-FileHash -LiteralPath $files[0].FullName).Hash.ToLowerInvariant()
        $files[0].Name | Should -BeExactly "EvoParseq-RTX-$hash.evortx"
        (Get-Content $env:GITHUB_ENV) | Should -Contain "EVOPARSEQ_RTX_SHA256=$hash"
        $data = [IO.File]::ReadAllBytes($files[0].FullName)
        $offset = 0
        foreach ($part in 'sdk/NVIDIA_RTX_Video_SDK_License.pdf','sdk/bin/Windows/x64/rel/nvngx_vsr.dll','target/x86_64-pc-windows-msvc/release/evoparseq_ngx_bridge.dll') {
            $file = Get-Item -LiteralPath (Join-Path $root $part)
            $sha = [Security.Cryptography.SHA256]::Create()
            try {
                [Convert]::ToHexString($sha.ComputeHash($data, $offset, $file.Length)) | Should -Be (Get-FileHash $file.FullName).Hash
            } finally { $sha.Dispose() }
            $offset += $file.Length
        }
        $data.Length | Should -Be $offset
    }
}
