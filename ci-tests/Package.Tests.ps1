BeforeAll {
    $script:packageRoot = Split-Path -Parent $PSScriptRoot
    $script:packageScript = Join-Path $packageRoot 'scripts/package-native.ps1'
}

Describe 'Native release packaging' {
    It 'packages the real GUI executable, preserves its bytes and excludes user settings' {
        # Both legacy archive layouts remain regression fixtures only. No legacy
        # app is compiled and these archives are never exported as artifacts.
        & $packageScript -FixtureDirectory $TestDrive
        $version = (Get-Content (Join-Path $packageRoot 'VERSION_NEXT') -Raw).Trim()
        $expected = (Get-FileHash (Join-Path $packageRoot 'client/target/x86_64-pc-windows-msvc/release/evoparseq-client.exe') -Algorithm SHA256).Hash
        (Get-FileHash (Join-Path $TestDrive 'EvoParseq.exe') -Algorithm SHA256).Hash | Should -Be $expected
        foreach ($product in @('EvoParseq', 'ParsecWebTurn')) {
            $file = Join-Path $TestDrive "dist/$product-v$version-win64.zip"
            Test-Path -LiteralPath $file | Should -BeTrue
            $zip = [IO.Compression.ZipFile]::OpenRead($file)
            try {
                $executables = @($zip.Entries | Where-Object Name -like '*.exe')
                $executables.Count | Should -Be 1
                $executables[0].Name | Should -Be "$product.exe"
                @($zip.Entries | Where-Object Name -eq 'settings.json').Count | Should -Be 0
                @($zip.Entries | Where-Object Name -eq 'MIGRATION.md').Count | Should -Be 1
                @($zip.Entries | Where-Object Name -eq 'SYMPHONIA-MPL-2.0.txt').Count | Should -Be 1
                @($zip.Entries | Where-Object Name -eq 'SYMPHONIA-NOTICE.txt').Count | Should -Be 1
                foreach ($name in 'LICENSE','GPU-EXCEPTION.md','THIRD-PARTY.txt') {
                    @($zip.Entries | Where-Object Name -eq $name).Count | Should -Be 1
                }
                $stream = $executables[0].Open()
                try {
                    [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($stream)) | Should -Be $expected
                } finally { $stream.Dispose() }
            } finally { $zip.Dispose() }
        }
    }

    It 'rejects an invalid package version before touching executable data' {
        Mock Get-Content { 'not-a-version' } -ParameterFilter { $Path -eq 'VERSION_NEXT' }
        { & $packageScript -FixtureDirectory $TestDrive } | Should -Throw '*Invalid VERSION_NEXT*'
    }

    It 'rejects a version that differs from the executable manifest' {
        Mock Get-Content { '0.0.0' } -ParameterFilter { $Path -eq 'VERSION_NEXT' }
        Mock Get-Content { 'version = "1.2.3"' } -ParameterFilter { $Path -eq 'client/Cargo.toml' }
        { & $packageScript -FixtureDirectory $TestDrive } | Should -Throw '*Native version mismatch*'
    }
}

Describe 'Shared Windows license payload' {
    BeforeAll {
        $script:licenseScript = Join-Path $packageRoot 'scripts/package-licenses.ps1'
        $script:noticeNames = @('LICENSE', 'GPU-EXCEPTION.md', 'THIRD-PARTY.txt')
    }

    It 'provides distinct MSI records for the original documents' {
        $files = @(& $licenseScript)
        $files.Count | Should -Be $noticeNames.Count
        @($files.Id | Sort-Object -Unique).Count | Should -Be $noticeNames.Count
        foreach ($name in $noticeNames) {
            $matchesForName = @($files | Where-Object { $_.Name.Split('|')[-1] -eq $name })
            $matchesForName.Count | Should -Be 1
            $matchesForName[0].Component | Should -Be 'Documentation'
            $matchesForName[0].Path | Should -Be (Join-Path $packageRoot $name)
        }
    }

    It 'validates the last notice before copying the first' {
        Mock Get-Item { [pscustomobject]@{Length=0} } -ParameterFilter { $LiteralPath -like '*THIRD-PARTY.txt' }
        { & $licenseScript -Destination $TestDrive } | Should -Throw '*Empty license file: THIRD-PARTY.txt*'
        Test-Path (Join-Path $TestDrive 'LICENSE') | Should -BeFalse
    }

    It 'rejects missing directories and preserves existing files' {
        $path = Join-Path $TestDrive 'not-a-folder'
        { & $licenseScript -Destination $path } | Should -Throw '*existing directory*'
        Test-Path $path | Should -BeFalse
        Set-Content -LiteralPath $path -Value 'preserve'
        { & $licenseScript -Destination $path } | Should -Throw '*existing directory*'
        Get-Content -LiteralPath $path | Should -Be 'preserve'
    }

    It 'copies the same license bytes into a ZIP staging directory' {
        & $licenseScript -Destination $TestDrive
        foreach ($name in $noticeNames) {
            (Get-FileHash (Join-Path $TestDrive $name)).Hash |
                Should -Be (Get-FileHash (Join-Path $packageRoot $name)).Hash
        }
    }
}
