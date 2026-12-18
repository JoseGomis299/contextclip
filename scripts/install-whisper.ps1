<#
.SYNOPSIS
    Installs pinned whisper.cpp Windows binaries, a selected Whisper model (tiny/small/turbo), and optional Silero VAD model.

.DESCRIPTION
    Downloads (or reads from -SourceDir) official whisper.cpp v1.9.2 Windows binaries, verifies every
    artifact against its pinned SHA-256 hash before extracting or placing files, defends against Zip Slip
    path traversal, and smoke-tests newly extracted binaries in staging or reused binaries in place
    with --help before writing to the destination. It flattens the archive's Release\ layout into
    the destination directory and installs the selected Whisper model and (unless -NoVad)
    ggml-silero-v6.2.0.bin alongside whisper-cli.exe and whisper-server.exe for auto-discovery.

    When switching -Model, previously installed managed Whisper models (ggml-tiny-q5_1.bin,
    ggml-small-q5_1.bin, ggml-large-v3-turbo-q5_0.bin) that do not match the selected model are removed
    so auto-discovery unambiguously picks the selected model. Silero VAD models (ggml-silero-*.bin) and
    unrelated user files are never deleted.

    Artifact download sizes:
      - cpu   : ~8 MB   (whisper-bin-x64.zip)
      - cuda  : ~671 MB (whisper-cublas-12.4.0-bin-x64.zip, self-contained CUDA 12.4 DLLs; only NVIDIA driver needed)
      - tiny  : ~32 MB  (ggml-tiny-q5_1.bin, default)
      - small : ~190 MB (ggml-small-q5_1.bin)
      - turbo : ~574 MB (ggml-large-v3-turbo-q5_0.bin)
      - vad   : ~0.9 MB (ggml-silero-v6.2.0.bin)

.PARAMETER Backend
    Whisper compute backend: 'auto' (default), 'cpu', or 'cuda'.
    In 'auto' mode, selects 'cuda' if an NVIDIA GPU is detected via nvidia-smi or Win32_VideoController,
    otherwise selects 'cpu'.

.PARAMETER Model
    Named-only Whisper GGML model to install: 'tiny' (default), 'small', or 'turbo'.
      - tiny  : ggml-tiny-q5_1.bin (~32 MB, fastest)
      - small : ggml-small-q5_1.bin (~190 MB, higher accuracy)
      - turbo : ggml-large-v3-turbo-q5_0.bin (~574 MB, highest accuracy; best with CUDA)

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
    Skip running "whisper-cli.exe --help" and "whisper-server.exe --help" verification checks.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/install-whisper.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/install-whisper.ps1 -Model small

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/install-whisper.ps1 -Backend cpu -Model tiny -NoVad
#>
[CmdletBinding(SupportsShouldProcess = $true, PositionalBinding = $false)]
param(
    [Parameter(Position = 0)]
    [ValidateSet('auto', 'cpu', 'cuda')]
    [string]$Backend = 'auto',

    [Parameter(Position = 1)]
    [string]$Destination = (Join-Path $env:LOCALAPPDATA 'video-prompting\whisper'),

    [switch]$NoVad,

    [switch]$Force,

    [Parameter(Position = 2)]
    [string]$SourceDir,

    [Parameter(Position = 3)]
    [string]$ManifestPath,

    [switch]$SkipSmokeTest,

    [ValidateSet('tiny', 'small', 'turbo')]
    [string]$Model = 'tiny'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-SafePropertyValue {
    param(
        $Object,
        [Parameter(Mandatory = $true)][string]$Name
    )
    if ($null -eq $Object) {
        return $null
    }
    if ($Object -is [System.Collections.IDictionary]) {
        if ($Object.Contains($Name)) {
            return $Object[$Name]
        }
        return $null
    }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop) {
        return $null
    }
    return $prop.Value
}

