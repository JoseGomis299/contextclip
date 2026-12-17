<#
.SYNOPSIS
    Installs pinned whisper.cpp Windows binaries, the multilingual tiny model, and optional Silero VAD model.

.DESCRIPTION
    Downloads (or reads from -SourceDir) official whisper.cpp v1.9.2 Windows binaries, verifies every
    artifact against its pinned SHA-256 hash before extracting or placing files, defends against Zip Slip
    path traversal, flattens the archive's Release\ layout into the destination directory, installs
    ggml-tiny-q5_1.bin and (unless -NoVad) ggml-silero-v6.2.0.bin directly alongside whisper-cli.exe and
    whisper-server.exe so video-prompting auto-discovers them with zero environment variables, and runs
    a non-destructive --help verification check.

    Backend download sizes:
      - cpu  : ~8 MB  (whisper-bin-x64.zip)
      - cuda : ~671 MB (whisper-cublas-12.4.0-bin-x64.zip, self-contained CUDA 12.4 DLLs; only NVIDIA driver needed)
      - model: ~32 MB (ggml-tiny-q5_1.bin)
      - vad  : ~0.9 MB (ggml-silero-v6.2.0.bin)

.PARAMETER Backend
    Whisper compute backend: 'auto' (default), 'cpu', or 'cuda'.
    In 'auto' mode, selects 'cuda' if an NVIDIA GPU is detected via nvidia-smi or Win32_VideoController,
    otherwise selects 'cpu'.

.PARAMETER Destination
    Target installation directory. Defaults to "$env:LOCALAPPDATA\video-prompting\whisper".

.PARAMETER NoVad
    Skip installing the Silero VAD model (ggml-silero-v6.2.0.bin).

.PARAMETER Force
    Re-download/re-copy and overwrite existing files even if already installed and verified.

.PARAMETER SourceDir
    Optional local directory containing pre-downloaded archives/models for offline installation or testing.

.PARAMETER ManifestPath
    Optional path to a JSON artifact manifest overriding the built-in pinned manifest (primarily for testing).

.PARAMETER SkipSmokeTest
    Skip running "whisper-cli.exe --help" and "whisper-server.exe --help" after installation.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/install-whisper.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/install-whisper.ps1 -Backend cpu -NoVad
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [ValidateSet('auto', 'cpu', 'cuda')]
    [string]$Backend = 'auto',

    [string]$Destination = (Join-Path $env:LOCALAPPDATA 'video-prompting\whisper'),

    [switch]$NoVad,

    [switch]$Force,

    [string]$SourceDir,

    [string]$ManifestPath,

    [switch]$SkipSmokeTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-DefaultWhisperManifest {
    return [pscustomobject]@{
        version = 'v1.9.2'
        backends = [pscustomobject]@{
            cpu = [pscustomobject]@{
                fileName = 'whisper-bin-x64.zip'
                url      = 'https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip'
                sha256   = '49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a'
                sizeHint = '~8 MB'
            }
            cuda = [pscustomobject]@{
                fileName = 'whisper-cublas-12.4.0-bin-x64.zip'
                url      = 'https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-cublas-12.4.0-bin-x64.zip'
                sha256   = '443110ddaad70d4290ab2e77179e31cf712035bbc4fad56bb4519a90c917b39c'
                sizeHint = '~671 MB (self-contained CUDA 12.4 DLLs)'
            }
        }
        model = [pscustomobject]@{
            fileName = 'ggml-tiny-q5_1.bin'
            url      = 'https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny-q5_1.bin'
            sha256   = '818710568da3ca15689e31a743197b520007872ff9576237bda97bd1b469c3d7'
            sizeHint = '~32 MB'
        }
        vad = [pscustomobject]@{
            fileName = 'ggml-silero-v6.2.0.bin'
            url      = 'https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin'
            sha256   = '2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987'
            sizeHint = '~0.9 MB'
        }
    }
}

function Get-WhisperManifest {
    param([string]$Path)
    if ([string]::IsNullOrWhiteSpace($Path)) {
        return Get-DefaultWhisperManifest
    }
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Manifest file not found: $Path"
    }
    $raw = Get-Content -Raw -LiteralPath $Path
    $manifest = $raw | ConvertFrom-Json
    if (-not $manifest -or -not $manifest.backends -or -not $manifest.backends.cpu -or -not $manifest.backends.cuda -or -not $manifest.model -or -not $manifest.vad) {
        throw "Invalid manifest format in '$Path': missing required backends/model/vad entries."
    }
    return $manifest
}

