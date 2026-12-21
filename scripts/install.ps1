<#
.SYNOPSIS
    Installs ContextClip for the current Windows user and registers it with installed AI clients.

.DESCRIPTION
    One-command installer for ContextClip (PowerShell 5.1+ and 7+).
    In an interactive console with no options, choose a read-only update check or
    review an install/update with your chosen clients, extension and Whisper model.
    Press Enter to cancel. Options (including common options), console input/output
    redirection, PowerShell stream redirection, and a -NonInteractive PowerShell host
    use the unattended path.

    Connected local MCP clients can take screenshots, record the screen or microphone,
    and read any recording without confirmation.

      1. Gets the binaries:
         - From a clone (this script lives in <repo>\scripts): runs the documented
           `cargo build --workspace --release` and uses target\release.
         - Otherwise: downloads the GitHub release asset contextclip-windows-x64.zip and
           its contextclip-windows-x64.zip.sha256, and refuses to install unless the
           SHA-256 matches. Use -ReleaseDir for an offline copy and -Sha256 to pin a hash.
           -Update forces this release path (latest by default) even inside a clone, so a
           rerun updates the installed copy in place.
      2. Installs contextclip.exe and contextclip-mcp.exe in
         %LOCALAPPDATA%\contextclip\bin, plus the interpret-recordings skill and,
         unless -OmitExtensions is set, the Pi extension. Release installs also store
         release.json in the install root for version reporting.
      3. Optionally (-Whisper) runs scripts\install-whisper.ps1 for local transcription.
      4. Detects installed clients and registers the MCP server (and the skill / Pi extension):
         Pi and Gentle Shell, OpenCode, Codex, Antigravity and Claude Code. Each client's own CLI
         is used when it exists (claude mcp add, codex mcp add, agy mcp add); otherwise its config
         file is edited after a timestamped backup, keeping every unrelated setting.

    Reruns are idempotent: nothing already registered is added twice and unchanged files are not
    rewritten or backed up. -WhatIf prints the plan and changes nothing. The installer never
    prints client configuration contents or CLI output, so secrets in those files stay private.
    See docs/install.md for the exact files and commands per client.

.PARAMETER Clients
    'auto' (default: every detected client), 'all', 'none', or a list of
    pi, opencode, codex, antigravity, claude (aliases: gentle-shell, agy, claude-code).

.PARAMETER OmitExtensions
    Skip copying the Pi / Gentle Shell extension and adding its settings entry during install
    or update. Existing extensions are left in place. Does not change -Clients, MCP server
    registration, or skill installation. Cannot be combined with -Uninstall.

.PARAMETER Source
    'auto' (default: build when run from a clone, else download a release), 'build', or 'release'.

.PARAMETER Version
    Release tag to download (default 'latest').

.PARAMETER Update
    Update the installed copy from a GitHub release (latest by default) even when run from a
    clone. Equivalent to -Source release, and cannot be combined with -Source build.

.PARAMETER Repository
    GitHub repository that publishes the release (default JoseGomis299/contextclip).

.PARAMETER ReleaseDir
    Local folder containing contextclip-windows-x64.zip (+ .sha256) instead of downloading.

.PARAMETER Sha256
    Expected SHA-256 of the release zip. Overrides the .sha256 file published with it.

.PARAMETER InstallDir
    Install root (default %LOCALAPPDATA%\contextclip). Binaries go to <InstallDir>\bin.

.PARAMETER NoBuild
    From a clone, reuse the existing target\release binaries instead of running cargo.

.PARAMETER Whisper
    Also run scripts\install-whisper.ps1 (with -WhisperModel and -WhisperBackend).

.PARAMETER Uninstall
    Remove the client registrations, skill copies and installed binaries. Whisper files stay.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\install.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -Clients claude,codex -Whisper -WhatIf
#>
[CmdletBinding(SupportsShouldProcess = $true, PositionalBinding = $false)]
param(
    [string[]]$Clients = @('auto'),

    [switch]$OmitExtensions,

    [ValidateSet('auto', 'build', 'release')]
    [string]$Source = 'auto',

    [string]$Version = 'latest',

    [switch]$Update,

    [string]$Repository = 'JoseGomis299/contextclip',

    [string]$ReleaseDir,

    [string]$Sha256,

    [string]$InstallDir,

    [switch]$NoBuild,

    [switch]$Whisper,

    [ValidateSet('tiny', 'small', 'turbo')]
    [string]$WhisperModel = 'tiny',

    [ValidateSet('auto', 'cpu', 'cuda')]
    [string]$WhisperBackend = 'auto',

    [switch]$Uninstall
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:ServerName = 'contextclip'
$script:McpAccessNotice = 'Connected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation.'
$script:SkillName = 'interpret-recordings'
$script:ExtensionName = 'pi-contextclip'
$script:AssetName = 'contextclip-windows-x64.zip'
$script:ExeNames = @('contextclip.exe', 'contextclip-mcp.exe')
$script:KnownClients = @('pi', 'opencode', 'codex', 'antigravity', 'claude')
$script:ScriptRoot = $PSScriptRoot
$script:Cmdlet = $PSCmdlet
$script:Results = New-Object System.Collections.Generic.List[object]
$script:Stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
$script:UpdateRequested = [bool]$Update
$script:SourceExplicit = $PSBoundParameters.ContainsKey('Source')

# ---------------------------------------------------------------- general helpers

function Add-Result {
    param([string]$Client, [string]$Item, [string]$Status, [string]$Detail = '')
    $script:Results.Add([pscustomobject]@{ Client = $Client; Item = $Item; Status = $Status; Detail = $Detail })
}

function Get-WouldStatus {
    param([string]$Change)
    $verb = switch ($Change) { 'added' { 'add' } 'updated' { 'update' } 'removed' { 'remove' } default { $Change } }
    return "would $verb"
}

function Confirm-Change {
    param([string]$Target, [string]$Action)
    if ($null -eq $script:Cmdlet) { return -not $WhatIfPreference }
    return $script:Cmdlet.ShouldProcess($Target, $Action)
}

function Get-UserHome {
    if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) { return $env:USERPROFILE }
    return $HOME
}

function Resolve-FullPath {
    param([Parameter(Mandatory = $true)][string]$Path)
    return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
}

function Test-ReparsePoint {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return $false }
    $item = Get-Item -LiteralPath $Path -Force
    return [bool]($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint)
}