function Test-ValidArtifactEntry {
    param($Entry)
    if ($null -eq $Entry) {
        return $false
    }
    $fileName = Get-SafePropertyValue -Object $Entry -Name 'fileName'
    $url = Get-SafePropertyValue -Object $Entry -Name 'url'
    $sha256 = Get-SafePropertyValue -Object $Entry -Name 'sha256'
    if ([string]::IsNullOrWhiteSpace([string]$fileName)) { return $false }
    if ([string]::IsNullOrWhiteSpace([string]$url)) { return $false }
    if ([string]::IsNullOrWhiteSpace([string]$sha256)) { return $false }
    return $true
}

function Get-ArtifactSizeHint {
    param($Artifact)
    $hint = Get-SafePropertyValue -Object $Artifact -Name 'sizeHint'
    if ([string]::IsNullOrWhiteSpace([string]$hint)) {
        return 'size unspecified'
    }
    return ([string]$hint).Trim()
}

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
        models = [pscustomobject]@{
            tiny = [pscustomobject]@{
                fileName = 'ggml-tiny-q5_1.bin'
                url      = 'https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny-q5_1.bin'
                sha256   = '818710568da3ca15689e31a743197b520007872ff9576237bda97bd1b469c3d7'
                sizeHint = '~32 MB'
            }
            small = [pscustomobject]@{
                fileName = 'ggml-small-q5_1.bin'
                url      = 'https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin'
                sha256   = 'ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb'
                sizeHint = '~190 MB'
            }
            turbo = [pscustomobject]@{
                fileName = 'ggml-large-v3-turbo-q5_0.bin'
                url      = 'https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin'
                sha256   = '394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2'
                sizeHint = '~574 MB'
            }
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
    if ([string]::IsNullOrWhiteSpace($raw)) {
        throw "Invalid manifest format in '$Path': file is empty."
    }
    try {
        $manifest = $raw | ConvertFrom-Json
    }
    catch {
        throw "Invalid manifest format in '$Path': failed to parse JSON ($($_.Exception.Message))."
    }
    if ($null -eq $manifest) {
        throw "Invalid manifest format in '$Path': manifest root is empty."
    }

    $backends = Get-SafePropertyValue -Object $manifest -Name 'backends'
    $cpu = Get-SafePropertyValue -Object $backends -Name 'cpu'
    $cuda = Get-SafePropertyValue -Object $backends -Name 'cuda'
    if (-not (Test-ValidArtifactEntry -Entry $cpu) -or -not (Test-ValidArtifactEntry -Entry $cuda)) {
        throw "Invalid manifest format in '$Path': missing or incomplete required 'backends.cpu'/'backends.cuda' entries."
    }

    $vad = Get-SafePropertyValue -Object $manifest -Name 'vad'
    if (-not (Test-ValidArtifactEntry -Entry $vad)) {
        throw "Invalid manifest format in '$Path': missing or incomplete required 'vad' entry."
    }

    $models = Get-SafePropertyValue -Object $manifest -Name 'models'
    $legacyModel = Get-SafePropertyValue -Object $manifest -Name 'model'
    if ($null -ne $models) {
        $modelProps = @($models.PSObject.Properties)
        if ($modelProps.Count -eq 0) {
            throw "Invalid manifest format in '$Path': 'models' must define at least one model entry."
        }
        foreach ($mp in $modelProps) {
            if (-not (Test-ValidArtifactEntry -Entry $mp.Value)) {
                throw "Invalid manifest format in '$Path': model entry 'models.$($mp.Name)' is missing required fields (fileName, url, sha256)."
            }
        }
    }
    elseif ($null -ne $legacyModel) {
        if (-not (Test-ValidArtifactEntry -Entry $legacyModel)) {
            throw "Invalid manifest format in '$Path': legacy 'model' entry is missing required fields (fileName, url, sha256)."
        }
    }
    else {
        throw "Invalid manifest format in '$Path': missing required 'models' (or legacy 'model') entry."
    }

    return $manifest
}