function Invoke-ProcessCapture {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string]$Arguments,
        [string]$WorkingDirectory,
        [int]$TimeoutMs = 15000
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    if (-not [string]::IsNullOrWhiteSpace($WorkingDirectory)) {
        $psi.WorkingDirectory = $WorkingDirectory
    }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    try {
        if (-not $proc.Start()) {
            throw "Failed to start process '$FilePath'."
        }
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit($TimeoutMs)) {
            try { $proc.Kill() } catch {}
            throw "Process '$FilePath $Arguments' timed out after $TimeoutMs ms."
        }
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        return [pscustomobject]@{
            ExitCode = $proc.ExitCode
            StdOut   = $stdout
            StdErr   = $stderr
        }
    }
    finally {
        $proc.Dispose()
    }
}

function Get-NvidiaSmiGpuName {
    $nvidiaSmi = $null
    $cmd = Get-Command -Name 'nvidia-smi' -ErrorAction SilentlyContinue
    if ($cmd) {
        $nvidiaSmi = $cmd.Source
    }
    elseif ($env:SystemRoot) {
        $fallback = Join-Path (Join-Path $env:SystemRoot 'System32') 'nvidia-smi.exe'
        if (Test-Path -LiteralPath $fallback -PathType Leaf) {
            $nvidiaSmi = $fallback
        }
    }
    if (-not $nvidiaSmi) {
        return $null
    }
    try {
        $res = Invoke-ProcessCapture -FilePath $nvidiaSmi -Arguments '--query-gpu=name --format=csv,noheader' -TimeoutMs 5000
        if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.StdOut)) {
            $firstLine = ($res.StdOut -split "`r?`n" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -First 1)
            if ($firstLine) {
                return $firstLine.Trim()
            }
        }
    }
    catch {
        return $null
    }
    return $null
}

function Get-SystemVideoControllers {
    try {
        if (Get-Command -Name 'Get-CimInstance' -ErrorAction SilentlyContinue) {
            return @(Get-CimInstance -ClassName Win32_VideoController -ErrorAction SilentlyContinue)
        }
    }
    catch {}
    try {
        if (Get-Command -Name 'Get-WmiObject' -ErrorAction SilentlyContinue) {
            return @(Get-WmiObject -Class Win32_VideoController -ErrorAction SilentlyContinue)
        }
    }
    catch {}
    return @()
}

function Resolve-WhisperBackend {
    param(
        [Parameter(Mandatory = $true)]
        [ValidateSet('auto', 'cpu', 'cuda')]
        [string]$RequestedBackend,

        [scriptblock]$ProbeNvidiaSmi,

        [scriptblock]$ProbeVideoControllers
    )
    if ($RequestedBackend -eq 'cpu') {
        return [pscustomobject]@{
            Backend = 'cpu'
            Reason  = 'Explicitly requested via -Backend cpu.'
        }
    }
    if ($RequestedBackend -eq 'cuda') {
        return [pscustomobject]@{
            Backend = 'cuda'
            Reason  = 'Explicitly requested via -Backend cuda.'
        }
    }

    $smiGpu = if ($ProbeNvidiaSmi) { & $ProbeNvidiaSmi } else { Get-NvidiaSmiGpuName }
    if (-not [string]::IsNullOrWhiteSpace([string]$smiGpu)) {
        return [pscustomobject]@{
            Backend = 'cuda'
            Reason  = "NVIDIA GPU detected via nvidia-smi: $($smiGpu.ToString().Trim())."
        }
    }

    $controllers = if ($ProbeVideoControllers) { @(& $ProbeVideoControllers) } else { @(Get-SystemVideoControllers) }
    foreach ($ctrl in $controllers) {
        if ($null -eq $ctrl) { continue }
        $name = [string]$ctrl.Name
        $compat = [string]$ctrl.AdapterCompatibility
        if ($name -match '(?i)nvidia' -or $compat -match '(?i)nvidia') {
            $label = if (-not [string]::IsNullOrWhiteSpace($name)) { $name.Trim() } else { 'NVIDIA GPU' }
            return [pscustomobject]@{
                Backend = 'cuda'
                Reason  = "NVIDIA GPU detected via Win32_VideoController: $label."
            }
        }
    }

    return [pscustomobject]@{
        Backend = 'cpu'
        Reason  = 'No NVIDIA GPU detected; falling back to CPU build.'
    }
}