function Test-SamePath {
    param([string]$A, [string]$B)
    if ([string]::IsNullOrWhiteSpace($A) -or [string]::IsNullOrWhiteSpace($B)) { return $false }
    $na = [System.IO.Path]::GetFullPath($A).TrimEnd('\', '/')
    $nb = [System.IO.Path]::GetFullPath($B).TrimEnd('\', '/')
    return $na.Equals($nb, [System.StringComparison]::OrdinalIgnoreCase)
}

function Assert-SafeInstallDir {
    param([Parameter(Mandatory = $true)][string]$Path)
    if ($Path -match '[\*\?"%!\^&\|<>`]') {
        throw "Refusing unsafe install path '$Path': it contains wildcard or shell metacharacters."
    }
    if ($Path.StartsWith('\\')) {
        throw "Refusing unsafe install path '$Path': network and device paths are not supported."
    }
    if (-not [System.IO.Path]::IsPathRooted($Path) -or $Path -notmatch '^[A-Za-z]:\\') {
        throw "Refusing unsafe install path '$Path': use an absolute local path such as C:\Users\you\AppData\Local\contextclip."
    }
    $full = [System.IO.Path]::GetFullPath($Path).TrimEnd('\')
    if ($full -match '^[A-Za-z]:$') {
        throw "Refusing unsafe install path '$Path': a drive root is not allowed."
    }
    $protected = @(
        $env:SystemRoot, $env:windir, $env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramData,
        (Get-UserHome), $env:LOCALAPPDATA, $env:APPDATA, [System.IO.Path]::GetTempPath()
    )
    foreach ($p in $protected) {
        if (Test-SamePath $full $p) {
            throw "Refusing unsafe install path '$Path': it is a system or profile folder itself; use a dedicated subfolder."
        }
    }
    foreach ($p in @($env:SystemRoot, $env:windir, $env:ProgramFiles, ${env:ProgramFiles(x86)})) {
        if ([string]::IsNullOrWhiteSpace($p)) { continue }
        $root = [System.IO.Path]::GetFullPath($p).TrimEnd('\') + '\'
        if (($full + '\').StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Refusing unsafe install path '$Path': it is inside a system folder."
        }
    }
    foreach ($probe in @($full, (Join-Path $full 'bin'))) {
        if (Test-ReparsePoint $probe) {
            throw "Refusing unsafe install path '$Path': '$probe' is a symbolic link or junction."
        }
    }
    return $full
}

function Get-Sha256Lower {
    param([Parameter(Mandatory = $true)][string]$Path)
    # .NET directly: Windows PowerShell 5.1's Get-FileHash honours -WhatIf and returns nothing.
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($Path)
    try { return ([System.BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()) }
    finally { $stream.Dispose(); $sha.Dispose() }
}

function Get-DirectoryFingerprint {
    param([string]$Path, [string]$ExcludePattern)
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) { return $null }
    $root = [System.IO.Path]::GetFullPath($Path).TrimEnd('\') + '\'
    $parts = foreach ($f in @(Get-ChildItem -LiteralPath $Path -File -Recurse -Force | Sort-Object FullName)) {
        if ($ExcludePattern -and $f.Name -like $ExcludePattern) { continue }
        $f.FullName.Substring($root.Length).Replace('\', '/').ToLowerInvariant() + '|' + (Get-Sha256Lower $f.FullName)
    }
    return (@($parts) -join "`n")
}

function Copy-DirectoryFiles {
    param([string]$Source, [string]$Target, [string]$ExcludePattern)
    $root = [System.IO.Path]::GetFullPath($Source).TrimEnd('\') + '\'
    New-Item -ItemType Directory -Path $Target -Force -WhatIf:$false | Out-Null
    foreach ($f in @(Get-ChildItem -LiteralPath $Source -File -Recurse -Force)) {
        if ($ExcludePattern -and $f.Name -like $ExcludePattern) { continue }
        $dest = Join-Path $Target $f.FullName.Substring($root.Length)
        $parent = Split-Path -Parent $dest
        if (-not (Test-Path -LiteralPath $parent)) { New-Item -ItemType Directory -Path $parent -Force -WhatIf:$false | Out-Null }
        Copy-Item -LiteralPath $f.FullName -Destination $dest -Force -WhatIf:$false
    }
}

function New-BackupPath {
    param([string]$Path)
    $candidate = "$Path.contextclip-backup-$($script:Stamp)"
    $n = 1
    while (Test-Path -LiteralPath $candidate) {
        $candidate = "$Path.contextclip-backup-$($script:Stamp)-$n"
        $n++
    }
    return $candidate
}

function Write-TextFileWithBackup {
    param([string]$Path, [string]$Text, [switch]$NoBackup)
    $backup = $null
    $parent = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $parent)) { New-Item -ItemType Directory -Path $parent -Force -WhatIf:$false | Out-Null }
    if (-not $NoBackup -and (Test-Path -LiteralPath $Path -PathType Leaf)) {
        $backup = New-BackupPath $Path
        Copy-Item -LiteralPath $Path -Destination $backup -WhatIf:$false
    }
    $tmp = "$Path.contextclip-tmp"
    [System.IO.File]::WriteAllText($tmp, $Text, (New-Object System.Text.UTF8Encoding($false)))
    Move-Item -LiteralPath $tmp -Destination $Path -Force -WhatIf:$false
    return $backup
}

function ConvertTo-ProcessArgument {
    param([string]$Value)
    if ($Value.Length -gt 0 -and $Value -notmatch '[\s"]') { return $Value }
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    $slashes = 0
    foreach ($ch in $Value.ToCharArray()) {
        if ($ch -eq '\') { $slashes++; continue }
        if ($ch -eq '"') { [void]$sb.Append('\' * ($slashes * 2 + 1)); [void]$sb.Append('"'); $slashes = 0; continue }
        [void]$sb.Append('\' * $slashes); [void]$sb.Append($ch); $slashes = 0
    }
    [void]$sb.Append('\' * ($slashes * 2))
    [void]$sb.Append('"')
    return $sb.ToString()
}

function Get-ClientCli {
    param([string]$Name)
    $cmd = Get-Command -Name $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $cmd) { return $null }
    return $cmd.Source
}

# Runs a client CLI without a shell. Output is captured and never printed (it can contain secrets).
function Invoke-ClientCli {
    param([string]$Exe, [string[]]$Arguments, [int]$TimeoutMs = 120000)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.Arguments = (@($Arguments | ForEach-Object { ConvertTo-ProcessArgument $_ }) -join ' ')
    $psi.WorkingDirectory = (Get-UserHome)
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardInput = $true
    $psi.CreateNoWindow = $true
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    try {
        [void]$proc.Start()
        $proc.StandardInput.Close()
        $out = $proc.StandardOutput.ReadToEndAsync()
        $err = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit($TimeoutMs)) {
            try { $proc.Kill() } catch {}
            return [pscustomobject]@{ ExitCode = -1; StdOut = ''; StdErr = 'timed out' }
        }
        return [pscustomobject]@{ ExitCode = $proc.ExitCode; StdOut = $out.GetAwaiter().GetResult(); StdErr = $err.GetAwaiter().GetResult() }
    }
    finally {
        $proc.Dispose()
    }
}

function Test-TextMentionsPath {
    param([string]$Text, [string]$Path)
    if ([string]::IsNullOrEmpty($Text)) { return $false }
    foreach ($form in @($Path, $Path.Replace('\', '\\'), $Path.Replace('\', '/'))) {
        if ($Text.IndexOf($form, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
    }
    return $false
}

# ---------------------------------------------------------------- JSON helpers

function Test-JsonObject {
    param($Value)
    if ($null -eq $Value) { return $false }
    return ($Value.PSObject.BaseObject -is [System.Management.Automation.PSCustomObject])
}

function ConvertFrom-JsonText {
    param([string]$Text)
    # PowerShell 7.5+ would otherwise turn ISO date strings into DateTime and rewrite them.
    if ((Get-Command ConvertFrom-Json).Parameters.ContainsKey('DateKind')) {
        return ($Text | ConvertFrom-Json -DateKind String)
    }
    return ($Text | ConvertFrom-Json)
}

function Get-JsonMember {
    param($Object, [string]$Name)
    if (-not (Test-JsonObject $Object)) { return $null }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return , $prop.Value
}

function Set-JsonMember {
    param($Object, [string]$Name, $Value)
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -ne $prop) { $prop.Value = $Value }
    else { $Object | Add-Member -NotePropertyName $Name -NotePropertyValue $Value }
}

function Get-OrAddJsonObject {
    param($Object, [string]$Name)
    $value = Get-JsonMember $Object $Name
    if ($null -eq $value) {
        $value = [pscustomobject]@{}
        Set-JsonMember $Object $Name $value
        return $value
    }
    if (-not (Test-JsonObject $value)) { throw "'$Name' is not a JSON object" }
    return $value
}

# Reads a JSON config, lets $Mutate change it in memory, then writes it (with a backup) only when
# the mutation reports a change and the change is confirmed. Unparseable files are never touched.
function Update-JsonConfig {
    param(
        [string]$Client,
        [string]$Item,
        [string]$Path,
        [scriptblock]$Mutate,
        [string]$ManualHint,
        [switch]$NoBackup
    )
    if (Test-ReparsePoint $Path) {
        Add-Result $Client $Item 'skipped' "$Path is a link; not modified. $ManualHint"
        return
    }
    $root = [pscustomobject]@{}
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        $raw = [System.IO.File]::ReadAllText($Path)
        if (-not [string]::IsNullOrWhiteSpace($raw)) {
            try { $root = ConvertFrom-JsonText $raw }
            catch { $root = $null }
            if (-not (Test-JsonObject $root)) {
                Add-Result $Client $Item 'manual' "Could not parse $Path (comments or invalid JSON?); left unchanged. $ManualHint"
                return
            }
        }
    }
    try { $change = & $Mutate $root }
    catch {
        Add-Result $Client $Item 'manual' "Unexpected layout in ${Path}: $($_.Exception.Message); left unchanged. $ManualHint"
        return
    }
    if ($change -eq 'unchanged' -or $change -eq 'absent') {
        Add-Result $Client $Item $change $Path
        return
    }
    if ($change -eq 'foreign') {
        Add-Result $Client $Item 'manual' "$Path has a '$($script:ServerName)' entry that points to another command; left unchanged. $ManualHint"
        return
    }
    if (-not (Confirm-Change $Path "$change '$($script:ServerName)' ($Item)")) {
        Add-Result $Client $Item (Get-WouldStatus $change) $Path
        return
    }
    $json = ConvertTo-Json -InputObject $root -Depth 64
    $backup = Write-TextFileWithBackup -Path $Path -Text ($json + [Environment]::NewLine) -NoBackup:$NoBackup
    $detail = if ($backup) { "$Path (backup: $backup)" } else { $Path }
    Add-Result $Client $Item $change $detail
}

function Test-McpCommandEntry {
    # True only for an MCP entry whose command is exactly the MCP server installed here.
    # Anything else under the same name belongs to the user (another checkout, a manual setup).
    param($Entry, [string]$McpExe)
    if (-not (Test-JsonObject $Entry)) { return $false }
    $command = $Entry.PSObject.Properties['command']
    if ($null -eq $command -or $command.Value -isnot [string]) { return $false }
    return ($command.Value -eq $McpExe)
}

function Set-McpServersEntry {
    param($Root, [string]$McpExe, [switch]$Remove)
    $servers = Get-JsonMember $Root 'mcpServers'
    if ($Remove) {
        if (-not (Test-JsonObject $servers)) { return 'absent' }
        $existing = $servers.PSObject.Properties[$script:ServerName]
        if ($null -eq $existing) { return 'absent' }
        if (-not (Test-McpCommandEntry $existing.Value $McpExe)) { return 'foreign' }
        $servers.PSObject.Properties.Remove($script:ServerName)
        return 'removed'
    }
    $servers = Get-OrAddJsonObject $Root 'mcpServers'
    $existing = $servers.PSObject.Properties[$script:ServerName]
    if ($null -ne $existing) {
        if (Test-McpCommandEntry $existing.Value $McpExe) { return 'unchanged' }
        return 'foreign'
    }
    Set-JsonMember $servers $script:ServerName ([pscustomobject]@{ command = $McpExe })
    return 'added'
}

# ---------------------------------------------------------------- payload (build or release)

function Get-RepoRoot {
    if ([string]::IsNullOrWhiteSpace($script:ScriptRoot)) { return $null }
    $root = Split-Path -Parent $script:ScriptRoot
    if ((Test-Path -LiteralPath (Join-Path $root 'Cargo.toml') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $root 'crates\recorder-app\Cargo.toml') -PathType Leaf)) {
        return $root
    }
    return $null
}

function Invoke-CargoBuild {
    param([string]$RepoRoot)
    $cargo = Get-ClientCli 'cargo'
    if (-not $cargo) {
        throw "Rust 'cargo' was not found on PATH. Install Rust (https://rustup.rs) and the MSVC build tools, or rerun with -Source release."
    }
    Write-Host 'Building release binaries: cargo build --workspace --release'
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    Push-Location -LiteralPath $RepoRoot
    try {
        & $cargo build --workspace --release | Out-Host
        $code = $LASTEXITCODE
    }
    finally {
        Pop-Location
        $ErrorActionPreference = $previous
    }
    if ($code -ne 0) { throw "cargo build --workspace --release failed with exit code $code." }
}

function Save-Url {
    param([string]$Url, [string]$OutFile)
    try { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 } catch {}
    $previous = $ProgressPreference
    $ProgressPreference = 'SilentlyContinue'
    try {
        Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -Headers @{ 'User-Agent' = 'contextclip-installer' }
    }
    catch {
        throw "Download failed: $Url ($($_.Exception.Message)). Check -Version/-Repository, or run from a clone to build locally."
    }
    finally {
        $ProgressPreference = $previous
    }
}

function Read-ExpectedSha256 {
    param([string]$SumFile)
    if (-not (Test-Path -LiteralPath $SumFile -PathType Leaf)) {
        throw "Checksum file '$SumFile' not found; refusing to install an unverified release (pass -Sha256 to pin the hash)."
    }
    $line = ([System.IO.File]::ReadAllText($SumFile)).Trim()
    $tokens = @($line -split '\s+')
    $hash = $tokens[0].ToLowerInvariant()
    if ($hash -notmatch '^[0-9a-f]{64}$') { throw "Checksum file '$SumFile' does not start with a SHA-256 hash." }
    if ($tokens.Count -gt 1 -and $tokens[1].TrimStart('*') -ne $script:AssetName) {
        throw "Checksum file '$SumFile' is for '$($tokens[1])', not '$($script:AssetName)'."
    }
    return $hash
}

function Expand-SafeZip {
    param([string]$ZipPath, [string]$Destination)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $root = [System.IO.Path]::GetFullPath($Destination).TrimEnd('\') + '\'
    $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $targets = foreach ($entry in $archive.Entries) {
            $name = [string]$entry.FullName
            if ([string]::IsNullOrEmpty($name) -or $name.Contains(':') -or $name.StartsWith('/') -or $name.StartsWith('\')) {
                throw "Unsafe zip entry '$name' (Zip Slip); refusing to extract."
            }
            $full = [System.IO.Path]::GetFullPath((Join-Path $root $name.Replace('/', '\')))
            if (-not $full.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)) {
                throw "Unsafe zip entry '$name' resolves outside the staging folder (Zip Slip); refusing to extract."
            }
            [pscustomobject]@{ Entry = $entry; Full = $full }
        }
        foreach ($t in @($targets)) {
            if ([string]::IsNullOrEmpty($t.Entry.Name)) { New-Item -ItemType Directory -Path $t.Full -Force -WhatIf:$false | Out-Null; continue }
            New-Item -ItemType Directory -Path (Split-Path -Parent $t.Full) -Force -WhatIf:$false | Out-Null
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($t.Entry, $t.Full, $true)
        }
    }
    finally {
        $archive.Dispose()
    }
}

function New-Payload {
    param([string]$Mode, [string]$Root, [string]$BinDir, [string]$VersionLabel, [string]$MetaPath = '', [string]$VersionNumber = '')
    return [pscustomobject]@{
        Mode          = $Mode
        BinDir        = $BinDir
        ExtensionDir  = Join-Path $Root "extensions\$($script:ExtensionName)"
        SkillDir      = Join-Path $Root "skills\$($script:SkillName)"
        WhisperScript = Join-Path $Root 'scripts\install-whisper.ps1'
        Version       = $VersionLabel
        MetaPath      = $MetaPath
        VersionNumber = $VersionNumber
    }
}

function Get-InstalledVersion {
    param([string]$Root)
    $meta = Join-Path $Root 'release.json'
    if (-not (Test-Path -LiteralPath $meta -PathType Leaf)) { return $null }
    try { return [string]((Get-Content -Raw -LiteralPath $meta | ConvertFrom-Json).version) } catch { return $null }
}

function Assert-Payload {
    param($Payload)
    $required = @(
        (Join-Path $Payload.BinDir 'contextclip.exe'),
        (Join-Path $Payload.BinDir 'contextclip-mcp.exe'),
        (Join-Path $Payload.ExtensionDir 'index.ts'),
        (Join-Path $Payload.SkillDir 'SKILL.md')
    )
    foreach ($file in $required) {
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { throw "Install payload is incomplete: '$file' is missing." }
    }
}

function Get-ReleasePayload {
    param([string]$StagingDir)
    if ($Repository -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') { throw "Invalid -Repository '$Repository' (expected owner/name)." }
    if ($Version -notmatch '^[A-Za-z0-9_.-]+$') { throw "Invalid -Version '$Version'." }
    if ($Sha256 -and $Sha256.Trim().ToLowerInvariant() -notmatch '^[0-9a-f]{64}$') { throw 'Invalid -Sha256 (expected 64 hex characters).' }
    $zip = Join-Path $StagingDir $script:AssetName
    $sum = "$zip.sha256"
    if ($ReleaseDir) {
        $dir = Resolve-FullPath $ReleaseDir
        $srcZip = Join-Path $dir $script:AssetName
        if (-not (Test-Path -LiteralPath $srcZip -PathType Leaf)) { throw "Release asset '$srcZip' not found." }
        Copy-Item -LiteralPath $srcZip -Destination $zip -WhatIf:$false
        if (Test-Path -LiteralPath "$srcZip.sha256" -PathType Leaf) { Copy-Item -LiteralPath "$srcZip.sha256" -Destination $sum -WhatIf:$false }
        $origin = $dir
    }
    else {
        $base = if ($Version -eq 'latest') { "https://github.com/$Repository/releases/latest/download" } else { "https://github.com/$Repository/releases/download/$Version" }
        Write-Host "Downloading $base/$($script:AssetName) ..."
        Save-Url "$base/$($script:AssetName)" $zip
        if (-not $Sha256) { Save-Url "$base/$($script:AssetName).sha256" $sum }
        $origin = $base
    }
    $expected = if ($Sha256) { $Sha256.Trim().ToLowerInvariant() } else { Read-ExpectedSha256 $sum }
    $actual = Get-Sha256Lower $zip
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $($script:AssetName): expected $expected, got $actual. The file is corrupt or was tampered with; nothing was installed."
    }
    Write-Host "Verified SHA-256 $actual for $($script:AssetName)."
    $payloadRoot = Join-Path $StagingDir 'payload'
    Expand-SafeZip -ZipPath $zip -Destination $payloadRoot
    $label = 'release'
    $versionNumber = ''
    $meta = Join-Path $payloadRoot 'release.json'
    if (Test-Path -LiteralPath $meta -PathType Leaf) {
        try {
            $versionNumber = [string]((Get-Content -Raw -LiteralPath $meta | ConvertFrom-Json).version)
            $label = 'release ' + $versionNumber
        } catch {}
    }
    $payload = New-Payload -Mode 'release' -Root $payloadRoot -BinDir (Join-Path $payloadRoot 'bin') -VersionLabel "$label from $origin" -MetaPath $meta -VersionNumber $versionNumber
    Assert-Payload $payload
    return $payload
}

function Sync-ManagedDirectory {
    param([string]$Client, [string]$Item, [string]$Source, [string]$Target, [string]$ExcludePattern, [string]$BackupRoot)
    if (Test-ReparsePoint $Target) {
        Add-Result $Client $Item 'skipped' "$Target is a link; not modified."
        return
    }
    $want = Get-DirectoryFingerprint $Source $ExcludePattern
    $have = Get-DirectoryFingerprint $Target $ExcludePattern
    if ($null -ne $have -and $have -eq $want) {
        Add-Result $Client $Item 'unchanged' $Target
        return
    }
    $status = if ($null -eq $have) { 'added' } else { 'updated' }
    if (-not (Confirm-Change $Target "copy $Item")) {
        Add-Result $Client $Item (Get-WouldStatus $status) $Target
        return
    }
    $detail = $Target
    if ($null -ne $have) {
        if ($BackupRoot) {
            $backup = Join-Path $BackupRoot $Client
            New-Item -ItemType Directory -Path $backup -Force -WhatIf:$false | Out-Null
            $backup = Join-Path $backup (Split-Path -Leaf $Target)
            Move-Item -LiteralPath $Target -Destination $backup -WhatIf:$false
            $detail = "$Target (backup: $backup)"
        }
        else {
            Remove-Item -LiteralPath $Target -Recurse -Force -WhatIf:$false
        }
    }
    Copy-DirectoryFiles -Source $Source -Target $Target -ExcludePattern $ExcludePattern
    Add-Result $Client $Item $status $detail
}

function Install-Payload {
    param($Payload, [string]$Root, [switch]$OmitExtensions)
    $bin = Join-Path $Root 'bin'
    foreach ($exe in $script:ExeNames) {
        $src = Join-Path $Payload.BinDir $exe
        $dst = Join-Path $bin $exe
        if ((Test-Path -LiteralPath $dst -PathType Leaf) -and (Get-Sha256Lower $dst) -eq (Get-Sha256Lower $src)) {
            Add-Result 'install' $exe 'unchanged' $dst
            continue
        }
        $status = if (Test-Path -LiteralPath $dst) { 'updated' } else { 'added' }
        if (-not (Confirm-Change $dst "install $exe")) { Add-Result 'install' $exe (Get-WouldStatus $status) $dst; continue }
        New-Item -ItemType Directory -Path $bin -Force -WhatIf:$false | Out-Null
        try { Copy-Item -LiteralPath $src -Destination $dst -Force -WhatIf:$false }
        catch { throw "Could not replace '$dst' ($($_.Exception.Message)). Close ContextClip (tray icon > Exit) and rerun." }
        Add-Result 'install' $exe $status $dst
    }
    if ($Payload.MetaPath -and (Test-Path -LiteralPath $Payload.MetaPath -PathType Leaf)) {
        $dstMeta = Join-Path $Root 'release.json'
        if ((Test-Path -LiteralPath $dstMeta -PathType Leaf) -and (Get-Sha256Lower $dstMeta) -eq (Get-Sha256Lower $Payload.MetaPath)) {
            Add-Result 'install' 'release.json' 'unchanged' $dstMeta
        }
        else {
            $metaStatus = if (Test-Path -LiteralPath $dstMeta) { 'updated' } else { 'added' }
            if (-not (Confirm-Change $dstMeta 'install release.json')) { Add-Result 'install' 'release.json' (Get-WouldStatus $metaStatus) $dstMeta }
            else {
                New-Item -ItemType Directory -Path $Root -Force -WhatIf:$false | Out-Null
                Copy-Item -LiteralPath $Payload.MetaPath -Destination $dstMeta -Force -WhatIf:$false
                Add-Result 'install' 'release.json' $metaStatus $dstMeta
            }
        }
    }
    if (-not $OmitExtensions) {
        Sync-ManagedDirectory -Client 'install' -Item 'Pi extension' -Source $Payload.ExtensionDir -Target (Join-Path $Root "extensions\$($script:ExtensionName)") -ExcludePattern '*.test.ts'
    }
    Sync-ManagedDirectory -Client 'install' -Item 'skill' -Source $Payload.SkillDir -Target (Join-Path $Root "skills\$($script:SkillName)")
}

# ---------------------------------------------------------------- client detection

function Get-OpenCodeConfigPath {
    $base = if (-not [string]::IsNullOrWhiteSpace($env:XDG_CONFIG_HOME)) { $env:XDG_CONFIG_HOME } else { Join-Path (Get-UserHome) '.config' }
    $dir = Join-Path $base 'opencode'
    $json = Join-Path $dir 'opencode.json'
    $jsonc = Join-Path $dir 'opencode.jsonc'
    if (-not (Test-Path -LiteralPath $json) -and (Test-Path -LiteralPath $jsonc)) { return $jsonc }
    return $json
}

function Get-CodexHome {
    if (-not [string]::IsNullOrWhiteSpace($env:CODEX_HOME)) { return $env:CODEX_HOME }
    return (Join-Path (Get-UserHome) '.codex')
}

function Get-AntigravityConfigPath { return (Join-Path (Get-UserHome) '.gemini\config\mcp_config.json') }

function Get-PiAgentDirs {
    param([switch]$IncludeDefault)
    $userHome = Get-UserHome
    $candidates = @()
    if (-not [string]::IsNullOrWhiteSpace($env:PI_CODING_AGENT_DIR)) { $candidates += $env:PI_CODING_AGENT_DIR }
    $candidates += (Join-Path $userHome '.pi\agent')
    $candidates += (Join-Path $userHome '.gentle-shell\agent')
    $found = New-Object System.Collections.Generic.List[string]
    foreach ($c in $candidates) {
        if (-not (Test-Path -LiteralPath $c -PathType Container)) { continue }
        $dup = $false
        foreach ($f in $found) { if (Test-SamePath $f $c) { $dup = $true } }
        if (-not $dup) { $found.Add([System.IO.Path]::GetFullPath($c)) }
    }
    if ($found.Count -eq 0 -and $IncludeDefault) { $found.Add((Join-Path $userHome '.pi\agent')) }
    return @($found)
}

function Test-ClientDetected {
    param([string]$Client)
    $userHome = Get-UserHome
    switch ($Client) {
        'pi' { return ((Get-ClientCli 'pi') -or @(Get-PiAgentDirs).Count -gt 0) }
        'opencode' { return ((Get-ClientCli 'opencode') -or (Test-Path -LiteralPath (Split-Path -Parent (Get-OpenCodeConfigPath)) -PathType Container)) }
        'codex' { return ((Get-ClientCli 'codex') -or (Test-Path -LiteralPath (Get-CodexHome) -PathType Container)) }
        'antigravity' {
            return ((Get-ClientCli 'agy') -or
                (Test-Path -LiteralPath (Join-Path $userHome '.gemini\config') -PathType Container) -or
                (Test-Path -LiteralPath (Join-Path $userHome '.gemini\antigravity') -PathType Container))
        }
        'claude' { return ((Get-ClientCli 'claude') -or (Test-Path -LiteralPath (Join-Path $userHome '.claude') -PathType Container)) }
    }
    return $false
}

function Resolve-ClientSelection {
    param([string[]]$Requested)
    $aliases = @{ 'gentle-shell' = 'pi'; 'gentle' = 'pi'; 'agy' = 'antigravity'; 'claude-code' = 'claude' }
    $tokens = @($Requested | ForEach-Object { $_ -split '[,;\s]+' } | Where-Object { $_ } | ForEach-Object { $_.Trim().ToLowerInvariant() })
    if ($tokens.Count -eq 0) { $tokens = @('auto') }
    $modes = @($tokens | Where-Object { $_ -in @('auto', 'all', 'none') })
    if ($modes.Count -gt 0 -and $tokens.Count -gt 1) { throw "-Clients: use 'auto', 'all' or 'none' alone, or a list of $($script:KnownClients -join ', ')." }
    if ($modes.Count -gt 0) {
        switch ($modes[0]) {
            'none' { return @() }
            'all' { return $script:KnownClients }
            'auto' { return @($script:KnownClients | Where-Object { Test-ClientDetected $_ }) }
        }
    }
    $selected = New-Object System.Collections.Generic.List[string]
    foreach ($t in $tokens) {
        $name = if ($aliases.ContainsKey($t)) { $aliases[$t] } else { $t }
        if ($name -notin $script:KnownClients) { throw "Unknown client '$t'. Valid: $($script:KnownClients -join ', '), auto, all, none." }
        if (-not $selected.Contains($name)) { $selected.Add($name) }
    }
    return @($selected)
}

# ---------------------------------------------------------------- client registration

function Register-PiClient {
    param([string]$McpExe, [string]$ExtensionIndex, [switch]$Remove, [switch]$OmitExtensions)
    $entry = $ExtensionIndex.Replace('\', '/')
    foreach ($dir in @(Get-PiAgentDirs -IncludeDefault)) {
        $label = if ($dir -match '(?i)[\\/]\.gentle-shell[\\/]') { 'gentle-shell' } else { 'pi' }
        Update-JsonConfig -Client $label -Item 'MCP server' -Path (Join-Path $dir 'mcp.json') -ManualHint "Add mcpServers.$($script:ServerName).command = $McpExe" -NoBackup:$Remove -Mutate {
            param($root)
            Set-McpServersEntry -Root $root -McpExe $McpExe -Remove:$Remove
        }
        if ($OmitExtensions) { continue }
        Update-JsonConfig -Client $label -Item 'Pi extension' -Path (Join-Path $dir 'settings.json') -ManualHint "Add $entry to the extensions array" -NoBackup:$Remove -Mutate {
            param($root)
            $list = Get-JsonMember $root 'extensions'
            if ($null -ne $list -and $list -isnot [System.Array]) { throw "'extensions' is not an array" }
            $items = @(if ($null -ne $list) { $list })
            $ours = @($items | Where-Object { $_ -is [string] -and $_.Replace('\', '/') -ieq $entry })
            if ($Remove) {
                if ($ours.Count -eq 0) { return 'absent' }
                Set-JsonMember $root 'extensions' @($items | Where-Object { -not ($_ -is [string] -and $_.Replace('\', '/') -ieq $entry) })
                return 'removed'
            }
            if ($ours.Count -gt 0) { return 'unchanged' }
            $other = @($items | Where-Object { $_ -is [string] -and $_ -match "(?i)[\\/]$($script:ExtensionName)([\\/](index\.ts)?)?$" })
            if ($other.Count -gt 0) { return 'unchanged' }
            Set-JsonMember $root 'extensions' @($items + $entry)
            return 'added'
        }
    }
}

function Test-OpenCodeEntryOurs {
    param($Entry, [string]$McpExe)
    if (-not (Test-JsonObject $Entry)) { return $false }
    if ([string](Get-JsonMember $Entry 'type') -ne 'local') { return $false }
    $command = @(Get-JsonMember $Entry 'command')
    return ($command.Count -eq 1 -and [string]$command[0] -eq $McpExe)
}

function Register-OpenCodeClient {
    param([string]$McpExe, [switch]$Remove)
    $path = Get-OpenCodeConfigPath
    Update-JsonConfig -Client 'opencode' -Item 'MCP server' -Path $path -ManualHint "Add mcp.$($script:ServerName) = { type: local, command: [$McpExe] }" -NoBackup:$Remove -Mutate {
        param($root)
        $mcp = Get-JsonMember $root 'mcp'
        if ($null -ne $mcp -and -not (Test-JsonObject $mcp)) { throw "'mcp' is not a JSON object" }
        $servers = Get-JsonMember $mcp 'servers'
        $v2 = Test-JsonObject $servers
        $container = if ($v2) { $servers } else { $mcp }
        if ($Remove) {
            if ($null -eq $container) { return 'absent' }
            $existing = $container.PSObject.Properties[$script:ServerName]
            if ($null -eq $existing) { return 'absent' }
            if (-not (Test-OpenCodeEntryOurs $existing.Value $McpExe)) { return 'foreign' }
            $container.PSObject.Properties.Remove($script:ServerName)
            return 'removed'
        }
        if ($null -eq $container) { $container = Get-OrAddJsonObject $root 'mcp' }
        $existing = $container.PSObject.Properties[$script:ServerName]
        if ($null -ne $existing) {
            if (Test-OpenCodeEntryOurs $existing.Value $McpExe) { return 'unchanged' }
            return 'foreign'
        }
        $value = if ($v2) { [pscustomobject]@{ type = 'local'; command = @($McpExe) } } else { [pscustomobject]@{ type = 'local'; command = @($McpExe); enabled = $true } }
        Set-JsonMember $container $script:ServerName $value
        return 'added'
    }
}

function Update-CodexToml {
    param([string]$Path, [string]$McpExe, [switch]$Remove)
    $client = 'codex'
    $item = 'MCP server'
    $hint = "Add [mcp_servers.$($script:ServerName)] with command = `"$($McpExe.Replace('\', '\\'))`""
    if (Test-ReparsePoint $Path) { Add-Result $client $item 'skipped' "$Path is a link; not modified. $hint"; return }
    $text = if (Test-Path -LiteralPath $Path -PathType Leaf) { [System.IO.File]::ReadAllText($Path) } else { '' }
    $nl = if ($text.Contains("`r`n")) { "`r`n" } else { "`n" }
    $lines = New-Object System.Collections.Generic.List[string]
    foreach ($l in ($text -split "`r?`n")) { $lines.Add($l) }
    $name = '(?:"contextclip"|''contextclip''|contextclip)'
    $headerRx = "^\s*\[\s*mcp_servers\s*\.\s*$name\s*\]\s*(?:#.*)?$"
    $subRx = "^\s*\[\s*mcp_servers\s*\.\s*$name\s*\."
    $start = -1
    for ($i = 0; $i -lt $lines.Count; $i++) { if ($lines[$i] -match $headerRx) { $start = $i; break } }
    $tomlValue = '"' + $McpExe.Replace('\', '\\').Replace('"', '\"') + '"'
    $change = $null
    if ($start -lt 0) {
        if ($Remove) { Add-Result $client $item 'absent' $Path; return }
        if ($text -match 'contextclip') { Add-Result $client $item 'manual' "$Path mentions contextclip in an unsupported layout; left unchanged. $hint"; return }
        $prefix = if ($text.Length -eq 0) { '' } elseif ($text.EndsWith("`n")) { $nl } else { $nl + $nl }
        $newText = $text + $prefix + "[mcp_servers.$($script:ServerName)]" + $nl + "command = $tomlValue" + $nl
        $change = 'added'
    }
    else {
        $end = $lines.Count
        $ownEnd = $lines.Count
        for ($j = $start + 1; $j -lt $lines.Count; $j++) {
            if ($lines[$j] -match '^\s*\[') {
                if ($ownEnd -eq $lines.Count) { $ownEnd = $j }
                if ($lines[$j] -notmatch $subRx) { $end = $j; break }
            }
        }
        $cmdIndex = -1
        for ($k = $start + 1; $k -lt $ownEnd; $k++) { if ($lines[$k] -match '^\s*command\s*=') { $cmdIndex = $k; break } }
        $ours = $false
        if ($cmdIndex -ge 0) {
            $current = ($lines[$cmdIndex] -replace '^\s*command\s*=\s*', '') -replace '\s+#.*$', ''
            $value = $current.Trim()
            if ($value.StartsWith("'") -and $value.EndsWith("'") -and $value.Length -ge 2) { $value = $value.Substring(1, $value.Length - 2) }
            elseif ($value.StartsWith('"') -and $value.EndsWith('"') -and $value.Length -ge 2) { $value = $value.Substring(1, $value.Length - 2).Replace('\\', '\').Replace('\"', '"') }
            $ours = ($value -eq $McpExe)
        }
        if (-not $ours) {
            Add-Result $client $item 'manual' "$Path has a [mcp_servers.$($script:ServerName)] entry that points to another command; left unchanged. $hint"
            return
        }
        if ($Remove) {
            $lines.RemoveRange($start, $end - $start)
            while ($start -gt 0 -and $start -le $lines.Count -and [string]::IsNullOrWhiteSpace($lines[$start - 1]) -and ($start -eq $lines.Count -or [string]::IsNullOrWhiteSpace($lines[$start]))) { $lines.RemoveAt($start - 1); $start-- }
            $newText = ($lines -join $nl)
            $change = 'removed'
        }
        else {
            Add-Result $client $item 'unchanged' $Path
            return
        }
    }
    if (-not (Confirm-Change $Path "$change '$($script:ServerName)' (MCP server)")) { Add-Result $client $item (Get-WouldStatus $change) $Path; return }
    $backup = Write-TextFileWithBackup -Path $Path -Text $newText -NoBackup:$Remove
    $detail = if ($backup) { "$Path (backup: $backup)" } else { $Path }
    Add-Result $client $item $change $detail
}

function Register-CliClient {
    # Claude Code and Codex: `get` tells whether the entry exists; `add` registers; `remove` clears.
    param([string]$Client, [string]$Cli, [string]$McpExe, [string[]]$GetArgs, [string[]]$AddArgs, [string[]]$RemoveArgs, [switch]$Remove)
    $item = 'MCP server'
    $shown = "$(Split-Path -Leaf $Cli) mcp"
    if (-not (Confirm-Change $Client "register '$($script:ServerName)' with $shown")) {
        $verb = if ($Remove) { 'would remove' } else { 'would register' }
        Add-Result $Client $item $verb "via $shown"
        return
    }
    $get = Invoke-ClientCli $Cli $GetArgs
    $exists = $get.ExitCode -eq 0
    $ours = $exists -and (Test-TextMentionsPath $get.StdOut $McpExe)
    if ($exists -and -not $ours) {
        Add-Result $Client $item 'manual' "$shown reports a '$($script:ServerName)' entry for another command; left unchanged. Run '$shown remove' yourself to replace it, then rerun the installer."
        return
    }
    if ($Remove) {
        if (-not $exists) { Add-Result $Client $item 'absent' "via $shown"; return }
        $res = Invoke-ClientCli $Cli $RemoveArgs
        if ($res.ExitCode -ne 0) { Add-Result $Client $item 'failed' "$shown remove exited with $($res.ExitCode)"; return }
        Add-Result $Client $item 'removed' "via $shown remove"
        return
    }
    if ($ours) { Add-Result $Client $item 'unchanged' "via $shown"; return }
    $res = Invoke-ClientCli $Cli $AddArgs
    if ($res.ExitCode -ne 0) { Add-Result $Client $item 'failed' "$shown add exited with $($res.ExitCode)"; return }
    Add-Result $Client $item 'added' "via $shown add"
}

function Register-ClaudeClient {
    param([string]$McpExe, [switch]$Remove)
    $cli = Get-ClientCli 'claude'
    if (-not $cli) {
        $command = if ($Remove) { "claude mcp remove $($script:ServerName) --scope user" } else { "claude mcp add --scope user $($script:ServerName) -- '$McpExe'" }
        Add-Result 'claude' 'MCP server' 'manual' "claude CLI not found; run: $command"
        return
    }
    Register-CliClient -Client 'claude' -Cli $cli -McpExe $McpExe -Remove:$Remove `
        -GetArgs @('mcp', 'get', $script:ServerName) `
        -AddArgs @('mcp', 'add', '--scope', 'user', $script:ServerName, '--', $McpExe) `
        -RemoveArgs @('mcp', 'remove', $script:ServerName, '--scope', 'user')
}

function Register-CodexClient {
    param([string]$McpExe, [switch]$Remove)
    $cli = Get-ClientCli 'codex'
    if (-not $cli) {
        Update-CodexToml -Path (Join-Path (Get-CodexHome) 'config.toml') -McpExe $McpExe -Remove:$Remove
        return
    }
    Register-CliClient -Client 'codex' -Cli $cli -McpExe $McpExe -Remove:$Remove `
        -GetArgs @('mcp', 'get', $script:ServerName, '--json') `
        -AddArgs @('mcp', 'add', $script:ServerName, '--', $McpExe) `
        -RemoveArgs @('mcp', 'remove', $script:ServerName)
}

function Register-AntigravityClient {
    param([string]$McpExe, [switch]$Remove)
    $path = Get-AntigravityConfigPath
    $cli = Get-ClientCli 'agy'
    $mutate = { param($root) Set-McpServersEntry -Root $root -McpExe $McpExe -Remove:$Remove }
    if (-not $cli) {
        Update-JsonConfig -Client 'antigravity' -Item 'MCP server' -Path $path -Mutate $mutate -ManualHint "Run: agy mcp add $($script:ServerName) `"$McpExe`""
        return
    }
    # Read-only check of the file agy manages, so unchanged reruns do not call the CLI at all.
    $state = 'absent'
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        try {
            $root = ConvertFrom-JsonText ([System.IO.File]::ReadAllText($path))
            $entry = Get-JsonMember (Get-JsonMember $root 'mcpServers') $script:ServerName
            if (Test-JsonObject $entry) { $state = if ([string](Get-JsonMember $entry 'command') -eq $McpExe) { 'same' } else { 'different' } }
        }
        catch { $state = 'unknown' }
    }
    if ($state -eq 'different') {
        Add-Result 'antigravity' 'MCP server' 'manual' "$path has a '$($script:ServerName)' entry for another command; left unchanged. Run 'agy mcp remove $($script:ServerName)' yourself to replace it, then rerun the installer."
        return
    }
    if ($Remove) {
        if ($state -eq 'absent') { Add-Result 'antigravity' 'MCP server' 'absent' 'via agy mcp'; return }
        if (-not (Confirm-Change 'antigravity' "agy mcp remove $($script:ServerName)")) { Add-Result 'antigravity' 'MCP server' 'would remove' 'via agy mcp remove'; return }
        $res = Invoke-ClientCli $cli @('mcp', 'remove', $script:ServerName)
        if ($res.ExitCode -ne 0) { Add-Result 'antigravity' 'MCP server' 'failed' "agy mcp remove exited with $($res.ExitCode)"; return }
        Add-Result 'antigravity' 'MCP server' 'removed' 'via agy mcp remove'
        return
    }
    if ($state -eq 'same') { Add-Result 'antigravity' 'MCP server' 'unchanged' 'via agy mcp'; return }
    if (-not (Confirm-Change 'antigravity' "agy mcp add $($script:ServerName)")) { Add-Result 'antigravity' 'MCP server' 'would register' 'via agy mcp add'; return }
    $res = Invoke-ClientCli $cli @('mcp', 'add', $script:ServerName, $McpExe)
    if ($res.ExitCode -ne 0) { Add-Result 'antigravity' 'MCP server' 'failed' "agy mcp add exited with $($res.ExitCode)"; return }
    $status = if ($state -eq 'absent') { 'added' } else { 'updated' }
    Add-Result 'antigravity' 'MCP server' $status 'via agy mcp add (add or update)'
}

function Sync-ClientSkill {
    param([string]$Label, [string]$Target, [string]$SkillSource, [string]$BackupRoot, [switch]$Remove)
    if ($Remove) {
        if (-not (Test-Path -LiteralPath $Target)) { Add-Result $Label 'skill' 'absent' $Target; return }
        if (Test-ReparsePoint $Target) { Add-Result $Label 'skill' 'skipped' "$Target is a link; not removed."; return }
        $ours = Get-DirectoryFingerprint $SkillSource
        if ($null -eq $ours -or (Get-DirectoryFingerprint $Target) -ne $ours) { Add-Result $Label 'skill' 'skipped' "$Target differs from the installed copy; kept."; return }
        if (-not (Confirm-Change $Target 'remove skill')) { Add-Result $Label 'skill' 'would remove' $Target; return }
        Remove-Item -LiteralPath $Target -Recurse -Force -WhatIf:$false
        Add-Result $Label 'skill' 'removed' $Target
        return
    }
    if ($null -eq (Get-DirectoryFingerprint $SkillSource)) {
        $verb = if (Test-Path -LiteralPath $Target) { 'would update' } else { 'would add' }
        Add-Result $Label 'skill' $verb $Target
        return
    }
    Sync-ManagedDirectory -Client $Label -Item 'skill' -Source $SkillSource -Target $Target -BackupRoot $BackupRoot
}

function Invoke-ClientRegistration {
    param([string[]]$Selected, [string]$Root, [string]$SkillSource, [switch]$Remove, [switch]$OmitExtensions)
    $mcpExe = Join-Path $Root 'bin\contextclip-mcp.exe'
    $extIndex = Join-Path $Root "extensions\$($script:ExtensionName)\index.ts"
    $backupRoot = Join-Path $Root "backups\$($script:Stamp)"
    $userHome = Get-UserHome
    foreach ($client in $Selected) {
        try {
            switch ($client) {
                'pi' { Register-PiClient -McpExe $mcpExe -ExtensionIndex $extIndex -Remove:$Remove -OmitExtensions:$OmitExtensions }
                'opencode' { Register-OpenCodeClient -McpExe $mcpExe -Remove:$Remove }
                'codex' { Register-CodexClient -McpExe $mcpExe -Remove:$Remove }
                'antigravity' { Register-AntigravityClient -McpExe $mcpExe -Remove:$Remove }
                'claude' { Register-ClaudeClient -McpExe $mcpExe -Remove:$Remove }
            }
        }
        catch {
            Add-Result $client 'MCP server' 'failed' $_.Exception.Message
        }
    }
    # Skills: one shared Agent Skills copy (~/.agents/skills) read by Pi/Gentle Shell, OpenCode, Codex
    # and Antigravity, plus ~/.claude/skills for Claude Code.
    $shared = @($Selected | Where-Object { $_ -in @('pi', 'opencode', 'codex', 'antigravity') })
    if ($shared.Count -gt 0) {
        Sync-ClientSkill -Label 'agents-skills' -Target (Join-Path $userHome ".agents\skills\$($script:SkillName)") -SkillSource $SkillSource -BackupRoot $backupRoot -Remove:$Remove
    }
    if ($Selected -contains 'claude') {
        Sync-ClientSkill -Label 'claude' -Target (Join-Path $userHome ".claude\skills\$($script:SkillName)") -SkillSource $SkillSource -BackupRoot $backupRoot -Remove:$Remove
    }
}

# ---------------------------------------------------------------- whisper, uninstall, summary

function Invoke-WhisperSetup {
    param($Payload)
    $whisperScript = $Payload.WhisperScript
    $detail = "-Model $WhisperModel -Backend $WhisperBackend"
    if (-not (Test-Path -LiteralPath $whisperScript -PathType Leaf)) {
        Add-Result 'whisper' 'install-whisper.ps1' 'failed' "'$whisperScript' not found in the install payload."
        return
    }
    if (-not (Confirm-Change $whisperScript "install Whisper ($detail)")) {
        Add-Result 'whisper' 'install-whisper.ps1' 'would run' $detail
        return
    }
    try {
        & $whisperScript -Model $WhisperModel -Backend $WhisperBackend | Out-Host
        Add-Result 'whisper' 'install-whisper.ps1' 'ran' $detail
    }
    catch {
        Add-Result 'whisper' 'install-whisper.ps1' 'failed' $_.Exception.Message
    }
}

function Remove-OwnedItem {
    param([string]$Path, [string]$Item)
    if (-not (Test-Path -LiteralPath $Path)) { Add-Result 'install' $Item 'absent' $Path; return }
    if (Test-ReparsePoint $Path) { Add-Result 'install' $Item 'skipped' "$Path is a link; not removed."; return }
    if (-not (Confirm-Change $Path 'remove')) { Add-Result 'install' $Item 'would remove' $Path; return }
    try { Remove-Item -LiteralPath $Path -Recurse -Force -WhatIf:$false }
    catch { throw "Could not remove '$Path' ($($_.Exception.Message)). Close ContextClip and rerun." }
    Add-Result 'install' $Item 'removed' $Path
}

function Remove-EmptyFolder {
    param([string]$Path, [string]$Item)
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) { return }
    if (Test-ReparsePoint $Path) { return }
    if (@(Get-ChildItem -LiteralPath $Path -Force).Count -gt 0) { return }
    if (-not (Confirm-Change $Path 'remove empty folder')) { Add-Result 'install' $Item 'would remove' $Path; return }
    try { Remove-Item -LiteralPath $Path -Force -WhatIf:$false }
    catch { return }
    Add-Result 'install' $Item 'removed' $Path
}

function Remove-InstalledPayload {
    # Only the exact files and folders the installer copies are removed. With a custom -InstallDir
    # the same folders can hold the user's own binaries, extensions and skills: those are kept, and
    # a parent folder is removed only when the installer's entries were the only thing in it.
    param([string]$Root)
    foreach ($exe in $script:ExeNames) {
        Remove-OwnedItem -Path (Join-Path $Root "bin\$exe") -Item "bin\$exe"
    }
    Remove-OwnedItem -Path (Join-Path $Root "extensions\$($script:ExtensionName)") -Item 'Pi extension'
    Remove-OwnedItem -Path (Join-Path $Root "skills\$($script:SkillName)") -Item 'skill'
    Remove-OwnedItem -Path (Join-Path $Root 'release.json') -Item 'release.json'
    foreach ($sub in @('bin', 'extensions', 'skills')) {
        Remove-EmptyFolder -Path (Join-Path $Root $sub) -Item $sub
    }
}

function Write-Summary {
    Write-Host ''
    Write-Host 'Summary'
    Write-Host ('{0,-14} {1,-20} {2,-15} {3}' -f 'Client', 'Item', 'Status', 'Detail')
    foreach ($r in $script:Results) {
        Write-Host ('{0,-14} {1,-20} {2,-15} {3}' -f $r.Client, $r.Item, $r.Status, $r.Detail)
    }
}

function Get-InstallRoot {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) { throw 'LOCALAPPDATA is not set; run this installer in a normal Windows user session.' }
    $root = if ([string]::IsNullOrWhiteSpace($InstallDir)) { Join-Path $env:LOCALAPPDATA 'contextclip' } else { $InstallDir }
    return Assert-SafeInstallDir $root
}

function Resolve-InstallSource {
    param([string]$RepoRoot, [bool]$UseLatestRelease)
    $mode = $Source
    if ($UseLatestRelease) {
        if ($script:SourceExplicit -and $Source -eq 'build') {
            throw '-Update downloads a release; it cannot be combined with -Source build.'
        }
        $mode = 'release'
    }
    elseif ($mode -eq 'auto') { $mode = if ($RepoRoot) { 'build' } else { 'release' } }
    if ($mode -eq 'build' -and -not $RepoRoot) { throw '-Source build needs this script to run from a clone (scripts\install.ps1 next to Cargo.toml).' }
    return $mode
}

# ---------------------------------------------------------------- interactive entry

function Test-InteractiveConsole {
    if ($Host.Name -ne 'ConsoleHost' -or -not [Environment]::UserInteractive -or
        [Console]::IsInputRedirected -or [Console]::IsOutputRedirected) { return $false }

    # ConsoleHost can have real console handles even when launched with -NonInteractive.
    # Inspect startup switches only, not the command text or arguments to -File.
    $skipValue = $false
    foreach ($arg in ([Environment]::GetCommandLineArgs() | Select-Object -Skip 1)) {
        if ($skipValue) { $skipValue = $false; continue }
        if ($arg -notmatch '^[-/\u2013\u2014\u2015](.+)$') { break }
        $name = $Matches[1].ToLowerInvariant()
        if ($name.StartsWith('noni') -and 'noninteractive'.StartsWith($name)) { return $false }
        if ($name -in @('c', 'e', 'ec', 'f', 'commandwithargs', 'cwa') -or
            ($name.Length -ge 2 -and ('command'.StartsWith($name) -or 'file'.StartsWith($name))) -or
            ($name.Length -ge 2 -and 'encodedcommand'.StartsWith($name) -and $name -ne 'ex')) { break }
        $skipValue = $name -in @('ep', 'wd', 'in', 'out', 'ea') -or
            @('executionpolicy', 'windowstyle', 'version', 'workingdirectory', 'configurationname',
                'configurationfile', 'settingsfile', 'inputformat', 'outputformat', 'encodedarguments' |
                Where-Object { $_.StartsWith($name) }).Count -gt 0
    }
    return $true
}

function Test-UnredirectedInvocation {
    param([System.Management.Automation.InvocationInfo]$Invocation, [string]$ScriptPath)

    if ([string]::IsNullOrWhiteSpace($Invocation.Line)) {
        # PowerShell -File names the script itself and has no PowerShell call line.
        return $ScriptPath -and $Invocation.InvocationName -eq $ScriptPath
    }

    $tokens = $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseInput(
        ($Invocation.Line.TrimEnd("`r", "`n") + "`n"), [ref]$tokens, [ref]$errors)
    # InvocationInfo exposes only the first physical line. A redirect can be on the next one.
    if ($errors.Count -gt 0 -or $tokens.Kind -contains 'LineContinuation') { return $false }

    $offset = $Invocation.OffsetInLine - 1
    $command = $ast.Find({
        param($node)
        $node -is [System.Management.Automation.Language.CommandAst] -and $node.Extent.StartOffset -eq $offset
    }, $true)
    if ($null -eq $command) { return $false }

    for ($node = $command; $null -ne $node; $node = $node.Parent) {
        if ($node -is [System.Management.Automation.Language.CommandBaseAst] -and
            $node.Redirections.Count -gt 0) { return $false }
    }
    return $true
}

function Read-GuidedChoice {
    param([string]$Prompt)
    Write-Host "$Prompt " -NoNewline
    try { $line = [Console]::ReadLine() }
    catch [System.IO.IOException] { return '' }
    if ($null -eq $line) { return '' }
    return $line.Trim()
}

function ConvertTo-ReleaseVersion {
    param([string]$Tag)
    # This project publishes vMAJOR.MINOR.PATCH tags, with MAJOR.MINOR.PATCH in release.json.
    $number = $null
    if ($Tag -match '^v?(\d+\.\d+\.\d+)$' -and [version]::TryParse($Matches[1], [ref]$number)) { return $number }
    return $null
}

function Show-UpdateStatus {
    param([string]$Root)
    Write-Host '[2] Checking the latest release (metadata only)'
    $installed = Get-InstalledVersion $Root
    $hasInstall = (Test-Path -LiteralPath (Join-Path $Root 'release.json')) -or
        (Test-Path -LiteralPath (Join-Path $Root 'bin\contextclip.exe')) -or
        (Test-Path -LiteralPath (Join-Path $Root 'bin\contextclip-mcp.exe'))
    try {
        try { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 } catch {}
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repository/releases/latest" -Headers @{ 'User-Agent' = 'contextclip-installer' } -TimeoutSec 15
    }
    catch {
        throw "Unable to check for updates: $($_.Exception.Message)"
    }
    $tag = [string](Get-JsonMember $release 'tag_name')
    $latest = ConvertTo-ReleaseVersion $tag
    $current = ConvertTo-ReleaseVersion $installed
    if ($null -eq $latest) {
        if ($tag) { Write-Host "Latest release version unknown (tag: $tag)." }
        else { Write-Host 'Latest release version unknown (missing release tag).' }
    }
    elseif (-not $hasInstall) { Write-Host "Not installed. Latest release: $tag." }
    elseif ($null -eq $current) { Write-Host "Installed version unknown. Latest release: $tag." }
    elseif ($current -lt $latest) { Write-Host "Update available: $installed -> $tag." }
    elseif ($current -gt $latest) { Write-Host "Up to date: $installed (newer than $tag)." }
    else { Write-Host "Up to date: $installed (latest $tag)." }
}

function Get-GuidedInstallPlan {
    Write-Host ''
    Write-Host '=== ContextClip Installer ===' -ForegroundColor Cyan
    Write-Host '[1] Choose an action'
    Write-Host '  Press Enter at any prompt to cancel.'
    Write-Host '  1) Install or reinstall (use the default source)'
    Write-Host '  2) Install/update from the latest GitHub release'
    Write-Host '  3) Check for updates (read-only)'
    Write-Host '  0) Cancel'
    do {
        $action = Read-GuidedChoice 'Action [0]:'
        if (-not $action -or $action -eq '0') { Write-Host 'Cancelled. Nothing was changed.'; return }
        if ($action -notin @('1', '2', '3')) { Write-Host 'Choose 1, 2, 3 or 0.' }
    } until ($action -in @('1', '2', '3'))

    $root = Get-InstallRoot
    if ($action -eq '3') { Show-UpdateStatus $root; return }

    Write-Host ''
    Write-Host '[2] Choose components'
    $detected = @(Resolve-ClientSelection @('auto'))
    Write-Host "  Detected clients: $(if ($detected.Count) { $detected -join ', ' } else { '(none)' })"
    Write-Host "  MCP and skills: use auto (detected), none, all, or client names: $($script:KnownClients -join ', ')."
    Write-Host '  pi covers Pi and Gentle Shell.'
    while ($true) {
        $choice = Read-GuidedChoice 'Clients (comma-separated names; blank cancels):'
        if (-not $choice) { Write-Host 'Cancelled. Nothing was changed.'; return }
        try {
            $selected = @(if ($choice -eq 'auto') { $detected } else { Resolve-ClientSelection @($choice) })
            break
        }
        catch { Write-Host $_.Exception.Message -ForegroundColor Yellow }
    }

    do {
        $extension = Read-GuidedChoice 'Include the Pi / Gentle Shell extension, separately from MCP and skills? [y/n; blank cancels]:'
        if (-not $extension) { Write-Host 'Cancelled. Nothing was changed.'; return }
        if ($extension -notin @('y', 'yes', 'n', 'no')) { Write-Host 'Enter y or n.' }
    } until ($extension -in @('y', 'yes', 'n', 'no'))

    Write-Host '  Whisper model downloads (backend selected automatically; its download is separate):'
    Write-Host '    skip (leave Whisper untouched), tiny (~32 MB), small (~190 MB), turbo (~574 MB)'
    do {
        $model = Read-GuidedChoice 'Whisper model [skip/tiny/small/turbo; blank cancels]:'
        if (-not $model) { Write-Host 'Cancelled. Nothing was changed.'; return }
        $model = $model.ToLowerInvariant()
        if ($model -notin @('skip', 'tiny', 'small', 'turbo')) { Write-Host 'Enter skip, tiny, small or turbo.' }
    } until ($model -in @('skip', 'tiny', 'small', 'turbo'))

    $repoRoot = Get-RepoRoot
    $mode = Resolve-InstallSource $repoRoot ($action -eq '2')
    $includeExtension = $extension -in @('y', 'yes')
    $extensionSummary = if (-not $includeExtension) { 'skip (leave existing extension in place)' }
        elseif ('pi' -in $selected) { 'install and register with Pi / Gentle Shell' }
        else { 'copy only (Pi / Gentle Shell not selected)' }
    Write-Host ''
    Write-Host '[3] Review'
    Write-Host "  Install dir : $root"
    Write-Host "  Source      : $(if ($mode -eq 'build') { "local build ($repoRoot)" } else { 'latest GitHub release (SHA-256 verified)' })"
    Write-Host "  MCP / skills: $(if ($selected.Count) { $selected -join ', ' } else { '(none)' })"
    Write-Host "  Extension   : $extensionSummary"
    Write-Host "  Whisper     : $(if ($model -eq 'skip') { 'skip (leave existing Whisper in place)' } else { "$model (backend: $WhisperBackend)" })"
    Write-Host $script:McpAccessNotice
    if ((Read-GuidedChoice 'Apply changes? [y/N]:') -notin @('y', 'yes')) { Write-Host 'Cancelled. Nothing was changed.'; return }

    return @{
        Root = $root; RepoRoot = $repoRoot; Mode = $mode; Selected = $selected
        OmitExtensions = -not $includeExtension; Whisper = $model -ne 'skip'; WhisperModel = $model
    }
}

function Invoke-ContextClipInstall {
    param([hashtable]$Plan)
    if ($Plan) {
        $root = $Plan.Root
        $selected = $Plan.Selected
        $repoRoot = $Plan.RepoRoot
        $mode = $Plan.Mode
        $OmitExtensions = $Plan.OmitExtensions
        $Whisper = $Plan.Whisper
        $WhisperModel = $Plan.WhisperModel
        Write-Host ''
        Write-Host '[4] Installing' -ForegroundColor Cyan
    }
    else {
        if ($Uninstall -and $OmitExtensions) { throw '-OmitExtensions cannot be combined with -Uninstall.' }
        $root = Get-InstallRoot
        $selected = @(Resolve-ClientSelection $Clients)
        $repoRoot = Get-RepoRoot
        $mode = Resolve-InstallSource $repoRoot $script:UpdateRequested
    }

    Write-Host 'ContextClip installer'
    Write-Host "  Install dir : $root"
    Write-Host "  Clients     : $(if ($selected.Count) { $selected -join ', ' } else { '(none)' })"
    if ($Uninstall) {
        Write-Host '  Action      : uninstall'
        Invoke-ClientRegistration -Selected $selected -Root $root -SkillSource (Join-Path $root "skills\$($script:SkillName)") -Remove
        Remove-InstalledPayload -Root $root
    }
    else {
        Write-Host "  Source      : $mode$(if ($mode -eq 'build') { " ($repoRoot)" })"
        if (-not $Plan) { Write-Host $script:McpAccessNotice }
        $staging = $null
        try {
            $payload = $null
            if ($WhatIfPreference) {
                if ($mode -eq 'build' -and -not $NoBuild) { Add-Result 'install' 'binaries' 'would build' 'cargo build --workspace --release' }
                if ($mode -eq 'release') { Add-Result 'install' 'binaries' 'would download' "$($script:AssetName) (SHA-256 verified)" }
                if ($mode -eq 'build') { $payload = New-Payload -Mode 'build' -Root $repoRoot -BinDir (Join-Path $repoRoot 'target\release') -VersionLabel 'clone' }
            }
            elseif ($mode -eq 'build') {
                if (-not $NoBuild) { Invoke-CargoBuild $repoRoot }
                $payload = New-Payload -Mode 'build' -Root $repoRoot -BinDir (Join-Path $repoRoot 'target\release') -VersionLabel "clone $repoRoot"
                Assert-Payload $payload
            }
            else {
                $staging = Join-Path ([System.IO.Path]::GetTempPath()) ('vp-install-' + [Guid]::NewGuid().ToString('N'))
                New-Item -ItemType Directory -Path $staging -Force -WhatIf:$false | Out-Null
                $payload = Get-ReleasePayload -StagingDir $staging
            }
            # Under -WhatIf a clone that is already built still reports what would be copied.
            if (-not $WhatIfPreference -and $mode -eq 'release' -and $null -ne $payload -and $payload.VersionNumber) {
                $installedVersion = Get-InstalledVersion $root
                if ($installedVersion -and $installedVersion -ne $payload.VersionNumber) {
                    Write-Host "Updating installed release $installedVersion -> $($payload.VersionNumber)"
                }
                elseif ($installedVersion -eq $payload.VersionNumber) {
                    Write-Host "Installed release is already $($payload.VersionNumber); checking files."
                }
                else {
                    Write-Host "Installing release $($payload.VersionNumber)."
                }
            }
            if ($null -ne $payload -and (-not $WhatIfPreference -or (Test-Path -LiteralPath (Join-Path $payload.BinDir 'contextclip.exe')))) {
                Install-Payload -Payload $payload -Root $root -OmitExtensions:$OmitExtensions
            }
            $skillSource = Join-Path $root "skills\$($script:SkillName)"
            if ($WhatIfPreference -and $null -eq (Get-DirectoryFingerprint $skillSource) -and $null -ne $payload) { $skillSource = $payload.SkillDir }
            Invoke-ClientRegistration -Selected $selected -Root $root -SkillSource $skillSource -OmitExtensions:$OmitExtensions
            if ($Whisper) {
                if ($null -ne $payload) { Invoke-WhisperSetup $payload }
                else { Add-Result 'whisper' 'install-whisper.ps1' 'would run' "-Model $WhisperModel -Backend $WhisperBackend" }
            }
        }
        finally {
            if ($staging -and (Test-Path -LiteralPath $staging)) { Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue -WhatIf:$false }
        }
    }
    Write-Summary
    $failed = @($script:Results | Where-Object { $_.Status -eq 'failed' })
    $manual = @($script:Results | Where-Object { $_.Status -eq 'manual' })
    if ($manual.Count -gt 0) { Write-Host "$($manual.Count) item(s) need a manual step (see Detail)." }
    if ($failed.Count -gt 0) { throw "$($failed.Count) registration(s) failed; see the summary above." }
    if ($WhatIfPreference) { Write-Host 'WhatIf: nothing was changed.' }
    elseif (-not $Uninstall) { Write-Host 'Done. Restart your AI clients to load the contextclip MCP server.' }
}

if ($MyInvocation.InvocationName -ne '.') {
    if ($PSBoundParameters.Count -eq 0 -and -not $MyInvocation.ExpectingInput -and
        $MyInvocation.PipelineLength -le 1 -and (Test-InteractiveConsole) -and
        (Test-UnredirectedInvocation $MyInvocation $PSCommandPath)) {
        $plan = Get-GuidedInstallPlan
        if ($plan) { Invoke-ContextClipInstall -Plan $plan }
    }
    else { Invoke-ContextClipInstall }
}