function Resolve-WhisperModelArtifact {
    param(
        [Parameter(Mandatory = $true)]$Manifest,
        [Parameter(Mandatory = $true)]
        [ValidateSet('tiny', 'small', 'turbo')]
        [string]$ModelName
    )
    $models = Get-SafePropertyValue -Object $Manifest -Name 'models'
    if ($null -ne $models) {
        $entry = Get-SafePropertyValue -Object $models -Name $ModelName
        if (-not (Test-ValidArtifactEntry -Entry $entry)) {
            throw "Invalid manifest format: model '$ModelName' is not defined in 'models'."
        }
        return $entry
    }

    $legacyModel = Get-SafePropertyValue -Object $Manifest -Name 'model'
    if ($null -ne $legacyModel) {
        if ($ModelName -ne 'tiny') {
            throw "Invalid manifest format: legacy single-'model' manifest does not define model '$ModelName'; supply a 'models' map or use -Model tiny."
        }
        if (-not (Test-ValidArtifactEntry -Entry $legacyModel)) {
            throw "Invalid manifest format: legacy 'model' entry is incomplete."
        }
        return $legacyModel
    }

    throw "Invalid manifest format: missing required 'models' (or legacy 'model') entry."
}

function Get-ManagedWhisperModelFileNames {
    param($Manifest)
    $names = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($builtIn in @('ggml-tiny-q5_1.bin', 'ggml-small-q5_1.bin', 'ggml-large-v3-turbo-q5_0.bin')) {
        $null = $names.Add($builtIn)
    }
    if ($null -ne $Manifest) {
        $models = Get-SafePropertyValue -Object $Manifest -Name 'models'
        if ($null -ne $models) {
            foreach ($prop in @($models.PSObject.Properties)) {
                $fn = [string](Get-SafePropertyValue -Object $prop.Value -Name 'fileName')
                if (-not [string]::IsNullOrWhiteSpace($fn) -and ($fn -notmatch '(?i)^ggml-silero-')) {
                    $null = $names.Add($fn.Trim())
                }
            }
        }
        $legacyModel = Get-SafePropertyValue -Object $Manifest -Name 'model'
        if ($null -ne $legacyModel) {
            $fn = [string](Get-SafePropertyValue -Object $legacyModel -Name 'fileName')
            if (-not [string]::IsNullOrWhiteSpace($fn) -and ($fn -notmatch '(?i)^ggml-silero-')) {
                $null = $names.Add($fn.Trim())
            }
        }
    }
    return @($names)
}

function Get-StaleManagedWhisperModels {
    param(
        [Parameter(Mandatory = $true)][string]$DestinationDir,
        [Parameter(Mandatory = $true)][string]$SelectedModelFileName,
        [Parameter(Mandatory = $true)][string[]]$ManagedModelFileNames
    )
    if (-not (Test-Path -LiteralPath $DestinationDir -PathType Container)) {
        return @()
    }
    $managedSet = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($name in $ManagedModelFileNames) {
        if (-not [string]::IsNullOrWhiteSpace($name) -and ($name -notmatch '(?i)^ggml-silero-')) {
            $null = $managedSet.Add($name.Trim())
        }
    }
    $stale = New-Object System.Collections.Generic.List[System.IO.FileInfo]
    $files = @(Get-ChildItem -LiteralPath $DestinationDir -File -ErrorAction SilentlyContinue)
    foreach ($file in $files) {
        if ($file.Name -match '(?i)^ggml-silero-') {
            continue
        }
        if ($file.Name.Equals($SelectedModelFileName, [System.StringComparison]::OrdinalIgnoreCase)) {
            continue
        }
        if ($managedSet.Contains($file.Name)) {
            $stale.Add($file)
        }
    }
    return @($stale.ToArray())
}