function Get-FileSha256Lower {
    param([Parameter(Mandatory = $true)][string]$Path)
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

function Assert-FileSha256 {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$ExpectedSha256,
        [Parameter(Mandatory = $true)][string]$Label
    )
    $expected = $ExpectedSha256.Trim().ToLowerInvariant()
    $actual = Get-FileSha256Lower -Path $Path
    if ($actual -ne $expected) {
        throw "SHA-256 verification failed for '$Label' ($Path). Expected: $expected, Actual: $actual"
    }
}

function Copy-OrDownloadArtifact {
    param(
        [Parameter(Mandatory = $true)]$Artifact,
        [Parameter(Mandatory = $true)][string]$StagingDir,
        [string]$SourceDir
    )
    $fileName = [string]$Artifact.fileName
    $stagedPath = Join-Path $StagingDir $fileName

    if (-not [string]::IsNullOrWhiteSpace($SourceDir)) {
        $localPath = Join-Path $SourceDir $fileName
        if (-not (Test-Path -LiteralPath $localPath -PathType Leaf)) {
            throw "Required local artifact '$fileName' was not found in SourceDir '$SourceDir'."
        }
        Write-Host "Using local artifact: $localPath ($($Artifact.sizeHint))"
        Copy-Item -LiteralPath $localPath -Destination $stagedPath -Force
    }
    else {
        Write-Host "Downloading $fileName ($($Artifact.sizeHint)) from $($Artifact.url) ..."
        try {
            [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        }
        catch {}

        $webClient = New-Object System.Net.WebClient
        try {
            $webClient.Headers.Add('User-Agent', 'video-prompting-whisper-installer/1.0')
            $webClient.DownloadFile([string]$Artifact.url, $stagedPath)
        }
        finally {
            $webClient.Dispose()
        }
    }

    Write-Host "Verifying SHA-256 for $fileName ..."
    Assert-FileSha256 -Path $stagedPath -ExpectedSha256 ([string]$Artifact.sha256) -Label $fileName
    Write-Host "Verified SHA-256 for $fileName."
    return $stagedPath
}

function Expand-SafeZipArchive {
    param(
        [Parameter(Mandatory = $true)][string]$ZipPath,
        [Parameter(Mandatory = $true)][string]$ExtractDir
    )
    Add-Type -AssemblyName System.IO.Compression.FileSystem

    $destRoot = [System.IO.Path]::GetFullPath($ExtractDir)
    $sep = [System.IO.Path]::DirectorySeparatorChar
    $destRootWithSep = if ($destRoot.EndsWith($sep)) { $destRoot } else { $destRoot + $sep }

    $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        # Pass 1: validate every entry before writing anything to disk.
        foreach ($entry in $archive.Entries) {
            $rawName = [string]$entry.FullName
            if ([string]::IsNullOrEmpty($rawName)) {
                throw 'Unsafe zip entry path detected (Zip Slip): empty entry name.'
            }
            if ($rawName.StartsWith('/') -or $rawName.StartsWith('\') -or $rawName.Contains(':') -or [System.IO.Path]::IsPathRooted($rawName)) {
                throw "Unsafe zip entry path detected (Zip Slip): rooted or drive-qualified path '$rawName'."
            }
            $normalizedRelative = $rawName.Replace('/', $sep).Replace('\', $sep)
            $fullTarget = [System.IO.Path]::GetFullPath((Join-Path $destRoot $normalizedRelative))
            $isDirectoryEntry = [string]::IsNullOrEmpty($entry.Name)
            $withinRoot = $fullTarget.StartsWith($destRootWithSep, [System.StringComparison]::OrdinalIgnoreCase) -or ($isDirectoryEntry -and $fullTarget.Equals($destRoot, [System.StringComparison]::OrdinalIgnoreCase))
            if (-not $withinRoot) {
                throw "Unsafe zip entry path detected (Zip Slip): '$rawName' resolves outside '$destRoot'."
            }
        }

        # Pass 2: extract validated entries.
        if (-not (Test-Path -LiteralPath $destRoot)) {
            New-Item -ItemType Directory -Path $destRoot -Force | Out-Null
        }
        foreach ($entry in $archive.Entries) {
            $normalizedRelative = ([string]$entry.FullName).Replace('/', $sep).Replace('\', $sep)
            $fullTarget = [System.IO.Path]::GetFullPath((Join-Path $destRoot $normalizedRelative))
            if ([string]::IsNullOrEmpty($entry.Name)) {
                if (-not (Test-Path -LiteralPath $fullTarget)) {
                    New-Item -ItemType Directory -Path $fullTarget -Force | Out-Null
                }
            }
            else {
                $parentDir = [System.IO.Path]::GetDirectoryName($fullTarget)
                if ($parentDir -and -not (Test-Path -LiteralPath $parentDir)) {
                    New-Item -ItemType Directory -Path $parentDir -Force | Out-Null
                }
                [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $fullTarget, $true)
            }
        }
    }
    finally {
        $archive.Dispose()
    }
}

function Find-ExtractedBinaryDir {
    param([Parameter(Mandatory = $true)][string]$ExtractDir)
    $releaseDir = Join-Path $ExtractDir 'Release'
    if (Test-Path -LiteralPath (Join-Path $releaseDir 'whisper-cli.exe') -PathType Leaf) {
        return $releaseDir
    }
    if (Test-Path -LiteralPath (Join-Path $ExtractDir 'whisper-cli.exe') -PathType Leaf) {
        return $ExtractDir
    }
    $found = Get-ChildItem -LiteralPath $ExtractDir -Filter 'whisper-cli.exe' -File -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($found) {
        return $found.DirectoryName
    }
    throw "Extracted archive did not contain whisper-cli.exe under '$ExtractDir'."
}

function Test-BinariesUpToDate {
    param(
        [Parameter(Mandatory = $true)][string]$DestinationDir,
        [Parameter(Mandatory = $true)][string]$ResolvedBackend,
        [Parameter(Mandatory = $true)]$BackendArtifact
    )
    $metaPath = Join-Path $DestinationDir '.whisper-install.json'
    if (-not (Test-Path -LiteralPath $metaPath -PathType Leaf)) {
        return $false
    }
    try {
        $meta = (Get-Content -Raw -LiteralPath $metaPath) | ConvertFrom-Json
        if ($null -eq $meta) {
            return $false
        }
        if ($meta.backend -ne $ResolvedBackend) {
            return $false
        }
        if ([string]$meta.archiveSha256 -ne ([string]$BackendArtifact.sha256).ToLowerInvariant()) {
            return $false
        }
        foreach ($exeName in @('whisper-cli.exe', 'whisper-server.exe')) {
            $exePath = Join-Path $DestinationDir $exeName
            if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
                return $false
            }
            $expectedExeHash = $meta.exeHashes.$exeName
            if ([string]::IsNullOrWhiteSpace([string]$expectedExeHash)) {
                return $false
            }
            if ((Get-FileSha256Lower -Path $exePath) -ne ([string]$expectedExeHash).ToLowerInvariant()) {
                return $false
            }
        }
        if ($meta.dllSizes) {
            foreach ($prop in $meta.dllSizes.PSObject.Properties) {
                $dllPath = Join-Path $DestinationDir $prop.Name
                if (-not (Test-Path -LiteralPath $dllPath -PathType Leaf)) {
                    return $false
                }
                $info = Get-Item -LiteralPath $dllPath
                if ($info.Length -ne [int64]$prop.Value) {
                    return $false
                }
            }
        }
        return $true
    }
    catch {
        return $false
    }
}

function Test-ModelUpToDate {
    param(
        [Parameter(Mandatory = $true)][string]$DestinationDir,
        [Parameter(Mandatory = $true)]$Artifact
    )
    $targetPath = Join-Path $DestinationDir ([string]$Artifact.fileName)
    if (-not (Test-Path -LiteralPath $targetPath -PathType Leaf)) {
        return $false
    }
    return ((Get-FileSha256Lower -Path $targetPath) -eq ([string]$Artifact.sha256).ToLowerInvariant())
}

function Remove-StaleRuntimeDlls {
    param([Parameter(Mandatory = $true)][string]$DestinationDir)
    if (-not (Test-Path -LiteralPath $DestinationDir -PathType Container)) {
        return
    }
    $patterns = @(
        'ggml*.dll',
        'whisper.dll',
        'cublas*.dll',
        'cudart*.dll',
        'nvblas*.dll',
        'nvrtc*.dll',
        'parakeet.dll',
        'SDL2.dll'
    )
    foreach ($pattern in $patterns) {
        $matches = Get-ChildItem -LiteralPath $DestinationDir -Filter $pattern -File -ErrorAction SilentlyContinue
        foreach ($item in $matches) {
            Remove-Item -LiteralPath $item.FullName -Force
        }
    }
}

function Invoke-WhisperSmokeTest {
    param([Parameter(Mandatory = $true)][string]$DestinationDir)
    foreach ($exeName in @('whisper-cli.exe', 'whisper-server.exe')) {
        $exePath = Join-Path $DestinationDir $exeName
        if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
            throw "Smoke test failed: '$exePath' does not exist."
        }
        try {
            $res = Invoke-ProcessCapture -FilePath $exePath -Arguments '--help' -WorkingDirectory $DestinationDir -TimeoutMs 15000
        }
        catch {
            throw "Smoke test failed for '$exeName': $($_.Exception.Message)"
        }
        if ($res.ExitCode -ne 0) {
            $errSnippet = if ($res.StdErr) { $res.StdErr.Trim() } else { '' }
            throw "Smoke test failed for '$exeName --help' with exit code $($res.ExitCode). $errSnippet"
        }
        Write-Host "Smoke test passed: $exeName --help (exit 0)"
    }
}

function Invoke-WhisperInstall {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param(
        [ValidateSet('auto', 'cpu', 'cuda')]
        [string]$Backend = 'auto',
        [Parameter(Mandatory = $true)][string]$Destination,
        [switch]$NoVad,
        [switch]$Force,
        [string]$SourceDir,
        [string]$ManifestPath,
        [switch]$SkipSmokeTest
    )

    $Destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
    if (-not [string]::IsNullOrWhiteSpace($SourceDir)) {
        $SourceDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SourceDir)
    }
    if (-not [string]::IsNullOrWhiteSpace($ManifestPath)) {
        $ManifestPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ManifestPath)
    }

    $manifest = Get-WhisperManifest -Path $ManifestPath
    $backendDecision = Resolve-WhisperBackend -RequestedBackend $Backend
    $resolvedBackend = $backendDecision.Backend
    $backendArtifact = $manifest.backends.$resolvedBackend

    Write-Host "Whisper installer ($($manifest.version))"
    Write-Host "  Backend     : $resolvedBackend ($($backendDecision.Reason))"
    Write-Host "  Archive     : $($backendArtifact.fileName) ($($backendArtifact.sizeHint))"
    Write-Host "  Model       : $($manifest.model.fileName) ($($manifest.model.sizeHint))"
    if ($NoVad) {
        Write-Host "  VAD model   : skipped (-NoVad)"
    }
    else {
        Write-Host "  VAD model   : $($manifest.vad.fileName) ($($manifest.vad.sizeHint))"
    }
    Write-Host "  Destination : $Destination"

    $needBinaries = $Force.IsPresent -or (-not (Test-BinariesUpToDate -DestinationDir $Destination -ResolvedBackend $resolvedBackend -BackendArtifact $backendArtifact))
    $needModel = $Force.IsPresent -or (-not (Test-ModelUpToDate -DestinationDir $Destination -Artifact $manifest.model))
    $needVad = (-not $NoVad.IsPresent) -and ($Force.IsPresent -or (-not (Test-ModelUpToDate -DestinationDir $Destination -Artifact $manifest.vad)))

    if (-not $needBinaries -and -not $needModel -and -not $needVad) {
        Write-Host "All requested Whisper components ($resolvedBackend) are already installed and verified in '$Destination'. Skipping download/extraction (use -Force to reinstall)."
        if (-not $SkipSmokeTest -and -not $WhatIfPreference) {
            Invoke-WhisperSmokeTest -DestinationDir $Destination
        }
        return
    }

    $actionSummary = "Install Whisper ($resolvedBackend) artifacts to '$Destination'"
    if (-not $PSCmdlet.ShouldProcess($Destination, $actionSummary)) {
        return
    }

    $stagingDir = Join-Path ([System.IO.Path]::GetTempPath()) ('vp-whisper-install-' + [Guid]::NewGuid().ToString('N'))
    $prevProgress = $ProgressPreference
    $ProgressPreference = 'SilentlyContinue'

    try {
        New-Item -ItemType Directory -Path $stagingDir -Force | Out-Null

        $stagedBinSourceDir = $null
        $stagedModelPath = $null
        $stagedVadPath = $null

        # Stage and verify ALL required artifacts before touching Destination.
        if ($needBinaries) {
            $stagedZip = Copy-OrDownloadArtifact -Artifact $backendArtifact -StagingDir $stagingDir -SourceDir $SourceDir
            $extractDir = Join-Path $stagingDir 'extract'
            Write-Host "Extracting $($backendArtifact.fileName) safely ..."
            Expand-SafeZipArchive -ZipPath $stagedZip -ExtractDir $extractDir
            $stagedBinSourceDir = Find-ExtractedBinaryDir -ExtractDir $extractDir
            if (-not (Test-Path -LiteralPath (Join-Path $stagedBinSourceDir 'whisper-server.exe') -PathType Leaf)) {
                throw "Extracted archive is missing whisper-server.exe alongside whisper-cli.exe in '$stagedBinSourceDir'."
            }
        }
        else {
            Write-Host "Binaries ($resolvedBackend) already installed and verified; skipping."
        }

        if ($needModel) {
            $stagedModelPath = Copy-OrDownloadArtifact -Artifact $manifest.model -StagingDir $stagingDir -SourceDir $SourceDir
        }
        else {
            Write-Host "Model $($manifest.model.fileName) already installed and verified; skipping."
        }

        if ($needVad) {
            $stagedVadPath = Copy-OrDownloadArtifact -Artifact $manifest.vad -StagingDir $stagingDir -SourceDir $SourceDir
        }
        elseif (-not $NoVad) {
            Write-Host "VAD model $($manifest.vad.fileName) already installed and verified; skipping."
        }

        # All downloads, hashes, and safe extraction succeeded; now update Destination.
        if (-not (Test-Path -LiteralPath $Destination)) {
            New-Item -ItemType Directory -Path $Destination -Force | Out-Null
        }

        if ($needBinaries) {
            Remove-StaleRuntimeDlls -DestinationDir $Destination

            $exeHashes = [ordered]@{}
            foreach ($exeName in @('whisper-cli.exe', 'whisper-server.exe')) {
                $srcExe = Join-Path $stagedBinSourceDir $exeName
                $dstExe = Join-Path $Destination $exeName
                Copy-Item -LiteralPath $srcExe -Destination $dstExe -Force
                $exeHashes[$exeName] = Get-FileSha256Lower -Path $dstExe
            }

            $dllSizes = [ordered]@{}
            $dlls = Get-ChildItem -LiteralPath $stagedBinSourceDir -Filter '*.dll' -File -ErrorAction SilentlyContinue
            foreach ($dll in $dlls) {
                $dstDll = Join-Path $Destination $dll.Name
                Copy-Item -LiteralPath $dll.FullName -Destination $dstDll -Force
                $dllSizes[$dll.Name] = [int64](Get-Item -LiteralPath $dstDll).Length
            }

            $meta = [ordered]@{
                version       = [string]$manifest.version
                backend       = $resolvedBackend
                archiveName   = [string]$backendArtifact.fileName
                archiveSha256 = ([string]$backendArtifact.sha256).ToLowerInvariant()
                exeHashes     = $exeHashes
                dllSizes      = $dllSizes
            }
            $metaJson = $meta | ConvertTo-Json -Depth 5
            $metaPath = Join-Path $Destination '.whisper-install.json'
            [System.IO.File]::WriteAllText($metaPath, $metaJson, [System.Text.UTF8Encoding]::new($false))
        }

        if ($needModel) {
            $dstModel = Join-Path $Destination ([string]$manifest.model.fileName)
            Copy-Item -LiteralPath $stagedModelPath -Destination $dstModel -Force
        }

        if ($needVad) {
            $dstVad = Join-Path $Destination ([string]$manifest.vad.fileName)
            Copy-Item -LiteralPath $stagedVadPath -Destination $dstVad -Force
        }

        if (-not $SkipSmokeTest) {
            Invoke-WhisperSmokeTest -DestinationDir $Destination
        }

        Write-Host "Whisper ($resolvedBackend) installation complete in '$Destination'."
    }
    finally {
        $ProgressPreference = $prevProgress
        if (Test-Path -LiteralPath $stagingDir) {
            Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    Invoke-WhisperInstall `
        -Backend $Backend `
        -Destination $Destination `
        -NoVad:$NoVad `
        -Force:$Force `
        -SourceDir $SourceDir `
        -ManifestPath $ManifestPath `
        -SkipSmokeTest:$SkipSmokeTest
}
