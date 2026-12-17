<#
.SYNOPSIS
    Offline deterministic test suite for scripts/install-whisper.ps1.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$InstallerPath = Join-Path $ScriptDir 'install-whisper.ps1'

$script:Passed = 0
$script:Failed = 0
$script:Failures = New-Object System.Collections.Generic.List[string]

function Assert-True {
    param(
        [Parameter(Mandatory = $true)][bool]$Condition,
        [Parameter(Mandatory = $true)][string]$Message
    )
    if (-not $Condition) {
        throw "Assertion failed: $Message"
    }
}

function Assert-Equal {
    param(
        $Actual,
        $Expected,
        [Parameter(Mandatory = $true)][string]$Message
    )
    if ($Actual -ne $Expected) {
        throw "Assertion failed: $Message (expected '$Expected', got '$Actual')"
    }
}

function Invoke-TestCase {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][scriptblock]$Body
    )
    try {
        & $Body
        $script:Passed++
        Write-Host "[PASS] $Name" -ForegroundColor Green
    }
    catch {
        $script:Failed++
        $msg = "[FAIL] ${Name}: $($_.Exception.Message)"
        $script:Failures.Add($msg)
        Write-Host $msg -ForegroundColor Red
    }
}

function New-ZipFromEntries {
    param(
        [Parameter(Mandatory = $true)][string]$ZipPath,
        [Parameter(Mandatory = $true)][hashtable]$Entries
    )
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    $fs = [System.IO.File]::Open($ZipPath, [System.IO.FileMode]::Create)
    try {
        $zip = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create, $false)
        try {
            foreach ($entryName in $Entries.Keys) {
                $entry = $zip.CreateEntry($entryName)
                $stream = $entry.Open()
                try {
                    $bytes = [System.Text.Encoding]::UTF8.GetBytes([string]$Entries[$entryName])
                    $stream.Write($bytes, 0, $bytes.Length)
                }
                finally {
                    $stream.Dispose()
                }
            }
        }
        finally {
            $zip.Dispose()
        }
    }
    finally {
        $fs.Dispose()
    }
}

function Get-LowerSha256 {
    param([Parameter(Mandatory = $true)][string]$Path)
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

function Write-FixtureManifest {
    param(
        [Parameter(Mandatory = $true)][string]$ManifestPath,
        [Parameter(Mandatory = $true)][string]$CpuZipPath,
        [Parameter(Mandatory = $true)][string]$CudaZipPath,
        [Parameter(Mandatory = $true)][string]$ModelPath,
        [Parameter(Mandatory = $true)][string]$VadPath,
        [string]$CpuZipHashOverride,
        [string]$ModelHashOverride
    )
    $cpuHash = if ($CpuZipHashOverride) { $CpuZipHashOverride } else { Get-LowerSha256 -Path $CpuZipPath }
    $cudaHash = Get-LowerSha256 -Path $CudaZipPath
    $modelHash = if ($ModelHashOverride) { $ModelHashOverride } else { Get-LowerSha256 -Path $ModelPath }
    $vadHash = Get-LowerSha256 -Path $VadPath

    $manifest = [ordered]@{
        version = 'test-1.9.2'
        backends = [ordered]@{
            cpu = [ordered]@{
                fileName = [System.IO.Path]::GetFileName($CpuZipPath)
                url      = 'https://example.invalid/whisper-bin-x64.zip'
                sha256   = $cpuHash
                sizeHint = '~8 MB'
            }
            cuda = [ordered]@{
                fileName = [System.IO.Path]::GetFileName($CudaZipPath)
                url      = 'https://example.invalid/whisper-cublas-12.4.0-bin-x64.zip'
                sha256   = $cudaHash
                sizeHint = '~671 MB'
            }
        }
        model = [ordered]@{
            fileName = [System.IO.Path]::GetFileName($ModelPath)
            url      = 'https://example.invalid/ggml-tiny-q5_1.bin'
            sha256   = $modelHash
            sizeHint = '~32 MB'
        }
        vad = [ordered]@{
            fileName = [System.IO.Path]::GetFileName($VadPath)
            url      = 'https://example.invalid/ggml-silero-v6.2.0.bin'
            sha256   = $vadHash
            sizeHint = '~0.9 MB'
        }
    }
    $json = $manifest | ConvertTo-Json -Depth 6
    [System.IO.File]::WriteAllText($ManifestPath, $json, [System.Text.UTF8Encoding]::new($false))
}

function Invoke-InstallerProcess {
    param(
        [Parameter(Mandatory = $true)][string[]]$Arguments
    )
    $pwshExe = (Get-Process -Id $PID).Path
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $pwshExe
    $allArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $InstallerPath) + $Arguments
    $escapedArgs = foreach ($a in $allArgs) {
        if ($a -match '[\s"]') {
            '"' + ($a -replace '"', '\"') + '"'
        }
        else {
            $a
        }
    }
    $psi.Arguments = ($escapedArgs -join ' ')
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    $null = $proc.Start()
    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit(30000)) {
        try { $proc.Kill() } catch {}
        throw 'Installer process timed out after 30 seconds.'
    }
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    $exitCode = $proc.ExitCode
    $proc.Dispose()
    return [pscustomobject]@{
        ExitCode = $exitCode
        StdOut   = $stdout
        StdErr   = $stderr
        Combined = ($stdout + "`n" + $stderr)
    }
}

$TestRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('vp-install-whisper-test-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $TestRoot -Force | Out-Null

try {
    Invoke-TestCase 'Installer script exists' {
        Assert-True (Test-Path -LiteralPath $InstallerPath) "Expected installer script at $InstallerPath"
    }

    if (Test-Path -LiteralPath $InstallerPath) {
        # Dot-source installer to test helper functions directly without running main install.
        . $InstallerPath

        Invoke-TestCase 'Resolve-WhisperBackend auto selects cuda when nvidia-smi detects NVIDIA GPU' {
            $res = Resolve-WhisperBackend -RequestedBackend 'auto' `
                -ProbeNvidiaSmi { return 'NVIDIA GeForce RTX 4070 Laptop GPU' } `
                -ProbeVideoControllers { return @() }
            Assert-Equal $res.Backend 'cuda' 'Should choose cuda from nvidia-smi'
            Assert-True ($res.Reason -match 'RTX 4070') "Reason should mention detected GPU: $($res.Reason)"
        }

        Invoke-TestCase 'Resolve-WhisperBackend auto falls back to Win32_VideoController for NVIDIA GPU' {
            $res = Resolve-WhisperBackend -RequestedBackend 'auto' `
                -ProbeNvidiaSmi { return $null } `
                -ProbeVideoControllers {
                    return @(
                        [pscustomobject]@{ Name = 'Intel(R) UHD Graphics'; AdapterCompatibility = 'Intel Corporation' },
                        [pscustomobject]@{ Name = 'NVIDIA GeForce RTX 4060'; AdapterCompatibility = 'NVIDIA' }
                    )
                }
            Assert-Equal $res.Backend 'cuda' 'Should choose cuda from Win32_VideoController'
            Assert-True ($res.Reason -match 'RTX 4060') "Reason should mention GPU name: $($res.Reason)"
        }

        Invoke-TestCase 'Resolve-WhisperBackend auto selects cpu when no NVIDIA GPU is present' {
            $res = Resolve-WhisperBackend -RequestedBackend 'auto' `
                -ProbeNvidiaSmi { return $null } `
                -ProbeVideoControllers {
                    return @(
                        [pscustomobject]@{ Name = 'Intel(R) Iris Xe Graphics'; AdapterCompatibility = 'Intel Corporation' }
                    )
                }
            Assert-Equal $res.Backend 'cpu' 'Should choose cpu without NVIDIA GPU'
        }

        Invoke-TestCase 'Resolve-WhisperBackend respects explicit cpu and cuda overrides' {
            $resCpu = Resolve-WhisperBackend -RequestedBackend 'cpu' `
                -ProbeNvidiaSmi { return 'NVIDIA GeForce RTX 4090' } `
                -ProbeVideoControllers { return @() }
            Assert-Equal $resCpu.Backend 'cpu' 'Explicit cpu override must win'

            $resCuda = Resolve-WhisperBackend -RequestedBackend 'cuda' `
                -ProbeNvidiaSmi { return $null } `
                -ProbeVideoControllers { return @() }
            Assert-Equal $resCuda.Backend 'cuda' 'Explicit cuda override must win'
        }
    }

    # Prepare reusable local fixture cache
    $cacheDir = Join-Path $TestRoot 'cache'
    New-Item -ItemType Directory -Path $cacheDir -Force | Out-Null

    $cpuZip = Join-Path $cacheDir 'whisper-bin-x64.zip'
    New-ZipFromEntries -ZipPath $cpuZip -Entries @{
        'Release/whisper-cli.exe'    = 'fake-cpu-cli-v1'
        'Release/whisper-server.exe' = 'fake-cpu-server-v1'
        'Release/whisper.dll'        = 'fake-whisper-dll'
        'Release/ggml.dll'           = 'fake-ggml-dll'
        'Release/ggml-base.dll'      = 'fake-ggml-base-dll'
        'Release/ggml-cpu-x64.dll'   = 'fake-ggml-cpu-x64-dll'
        'Release/bench.exe'          = 'should-not-be-copied'
    }

    $cudaZip = Join-Path $cacheDir 'whisper-cublas-12.4.0-bin-x64.zip'
    New-ZipFromEntries -ZipPath $cudaZip -Entries @{
        'Release/whisper-cli.exe'    = 'fake-cuda-cli-v1'
        'Release/whisper-server.exe' = 'fake-cuda-server-v1'
        'Release/whisper.dll'        = 'fake-cuda-whisper-dll'
        'Release/ggml.dll'           = 'fake-cuda-ggml-dll'
        'Release/ggml-base.dll'      = 'fake-cuda-ggml-base-dll'
        'Release/ggml-cuda.dll'      = 'fake-ggml-cuda-dll'
        'Release/cublas64_12.dll'    = 'fake-cublas-dll'
    }

    $modelFile = Join-Path $cacheDir 'ggml-tiny-q5_1.bin'
    [System.IO.File]::WriteAllText($modelFile, 'fake-whisper-tiny-model-bytes')

    $vadFile = Join-Path $cacheDir 'ggml-silero-v6.2.0.bin'
    [System.IO.File]::WriteAllText($vadFile, 'fake-silero-vad-model-bytes')

    $manifestPath = Join-Path $TestRoot 'manifest.json'
    Write-FixtureManifest -ManifestPath $manifestPath -CpuZipPath $cpuZip -CudaZipPath $cudaZip -ModelPath $modelFile -VadPath $vadFile

    Invoke-TestCase 'Successful install from local fixtures flattens Release/ and installs models' {
        $dest = Join-Path $TestRoot 'dest-ok'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-SkipSmokeTest')
        Assert-Equal $res.ExitCode 0 "Expected exit 0. Output:`n$($res.Combined)"

        foreach ($expectedFile in @('whisper-cli.exe', 'whisper-server.exe', 'whisper.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-cpu-x64.dll', 'ggml-tiny-q5_1.bin', 'ggml-silero-v6.2.0.bin')) {
            Assert-True (Test-Path -LiteralPath (Join-Path $dest $expectedFile)) "Missing expected file: $expectedFile"
        }
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $dest 'Release'))) 'Release directory should be flattened, not copied'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $dest 'bench.exe'))) 'Unrelated bench.exe should not be copied'
        Assert-Equal (Get-Content -Raw -LiteralPath (Join-Path $dest 'whisper-cli.exe')) 'fake-cpu-cli-v1' 'whisper-cli.exe content mismatch'
        Assert-Equal (Get-Content -Raw -LiteralPath (Join-Path $dest 'ggml-tiny-q5_1.bin')) 'fake-whisper-tiny-model-bytes' 'Model content mismatch'
        Assert-Equal (Get-Content -Raw -LiteralPath (Join-Path $dest 'ggml-silero-v6.2.0.bin')) 'fake-silero-vad-model-bytes' 'VAD content mismatch'
    }

    Invoke-TestCase 'Install with -NoVad skips Silero VAD model' {
        $dest = Join-Path $TestRoot 'dest-novad'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-NoVad', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-SkipSmokeTest')
        Assert-Equal $res.ExitCode 0 "Expected exit 0. Output:`n$($res.Combined)"
        Assert-True (Test-Path -LiteralPath (Join-Path $dest 'whisper-cli.exe')) 'whisper-cli.exe should exist'
        Assert-True (Test-Path -LiteralPath (Join-Path $dest 'ggml-tiny-q5_1.bin')) 'Whisper model should exist'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $dest 'ggml-silero-v6.2.0.bin'))) 'VAD model must not be installed with -NoVad'
    }

    Invoke-TestCase 'Hash mismatch against default pinned manifest fails non-zero and leaves destination clean' {
        $dest = Join-Path $TestRoot 'dest-bad-default-hash'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-SkipSmokeTest')
        Assert-True ($res.ExitCode -ne 0) 'Expected non-zero exit code on pinned SHA-256 mismatch'
        Assert-True ($res.Combined -match 'SHA-256') "Expected SHA-256 error message. Output:`n$($res.Combined)"
        Assert-True (-not (Test-Path -LiteralPath $dest)) 'Destination must not be created when hash verification fails'
    }

    Invoke-TestCase 'Model hash mismatch fails before mutating destination' {
        $badModelManifest = Join-Path $TestRoot 'manifest-bad-model.json'
        Write-FixtureManifest -ManifestPath $badModelManifest -CpuZipPath $cpuZip -CudaZipPath $cudaZip -ModelPath $modelFile -VadPath $vadFile `
            -ModelHashOverride '0000000000000000000000000000000000000000000000000000000000000000'
        $dest = Join-Path $TestRoot 'dest-bad-model-hash'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $badModelManifest, '-SkipSmokeTest')
        Assert-True ($res.ExitCode -ne 0) 'Expected non-zero exit code on model SHA-256 mismatch'
        Assert-True ($res.Combined -match 'SHA-256') "Expected SHA-256 mismatch error message. Output:`n$($res.Combined)"
        Assert-True (-not (Test-Path -LiteralPath $dest)) 'Destination must remain untouched when any artifact fails SHA-256 verification'
    }

    Invoke-TestCase 'Zip Slip traversal entry (..\evil.txt) is rejected before extraction' {
        $slipCache = Join-Path $TestRoot 'cache-zipslip'
        New-Item -ItemType Directory -Path $slipCache -Force | Out-Null
        Copy-Item -LiteralPath $cudaZip -Destination $slipCache
        Copy-Item -LiteralPath $modelFile -Destination $slipCache
        Copy-Item -LiteralPath $vadFile -Destination $slipCache

        $evilZip = Join-Path $slipCache 'whisper-bin-x64.zip'
        New-ZipFromEntries -ZipPath $evilZip -Entries @{
            '..\evil.txt'                = 'pwned'
            'Release/whisper-cli.exe'    = 'fake-cpu-cli-v1'
            'Release/whisper-server.exe' = 'fake-cpu-server-v1'
        }
        $slipManifest = Join-Path $TestRoot 'manifest-zipslip.json'
        Write-FixtureManifest -ManifestPath $slipManifest -CpuZipPath $evilZip -CudaZipPath (Join-Path $slipCache 'whisper-cublas-12.4.0-bin-x64.zip') `
            -ModelPath (Join-Path $slipCache 'ggml-tiny-q5_1.bin') -VadPath (Join-Path $slipCache 'ggml-silero-v6.2.0.bin')

        $dest = Join-Path $TestRoot 'dest-zipslip'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $slipCache, '-Destination', $dest, '-ManifestPath', $slipManifest, '-SkipSmokeTest')
        Assert-True ($res.ExitCode -ne 0) "Expected non-zero exit code on Zip Slip archive. Output:`n$($res.Combined)"
        Assert-True ($res.Combined -match 'Zip Slip|unsafe|outside') "Expected Zip Slip rejection message. Output:`n$($res.Combined)"
        Assert-True (-not (Test-Path -LiteralPath $dest)) 'Destination must not be created on Zip Slip rejection'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path ([System.IO.Path]::GetTempPath()) 'evil.txt'))) 'evil.txt must not escape into TEMP'
    }

    Invoke-TestCase 'Zip Slip nested traversal (Release/../../evil2.txt) is rejected' {
        $slipCache2 = Join-Path $TestRoot 'cache-zipslip2'
        New-Item -ItemType Directory -Path $slipCache2 -Force | Out-Null
        Copy-Item -LiteralPath $cudaZip -Destination $slipCache2
        Copy-Item -LiteralPath $modelFile -Destination $slipCache2
        Copy-Item -LiteralPath $vadFile -Destination $slipCache2

        $evilZip2 = Join-Path $slipCache2 'whisper-bin-x64.zip'
        New-ZipFromEntries -ZipPath $evilZip2 -Entries @{
            'Release/../../evil2.txt'    = 'pwned'
            'Release/whisper-cli.exe'    = 'fake-cpu-cli-v1'
            'Release/whisper-server.exe' = 'fake-cpu-server-v1'
        }
        $slipManifest2 = Join-Path $TestRoot 'manifest-zipslip2.json'
        Write-FixtureManifest -ManifestPath $slipManifest2 -CpuZipPath $evilZip2 -CudaZipPath (Join-Path $slipCache2 'whisper-cublas-12.4.0-bin-x64.zip') `
            -ModelPath (Join-Path $slipCache2 'ggml-tiny-q5_1.bin') -VadPath (Join-Path $slipCache2 'ggml-silero-v6.2.0.bin')

        $dest = Join-Path $TestRoot 'dest-zipslip2'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $slipCache2, '-Destination', $dest, '-ManifestPath', $slipManifest2, '-SkipSmokeTest')
        Assert-True ($res.ExitCode -ne 0) "Expected non-zero exit code on nested Zip Slip archive. Output:`n$($res.Combined)"
        Assert-True ($res.Combined -match 'Zip Slip|unsafe|outside') "Expected Zip Slip rejection message. Output:`n$($res.Combined)"
        Assert-True (-not (Test-Path -LiteralPath $dest)) 'Destination must not be created on nested Zip Slip rejection'
    }

    Invoke-TestCase 'Idempotent re-run without -Force skips download/extraction and -Force overwrites' {
        $dest = Join-Path $TestRoot 'dest-idempotent'
        $res1 = Invoke-InstallerProcess -Arguments @('-Backend', 'cuda', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-SkipSmokeTest')
        Assert-Equal $res1.ExitCode 0 "Initial CUDA install failed:`n$($res1.Combined)"
        Assert-True (Test-Path -LiteralPath (Join-Path $dest 'ggml-cuda.dll')) 'Expected ggml-cuda.dll'

        # Re-run pointing at an empty SourceDir without -Force: must succeed without needing source files!
        $emptyDir = Join-Path $TestRoot 'empty-source'
        New-Item -ItemType Directory -Path $emptyDir -Force | Out-Null
        $res2 = Invoke-InstallerProcess -Arguments @('-Backend', 'cuda', '-SourceDir', $emptyDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-SkipSmokeTest')
        Assert-Equal $res2.ExitCode 0 "Idempotent re-run should skip acquisition when already verified:`n$($res2.Combined)"
        Assert-True ($res2.Combined -match 'already installed|up to date|Skipping') "Expected skip message on idempotent re-run:`n$($res2.Combined)"

        # Switch from CUDA to CPU: stale CUDA DLLs should be cleaned up automatically
        $res3 = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-SkipSmokeTest')
        Assert-Equal $res3.ExitCode 0 "Backend switch to CPU failed:`n$($res3.Combined)"
        Assert-True (Test-Path -LiteralPath (Join-Path $dest 'ggml-cpu-x64.dll')) 'Expected ggml-cpu-x64.dll after switch'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $dest 'ggml-cuda.dll'))) 'Stale ggml-cuda.dll should be removed when switching to CPU'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $dest 'cublas64_12.dll'))) 'Stale cublas64_12.dll should be removed when switching to CPU'

        # Update fixture and re-run with -Force
        $updatedCache = Join-Path $TestRoot 'cache-v2'
        New-Item -ItemType Directory -Path $updatedCache -Force | Out-Null
        Copy-Item -LiteralPath $cudaZip -Destination $updatedCache
        Copy-Item -LiteralPath $modelFile -Destination $updatedCache
        Copy-Item -LiteralPath $vadFile -Destination $updatedCache
        $cpuZipV2 = Join-Path $updatedCache 'whisper-bin-x64.zip'
        New-ZipFromEntries -ZipPath $cpuZipV2 -Entries @{
            'Release/whisper-cli.exe'    = 'fake-cpu-cli-v2'
            'Release/whisper-server.exe' = 'fake-cpu-server-v2'
            'Release/whisper.dll'        = 'fake-whisper-dll-v2'
            'Release/ggml.dll'           = 'fake-ggml-dll-v2'
            'Release/ggml-base.dll'      = 'fake-ggml-base-dll-v2'
            'Release/ggml-cpu-x64.dll'   = 'fake-ggml-cpu-x64-dll-v2'
        }
        $manifestV2 = Join-Path $TestRoot 'manifest-v2.json'
        Write-FixtureManifest -ManifestPath $manifestV2 -CpuZipPath $cpuZipV2 -CudaZipPath (Join-Path $updatedCache 'whisper-cublas-12.4.0-bin-x64.zip') `
            -ModelPath (Join-Path $updatedCache 'ggml-tiny-q5_1.bin') -VadPath (Join-Path $updatedCache 'ggml-silero-v6.2.0.bin')

        $res4 = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-Force', '-SourceDir', $updatedCache, '-Destination', $dest, '-ManifestPath', $manifestV2, '-SkipSmokeTest')
        Assert-Equal $res4.ExitCode 0 "-Force reinstall failed:`n$($res4.Combined)"
        Assert-Equal (Get-Content -Raw -LiteralPath (Join-Path $dest 'whisper-cli.exe')) 'fake-cpu-cli-v2' '-Force should overwrite whisper-cli.exe'
    }

    Invoke-TestCase '-WhatIf leaves destination untouched' {
        $dest = Join-Path $TestRoot 'dest-whatif'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-WhatIf')
        Assert-Equal $res.ExitCode 0 "-WhatIf should exit 0. Output:`n$($res.Combined)"
        Assert-True (-not (Test-Path -LiteralPath $dest)) 'Destination must not be created under -WhatIf'
    }

    Invoke-TestCase 'Smoke test fails non-zero when binaries cannot execute' {
        $dest = Join-Path $TestRoot 'dest-bad-smoke'
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath)
        Assert-True ($res.ExitCode -ne 0) 'Smoke test should fail on non-executable synthetic binaries'
        Assert-True ($res.Combined -match 'Smoke test failed') "Expected smoke test failure message. Output:`n$($res.Combined)"
    }

    Invoke-TestCase 'Relative -Destination resolves against PowerShell PWD when different from process CWD' {
        $relParent = Join-Path $TestRoot 'rel-cwd-parent'
        $relCache = $cacheDir
        $relManifest = $manifestPath
        New-Item -ItemType Directory -Path $relParent -Force | Out-Null
        Push-Location -LiteralPath $relParent
        try {
            . $InstallerPath
            Invoke-WhisperInstall -Backend cpu -Destination '.\rel-whisper' -SourceDir $relCache -ManifestPath $relManifest -SkipSmokeTest | Out-Null
        }
        finally {
            Pop-Location
        }
        $expectedDest = Join-Path $relParent 'rel-whisper'
        Assert-True (Test-Path -LiteralPath (Join-Path $expectedDest '.whisper-install.json')) 'Expected metadata in PWD-relative destination'
        Assert-True (Test-Path -LiteralPath (Join-Path $expectedDest 'ggml-tiny-q5_1.bin')) 'Expected model in PWD-relative destination'
    }

    Invoke-TestCase 'Incomplete JSON in .whisper-install.json triggers clean reinstall under StrictMode' {
        $dest = Join-Path $TestRoot 'dest-empty-meta'
        New-Item -ItemType Directory -Path $dest -Force | Out-Null
        [System.IO.File]::WriteAllText((Join-Path $dest '.whisper-install.json'), '{}', [System.Text.UTF8Encoding]::new($false))
        $res = Invoke-InstallerProcess -Arguments @('-Backend', 'cpu', '-SourceDir', $cacheDir, '-Destination', $dest, '-ManifestPath', $manifestPath, '-SkipSmokeTest')
        Assert-Equal $res.ExitCode 0 "Installer should recover from '{}' metadata:`n$($res.Combined)"
        Assert-True (Test-Path -LiteralPath (Join-Path $dest 'whisper-cli.exe')) 'Expected whisper-cli.exe after recovery'
        Assert-True (Test-Path -LiteralPath (Join-Path $dest 'ggml-tiny-q5_1.bin')) 'Expected model after recovery'
    }
}
finally {
    if (Test-Path -LiteralPath $TestRoot) {
        Remove-Item -LiteralPath $TestRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ""
Write-Host "Summary: $($script:Passed) passed, $($script:Failed) failed."
if ($script:Failed -gt 0) {
    exit 1
}
exit 0