function Remove-StaleManagedWhisperModels {
    param(
        [Parameter(Mandatory = $true)][string]$DestinationDir,
        [Parameter(Mandatory = $true)][string]$SelectedModelFileName,
        [Parameter(Mandatory = $true)][string[]]$ManagedModelFileNames
    )
    $stale = @(Get-StaleManagedWhisperModels -DestinationDir $DestinationDir -SelectedModelFileName $SelectedModelFileName -ManagedModelFileNames $ManagedModelFileNames)
    foreach ($item in $stale) {
        Write-Host "Removing previous managed Whisper model: $($item.Name)"
        Remove-Item -LiteralPath $item.FullName -Force
    }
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
        $name = [string](Get-SafePropertyValue -Object $ctrl -Name 'Name')
        $compat = [string](Get-SafePropertyValue -Object $ctrl -Name 'AdapterCompatibility')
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
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $stream = [System.IO.File]::OpenRead($Path)
        try {
            $hashBytes = $sha.ComputeHash($stream)
            return ([System.BitConverter]::ToString($hashBytes).Replace('-', '').ToLowerInvariant())
        }
        finally {
            $stream.Dispose()
        }
    }
    finally {
        $sha.Dispose()
    }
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
    $sizeHint = Get-ArtifactSizeHint -Artifact $Artifact
    $stagedPath = Join-Path $StagingDir $fileName

    if (-not [string]::IsNullOrWhiteSpace($SourceDir)) {
        $localPath = Join-Path $SourceDir $fileName
        if (-not (Test-Path -LiteralPath $localPath -PathType Leaf)) {
            throw "Required local artifact '$fileName' was not found in SourceDir '$SourceDir'."
        }
        Write-Host "Using local artifact: $localPath ($sizeHint)"
        Copy-Item -LiteralPath $localPath -Destination $stagedPath -Force
    }
    else {
        Write-Host "Downloading $fileName ($sizeHint) from $($Artifact.url) ..."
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
        if ((Get-SafePropertyValue -Object $meta -Name 'backend') -ne $ResolvedBackend) {
            return $false
        }
        if ([string](Get-SafePropertyValue -Object $meta -Name 'archiveSha256') -ne ([string]$BackendArtifact.sha256).ToLowerInvariant()) {
            return $false
        }
        $exeHashesObj = Get-SafePropertyValue -Object $meta -Name 'exeHashes'
        if ($null -eq $exeHashesObj) {
            return $false
        }
        foreach ($exeName in @('whisper-cli.exe', 'whisper-server.exe')) {
            $exePath = Join-Path $DestinationDir $exeName
            if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
                return $false
            }
            $expectedExeHash = Get-SafePropertyValue -Object $exeHashesObj -Name $exeName
            if ([string]::IsNullOrWhiteSpace([string]$expectedExeHash)) {
                return $false
            }
            if ((Get-FileSha256Lower -Path $exePath) -ne ([string]$expectedExeHash).ToLowerInvariant()) {
                return $false
            }
        }
        $dllSizesObj = Get-SafePropertyValue -Object $meta -Name 'dllSizes'
        if ($null -ne $dllSizesObj) {
            foreach ($prop in $dllSizesObj.PSObject.Properties) {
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
    [CmdletBinding(SupportsShouldProcess = $true, PositionalBinding = $false)]
    param(
        [Parameter(Position = 0)]
        [ValidateSet('auto', 'cpu', 'cuda')]
        [string]$Backend = 'auto',
        [Parameter(Mandatory = $true, Position = 1)][string]$Destination,
        [switch]$NoVad,
        [switch]$Force,
        [Parameter(Position = 2)][string]$SourceDir,
        [Parameter(Position = 3)][string]$ManifestPath,
        [switch]$SkipSmokeTest,
        [ValidateSet('tiny', 'small', 'turbo')]
        [string]$Model = 'tiny'
    )

    $Destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
    if (-not [string]::IsNullOrWhiteSpace($SourceDir)) {
        $SourceDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SourceDir)
    }
    if (-not [string]::IsNullOrWhiteSpace($ManifestPath)) {
        $ManifestPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ManifestPath)
    }

    $manifest = Get-WhisperManifest -Path $ManifestPath
    $manifestVersion = [string](Get-SafePropertyValue -Object $manifest -Name 'version')
    if ([string]::IsNullOrWhiteSpace($manifestVersion)) {
        $manifestVersion = 'custom'
    }
    $backendDecision = Resolve-WhisperBackend -RequestedBackend $Backend
    $resolvedBackend = $backendDecision.Backend
    $backendArtifact = Get-SafePropertyValue -Object $manifest.backends -Name $resolvedBackend
    $modelArtifact = Resolve-WhisperModelArtifact -Manifest $manifest -ModelName $Model
    $managedModelNames = @(Get-ManagedWhisperModelFileNames -Manifest $manifest)

    Write-Host "Whisper installer ($manifestVersion)"
    Write-Host "  Backend     : $resolvedBackend ($($backendDecision.Reason))"
    Write-Host "  Archive     : $($backendArtifact.fileName) ($(Get-ArtifactSizeHint -Artifact $backendArtifact))"
    Write-Host "  Model       : $Model -> $($modelArtifact.fileName) ($(Get-ArtifactSizeHint -Artifact $modelArtifact))"
    if ($NoVad) {
        Write-Host "  VAD model   : skipped (-NoVad)"
    }
    else {
        Write-Host "  VAD model   : $($manifest.vad.fileName) ($(Get-ArtifactSizeHint -Artifact $manifest.vad))"
    }
    Write-Host "  Destination : $Destination"

    $needBinaries = $Force.IsPresent -or (-not (Test-BinariesUpToDate -DestinationDir $Destination -ResolvedBackend $resolvedBackend -BackendArtifact $backendArtifact))
    $needModel = $Force.IsPresent -or (-not (Test-ModelUpToDate -DestinationDir $Destination -Artifact $modelArtifact))
    $staleManagedModels = @(Get-StaleManagedWhisperModels -DestinationDir $Destination -SelectedModelFileName ([string]$modelArtifact.fileName) -ManagedModelFileNames $managedModelNames)
    $needModelCleanup = $staleManagedModels.Count -gt 0
    $needVad = (-not $NoVad.IsPresent) -and ($Force.IsPresent -or (-not (Test-ModelUpToDate -DestinationDir $Destination -Artifact $manifest.vad)))

    if (-not $needBinaries -and -not $needModel -and -not $needVad -and -not $needModelCleanup) {
        Write-Host "All requested Whisper components ($resolvedBackend, model=$Model) are already installed and verified in '$Destination'. Skipping download/extraction (use -Force to reinstall)."
        if (-not $SkipSmokeTest -and -not $WhatIfPreference) {
            Invoke-WhisperSmokeTest -DestinationDir $Destination
        }
        return
    }

    $actionSummary = "Install Whisper ($resolvedBackend, model=$Model) artifacts to '$Destination'"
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
            $stagedModelPath = Copy-OrDownloadArtifact -Artifact $modelArtifact -StagingDir $stagingDir -SourceDir $SourceDir
        }
        else {
            Write-Host "Model $($modelArtifact.fileName) already installed and verified; skipping."
        }

        if ($needVad) {
            $stagedVadPath = Copy-OrDownloadArtifact -Artifact $manifest.vad -StagingDir $stagingDir -SourceDir $SourceDir
        }
        elseif (-not $NoVad) {
            Write-Host "VAD model $($manifest.vad.fileName) already installed and verified; skipping."
        }

        # Smoke-test the binaries we will use before making any changes to Destination.
        if (-not $SkipSmokeTest) {
            if ($needBinaries) {
                Write-Host "Running staging smoke test before updating '$Destination' ..."
                Invoke-WhisperSmokeTest -DestinationDir $stagedBinSourceDir
            }
            else {
                Invoke-WhisperSmokeTest -DestinationDir $Destination
            }
        }

        # All pre-install checks passed; now update Destination.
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
                version       = $manifestVersion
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
            $dstModel = Join-Path $Destination ([string]$modelArtifact.fileName)
            Copy-Item -LiteralPath $stagedModelPath -Destination $dstModel -Force
        }

        if ($needModelCleanup) {
            Remove-StaleManagedWhisperModels -DestinationDir $Destination -SelectedModelFileName ([string]$modelArtifact.fileName) -ManagedModelFileNames $managedModelNames
        }

        if ($needVad) {
            $dstVad = Join-Path $Destination ([string]$manifest.vad.fileName)
            Copy-Item -LiteralPath $stagedVadPath -Destination $dstVad -Force
        }

        Write-Host "Whisper ($resolvedBackend, model=$Model) installation complete in '$Destination'."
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
        -Model $Model `
        -Destination $Destination `
        -NoVad:$NoVad `
        -Force:$Force `
        -SourceDir $SourceDir `
        -ManifestPath $ManifestPath `
        -SkipSmokeTest:$SkipSmokeTest
}
