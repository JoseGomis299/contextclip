<#
.SYNOPSIS
    Packages the native Rust installer and the Windows release it downloads.

.DESCRIPTION
    Builds with the documented `cargo build --workspace --release` (skip with -NoBuild), then writes:

      <OutputDir>\video-prompting-installer.exe
      <OutputDir>\video-prompting-installer.exe.sha256
      <OutputDir>\video-prompting-windows-x64.zip
      <OutputDir>\video-prompting-windows-x64.zip.sha256   ("<sha256>  video-prompting-windows-x64.zip")
      <OutputDir>\install.ps1                              (copy of scripts\install.ps1)

    Zip layout:
      bin\video-prompting.exe, bin\video-prompting-mcp.exe
      extensions\pi-video-prompting\*   (without *.test.ts)
      skills\interpret-recordings\*
      scripts\install-whisper.ps1
      release.json                      ({ "name", "version", "asset" })

    It only creates local files. Publishing (for example `gh release upload <tag> <zip> <zip>.sha256 install.ps1`)
    stays a manual decision; `install.ps1` is copied next to the zip so the one-command clone-less
    install/update URL can use `releases/latest/download/install.ps1`.

.PARAMETER OutputDir
    Output folder (default <repo>\target\package).

.PARAMETER NoBuild
    Package the existing target\release binaries without running cargo.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1
#>
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$OutputDir,
    [switch]$NoBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$assetName = 'video-prompting-windows-x64.zip'
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path -LiteralPath (Join-Path $repoRoot 'crates\recorder-app\Cargo.toml') -PathType Leaf)) {
    throw "Run this script from a Video Prompting clone (expected $repoRoot\crates\recorder-app\Cargo.toml)."
}
if ([string]::IsNullOrWhiteSpace($OutputDir)) { $OutputDir = Join-Path $repoRoot 'target\package' }
$OutputDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDir)

if (-not $NoBuild) {
    $cargo = Get-Command -Name 'cargo' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $cargo) { throw "Rust 'cargo' was not found on PATH (or pass -NoBuild to package an existing build)." }
    Write-Host 'Building: cargo build --workspace --release'
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    Push-Location -LiteralPath $repoRoot
    try {
        & $cargo.Source build --workspace --release | Out-Host
        $code = $LASTEXITCODE
    }
    finally {
        Pop-Location
        $ErrorActionPreference = $previous
    }
    if ($code -ne 0) { throw "cargo build --workspace --release failed with exit code $code." }
}

$cargoToml = Get-Content -Raw -LiteralPath (Join-Path $repoRoot 'crates\recorder-app\Cargo.toml')
$version = if ($cargoToml -match '(?m)^\s*version\s*=\s*"([^"]+)"') { $Matches[1] } else { '0.0.0' }

# Relative path inside the zip -> source file.
$entries = [ordered]@{}
foreach ($exe in @('video-prompting.exe', 'video-prompting-mcp.exe')) {
    $path = Join-Path $repoRoot "target\release\$exe"
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing $path; build the release first." }
    $entries["bin/$exe"] = $path
}
foreach ($dir in @('extensions\pi-video-prompting', 'skills\interpret-recordings')) {
    $full = Join-Path $repoRoot $dir
    $root = [System.IO.Path]::GetFullPath($full).TrimEnd('\') + '\'
    foreach ($f in @(Get-ChildItem -LiteralPath $full -File -Recurse | Sort-Object FullName)) {
        if ($f.Name -like '*.test.ts') { continue }
        $entries[($dir + '\' + $f.FullName.Substring($root.Length)).Replace('\', '/')] = $f.FullName
    }
}
$entries['scripts/install-whisper.ps1'] = Join-Path $repoRoot 'scripts\install-whisper.ps1'

New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
$zipPath = Join-Path $OutputDir $assetName
$sumPath = "$zipPath.sha256"
foreach ($old in @($zipPath, $sumPath)) { if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force } }

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$stream = [System.IO.File]::Open($zipPath, [System.IO.FileMode]::CreateNew)
try {
    $zip = New-Object System.IO.Compression.ZipArchive($stream, [System.IO.Compression.ZipArchiveMode]::Create, $false)
    try {
        foreach ($name in $entries.Keys) {
            [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $entries[$name], $name, [System.IO.Compression.CompressionLevel]::Optimal)
        }
        $meta = [ordered]@{ name = 'video-prompting'; version = $version; asset = $assetName } | ConvertTo-Json
        $entry = $zip.CreateEntry('release.json')
        $writer = New-Object System.IO.StreamWriter($entry.Open(), (New-Object System.Text.UTF8Encoding($false)))
        try { $writer.Write($meta) } finally { $writer.Dispose() }
    }
    finally {
        $zip.Dispose()
    }
}
finally {
    $stream.Dispose()
}

$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText($sumPath, "$hash  $assetName`n", (New-Object System.Text.UTF8Encoding($false)))
$nativeName = 'video-prompting-installer.exe'
$nativeOut = Join-Path $OutputDir $nativeName
Copy-Item -LiteralPath (Join-Path $repoRoot "target\release\$nativeName") -Destination $nativeOut -Force
$nativeHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $nativeOut).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText("$nativeOut.sha256", "$nativeHash  $nativeName`n", (New-Object System.Text.UTF8Encoding($false)))
$installerOut = Join-Path $OutputDir 'install.ps1'
Copy-Item -LiteralPath (Join-Path $repoRoot 'scripts\install.ps1') -Destination $installerOut -Force

Write-Host "Packaged video-prompting $version"
Write-Host "  $zipPath"
Write-Host "  $sumPath"
Write-Host "  $installerOut"
Write-Host "  SHA-256 $hash"
Write-Host "  $nativeOut"
Write-Host "  $nativeOut.sha256"
Write-Host 'Upload all five files to a GitHub release when you decide to publish (not done by this script).'
