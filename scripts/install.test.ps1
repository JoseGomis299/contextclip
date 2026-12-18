<#
.SYNOPSIS
    Offline deterministic test suite for scripts/install.ps1 and scripts/package-release.ps1.

.DESCRIPTION
    Every case runs the scripts in a child PowerShell process whose USERPROFILE/HOME, APPDATA and
    LOCALAPPDATA point into a fresh temp "world", with PATH limited to fake client CLIs (claude,
    codex, agy, opencode, cargo) plus System32. The real profile and real client configs are never
    read or written. The temp root is deleted at the end.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot = Split-Path -Parent $ScriptDir
$InstallerPath = Join-Path $ScriptDir 'install.ps1'
$PackagerPath = Join-Path $ScriptDir 'package-release.ps1'
$PowerShellExe = (Get-Process -Id $PID).Path

$script:Passed = 0
$script:Failed = 0
$script:WorldCount = 0

function Assert-True {
    param([Parameter(Mandatory = $true)][bool]$Condition, [Parameter(Mandatory = $true)][string]$Message)
    if (-not $Condition) { throw "Assertion failed: $Message" }
}

function Assert-Equal {
    param($Actual, $Expected, [Parameter(Mandatory = $true)][string]$Message)
    if ($Actual -ne $Expected) { throw "Assertion failed: $Message (expected '$Expected', got '$Actual')" }
}

function Invoke-TestCase {
    param([Parameter(Mandatory = $true)][string]$Name, [Parameter(Mandatory = $true)][scriptblock]$Body)
    try {
        & $Body
        $script:Passed++
        Write-Host "[PASS] $Name" -ForegroundColor Green
    }
    catch {
        $script:Failed++
        Write-Host "[FAIL] ${Name}: $($_.Exception.Message)" -ForegroundColor Red
    }
}

function Write-Text {
    param([string]$Path, [string]$Text)
    $parent = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $parent)) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

function Read-Text { param([string]$Path) return [System.IO.File]::ReadAllText($Path) }

function Read-Json { param([string]$Path) return (Read-Text $Path | ConvertFrom-Json) }

function Get-Sha { param([string]$Path) return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant() }

function Get-TreeSnapshot {
    param([string]$Root)
    $base = [System.IO.Path]::GetFullPath($Root).TrimEnd('\') + '\'
    $items = foreach ($i in @(Get-ChildItem -LiteralPath $Root -Recurse -Force | Sort-Object FullName)) {
        $rel = $i.FullName.Substring($base.Length)
        # powershell.exe itself caches startup data under LOCALAPPDATA\Microsoft; not installer output.
        if ($rel -match '(^|[\\])AppData[\\]Local[\\]Microsoft([\\]|$)') { continue }
        if ($i.PSIsContainer) { "$rel/" } else { "$rel|$(Get-Sha $i.FullName)" }
    }
    return (@($items) -join "`n")
}

function Get-Backups {
    param([string]$Dir)
    if (-not (Test-Path -LiteralPath $Dir)) { return @() }
    return @(Get-ChildItem -LiteralPath $Dir -Force -File | Where-Object { $_.Name -like '*.video-prompting-backup-*' })
}

function Get-LogLines {
    param($World, [string]$Tool)
    $log = Join-Path $World.State "$Tool.log"
    if (-not (Test-Path -LiteralPath $log)) { return @() }
    return @(Get-Content -LiteralPath $log)
}

$FakeCli = @'
$tool = $args[0]
$rest = @()
if ($args.Count -gt 1) { $rest = @($args[1..($args.Count - 1)]) }
$state = $env:FAKE_CLI_STATE
Add-Content -LiteralPath (Join-Path $state "$tool.log") -Value ($rest -join ' ')
if ($tool -eq 'cargo') {
    if ($rest -contains 'build') {
        $dir = Join-Path (Get-Location).Path 'target\release'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Set-Content -LiteralPath (Join-Path $dir 'video-prompting.exe') -Value 'fake app build'
        Set-Content -LiteralPath (Join-Path $dir 'video-prompting-mcp.exe') -Value 'fake mcp build'
    }
    exit 0
}
if ($tool -eq 'agy') { $db = Join-Path $env:USERPROFILE '.gemini\config\mcp_config.json' } else { $db = Join-Path $state "$tool.servers.json" }
$root = [pscustomobject]@{ mcpServers = [pscustomobject]@{} }
if (Test-Path -LiteralPath $db) { $root = Get-Content -Raw -LiteralPath $db | ConvertFrom-Json }
if ($null -eq $root.PSObject.Properties['mcpServers']) { $root | Add-Member -NotePropertyName mcpServers -NotePropertyValue ([pscustomobject]@{}) }
$servers = $root.mcpServers
function Save { New-Item -ItemType Directory -Force -Path (Split-Path -Parent $db) | Out-Null; Set-Content -LiteralPath $db -Value ($root | ConvertTo-Json -Depth 20) }
if ($rest.Count -lt 2 -or $rest[0] -ne 'mcp') { exit 0 }
switch ($rest[1]) {
    'get' {
        $n = $rest[2]
        $entry = $servers.PSObject.Properties[$n]
        if ($null -eq $entry) { [Console]::Error.WriteLine("No MCP server found with name: $n"); exit 1 }
        "${n}:"
        "  Command: $($entry.Value.command)"
        '  Environment: API_TOKEN=sk-fake-CLI-SECRET-123'
        exit 0
    }
    'add' {
        $pos = @()
        $i = 2
        while ($i -lt $rest.Count) {
            $a = $rest[$i]
            if ($a -eq '--') { $pos += @($rest[($i + 1)..($rest.Count - 1)]); break }
            if ($a -in @('--scope', '-s', '--env', '-e', '--transport', '-t')) { $i += 2; continue }
            $pos += $a
            $i++
        }
        $n = $pos[0]
        if ($tool -eq 'claude' -and $null -ne $servers.PSObject.Properties[$n]) { [Console]::Error.WriteLine('already exists'); exit 1 }
        $servers.PSObject.Properties.Remove($n)
        $servers | Add-Member -NotePropertyName $n -NotePropertyValue ([pscustomobject]@{ command = $pos[1] })
        Save
        exit 0
    }
    'remove' {
        $n = $rest[2]
        if ($null -eq $servers.PSObject.Properties[$n]) { exit 1 }
        $servers.PSObject.Properties.Remove($n)
        Save
        exit 0
    }
    default { exit 0 }
}
'@

$WhisperStub = @'
[CmdletBinding(SupportsShouldProcess = $true)]
param([string]$Backend = 'auto', [string]$Model = 'tiny')
Add-Content -LiteralPath (Join-Path $env:FAKE_CLI_STATE 'whisper.log') -Value "-Model $Model -Backend $Backend"
Write-Host 'fake whisper installer ran'
'@

function New-World {
    param([string[]]$Cli = @(), [switch]$Repo, [switch]$Built)
    $script:WorldCount++
    $root = Join-Path $TestRoot ("w$($script:WorldCount)")
    $w = [pscustomobject]@{
        Root  = $root
        Home  = Join-Path $root 'home'
        Roaming = Join-Path $root 'home\AppData\Roaming'
        Local = Join-Path $root 'home\AppData\Local'
        Bin   = Join-Path $root 'fakebin'
        State = Join-Path $root 'state'
        Repo  = Join-Path $root 'repo'
    }
    foreach ($d in @($w.Home, $w.Roaming, $w.Local, $w.Bin, $w.State)) { New-Item -ItemType Directory -Path $d -Force | Out-Null }
    Write-Text (Join-Path $w.Bin 'fake-cli.ps1') $FakeCli
    $tools = @($Cli)
    if ($Repo) { $tools += 'cargo' }
    foreach ($tool in $tools) {
        Write-Text (Join-Path $w.Bin "$tool.cmd") ("@echo off`r`n`"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`" -NoProfile -ExecutionPolicy Bypass -File `"%~dp0fake-cli.ps1`" $tool %*`r`nexit /b %ERRORLEVEL%`r`n")
    }
    if ($Repo) {
        Write-Text (Join-Path $w.Repo 'Cargo.toml') "[workspace]`nmembers = [`"crates/*`"]`n"
        Write-Text (Join-Path $w.Repo 'crates\recorder-app\Cargo.toml') "[package]`nname = `"recorder-app`"`nversion = `"9.9.9`"`n"
        New-Item -ItemType Directory -Path (Join-Path $w.Repo 'scripts') -Force | Out-Null
        Copy-Item -LiteralPath $InstallerPath -Destination (Join-Path $w.Repo 'scripts\install.ps1')
        Copy-Item -LiteralPath $PackagerPath -Destination (Join-Path $w.Repo 'scripts\package-release.ps1')
        Write-Text (Join-Path $w.Repo 'scripts\install-whisper.ps1') $WhisperStub
        Copy-Item -LiteralPath (Join-Path $RepoRoot 'extensions') -Destination (Join-Path $w.Repo 'extensions') -Recurse
        Copy-Item -LiteralPath (Join-Path $RepoRoot 'skills') -Destination (Join-Path $w.Repo 'skills') -Recurse
        if ($Built) {
            Write-Text (Join-Path $w.Repo 'target\release\video-prompting.exe') 'prebuilt app'
            Write-Text (Join-Path $w.Repo 'target\release\video-prompting-mcp.exe') 'prebuilt mcp'
        }
    }
    return $w
}

function Invoke-World {
    param($World, [string]$Script, [string[]]$Arguments = @())
    foreach ($p in @($World.Home, $World.Local, $World.Roaming)) {
        if (-not $p.StartsWith($TestRoot, [System.StringComparison]::OrdinalIgnoreCase)) { throw "Refusing to run outside the test root: $p" }
    }
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $PowerShellExe
    $all = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $Script) + $Arguments
    $psi.Arguments = (@($all | ForEach-Object { if ($_ -match '[\s"]' -or $_.Length -eq 0) { '"' + ($_ -replace '"', '\"') + '"' } else { $_ } }) -join ' ')
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.WorkingDirectory = $World.Root
    $envs = $psi.EnvironmentVariables
    foreach ($name in @('XDG_CONFIG_HOME', 'CODEX_HOME', 'PI_CODING_AGENT_DIR', 'VIDEO_PROMPTING_APP', 'VIDEO_PROMPTING_LIBRARY', 'HOMEDRIVE', 'HOMEPATH')) {
        if ($envs.ContainsKey($name)) { $envs.Remove($name) }
    }
    $envs['USERPROFILE'] = $World.Home
    $envs['HOME'] = $World.Home
    $envs['APPDATA'] = $World.Roaming
    $envs['LOCALAPPDATA'] = $World.Local
    $envs['FAKE_CLI_STATE'] = $World.State
    $envs['PATH'] = "$($World.Bin);$env:SystemRoot\System32;$env:SystemRoot\System32\WindowsPowerShell\v1.0"
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $out = $proc.StandardOutput.ReadToEndAsync()
    $err = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit(240000)) {
        try { $proc.Kill() } catch {}
        throw 'Script timed out after 240 seconds.'
    }
    $stdout = $out.GetAwaiter().GetResult()
    $stderr = $err.GetAwaiter().GetResult()
    $result = [pscustomobject]@{
        ExitCode = $proc.ExitCode
        Stdout   = $stdout
        Stderr   = $stderr
        Combined = $stdout + "`n" + $stderr
    }
    $proc.Dispose()
    return $result
}

# The redirected runner cannot enter the wizard. For this smoke case only, give a child
# its own Windows console; supply scripted keystrokes as lines and capture the host UI.
function Invoke-ConsoleWorld {
    param($World, [string]$InputText, [switch]$WhatIf, [switch]$NonInteractive, [switch]$Bootstrap, [string]$Latest = 'v9.9.9', [string]$Redirect = '')
    $fixture = Join-Path $TestRoot ('console-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $fixture | Out-Null
    Write-Text (Join-Path $fixture 'input.txt') $InputText
    Write-Text (Join-Path $fixture 'options.json') (ConvertTo-Json @{
        Installer = Join-Path $World.Repo 'scripts\install.ps1'
        WhatIf = [bool]$WhatIf
        Bootstrap = [bool]$Bootstrap
        HostArgs = @(if ($NonInteractive) { '-NonInteractive' })
        Latest = $Latest
        Redirect = $Redirect
    })
    Write-Text (Join-Path $fixture 'console.ps1') @'
$ErrorActionPreference = 'Stop'
$fixture = $PSScriptRoot
$settings = Get-Content -Raw -LiteralPath (Join-Path $fixture 'options.json') | ConvertFrom-Json
function Invoke-RestMethod {
    param([string]$Uri, [hashtable]$Headers, [int]$TimeoutSec)
    Add-Content -LiteralPath (Join-Path $fixture 'requests.txt') $Uri
    if ($Uri -cne 'https://api.github.com/repos/JoseGomis299/video-prompting/releases/latest') { throw "Unexpected metadata request: $Uri" }
    if ($settings.Latest -eq 'offline') { throw 'fixture is offline' }
    [pscustomobject]@{ tag_name = $settings.Latest }
}
function Invoke-WebRequest {
    param([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing, [hashtable]$Headers)
    Add-Content -LiteralPath (Join-Path $fixture 'requests.txt') $Uri
    $name = $Uri -replace '^https://github\.com/JoseGomis299/video-prompting/releases/latest/download/', ''
    if ($name -notin @('video-prompting-windows-x64.zip', 'video-prompting-windows-x64.zip.sha256')) {
        throw "Unexpected asset request: $Uri"
    }
    Copy-Item -LiteralPath (Join-Path $env:FAKE_CLI_STATE $name) -Destination $OutFile
}

try {
    if ([Console]::IsInputRedirected -or [Console]::IsOutputRedirected) { throw 'Expected a real Windows console.' }
    [Console]::SetIn([IO.StringReader]::new([IO.File]::ReadAllText((Join-Path $fixture 'input.txt'))))
    Start-Transcript -LiteralPath (Join-Path $fixture 'stdout.txt') | Out-Null
    Write-Host '--- installer output ---'
    if ($settings.Bootstrap) { & ([scriptblock]::Create([IO.File]::ReadAllText($settings.Installer))) }
    elseif ($settings.WhatIf) { & $settings.Installer -WhatIf }
    elseif ($settings.Redirect) {
        $log = Join-Path $fixture 'redirected.txt'
        switch ($settings.Redirect) {
            'Output' { & $settings.Installer > $log }
            'All' { & $settings.Installer *> $log }
            'Continued' {
                & $settings.Installer `
                    *> $log
            }
        }
    }
    else { & $settings.Installer } # > in source is not necessarily a redirect.
    exit 0
}
catch {
    [IO.File]::WriteAllText((Join-Path $fixture 'stderr.txt'), $_.Exception.Message)
    exit 1
}
finally {
    if (Test-Path -LiteralPath (Join-Path $fixture 'stdout.txt')) {
        Write-Host '--- end installer output ---'
        Stop-Transcript | Out-Null
    }
}
'@
    Write-Text (Join-Path $fixture 'launch.ps1') @'
$ErrorActionPreference = 'Stop'
$options = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'options.json') | ConvertFrom-Json
$exe = (Get-Process -Id $PID).Path
$scriptFile = Join-Path $PSScriptRoot 'console.ps1'
$entry = if ($options.Bootstrap) { @('-Command', ('"& ''' + $scriptFile.Replace("'", "''") + '''"')) }
    else { @('-File', ('"' + $scriptFile + '"')) }
$arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass') + @($options.HostArgs) + $entry
$proc = Start-Process $exe -ArgumentList $arguments -WindowStyle Hidden -PassThru
if (-not $proc.WaitForExit(15000)) { $proc.Kill(); throw 'Console child timed out.' }
exit $proc.ExitCode
'@
    $result = Invoke-World $World (Join-Path $fixture 'launch.ps1')
    Assert-Equal $result.Stderr '' 'console launcher stderr'
    $errorPath = Join-Path $fixture 'stderr.txt'
    $capture = Join-Path $fixture 'stdout.txt'
    $requests = Join-Path $fixture 'requests.txt'
    $redirected = Join-Path $fixture 'redirected.txt'
    if ($Redirect) { Assert-True (Test-Path -LiteralPath $redirected -PathType Leaf) 'redirection created a log file' }
    $diagnostic = if (Test-Path -LiteralPath $errorPath) { Read-Text $errorPath } else { '' }
    Assert-True (Test-Path -LiteralPath $capture) "no console transcript (exit $($result.ExitCode)): $diagnostic"
    $transcript = Read-Text $capture
    Assert-True ($transcript -match '(?s)--- installer output ---\r?\n(.*?)--- end installer output ---') 'console transcript captured the installer'
    return [pscustomobject]@{
        ExitCode = $result.ExitCode
        Stdout = $Matches[1]
        Stderr = $diagnostic
        Redirected = if ($Redirect) { Read-Text $redirected } else { '' }
        Requests = if (Test-Path -LiteralPath $requests) { Read-Text $requests } else { '' }
    }
}

function Assert-Exit0 {
    param($Result, [string]$What)
    if ($Result.ExitCode -ne 0) { throw "$What exited with $($Result.ExitCode):`n$($Result.Combined)" }
}

function Add-ClientSeeds {
    param($World)
    $h = $World.Home
    Write-Text (Join-Path $h '.pi\agent\mcp.json') '{"mcpServers":{"other":{"command":"other.exe","env":{"TOKEN":"sk-pi-SECRET-456"}}}}'
    Write-Text (Join-Path $h '.pi\agent\settings.json') '{"theme":"dark","extensions":["C:/elsewhere/ext.ts"]}'
    New-Item -ItemType Directory -Path (Join-Path $h '.gentle-shell\agent') -Force | Out-Null
    Write-Text (Join-Path $h '.config\opencode\opencode.json') '{"$schema":"https://opencode.ai/config.json","theme":"system","mcp":{"other":{"type":"local","command":["other.exe"],"enabled":true}}}'
}

$TestRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('vp-install-test-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $TestRoot -Force | Out-Null

try {
    # Shared world for the install / idempotency / uninstall sequence.
    $main = New-World -Cli @('claude', 'codex', 'agy', 'opencode') -Repo
    Add-ClientSeeds $main
    $mainInstaller = Join-Path $main.Repo 'scripts\install.ps1'
    $vpRoot = Join-Path $main.Local 'video-prompting'
    $mcpExe = Join-Path $vpRoot 'bin\video-prompting-mcp.exe'
    $extEntry = (Join-Path $vpRoot 'extensions\pi-video-prompting\index.ts').Replace('\', '/')
    $originalPiMcp = Read-Text (Join-Path $main.Home '.pi\agent\mcp.json')
    $originalPiSettings = Read-Text (Join-Path $main.Home '.pi\agent\settings.json')
    $originalOpenCode = Read-Text (Join-Path $main.Home '.config\opencode\opencode.json')
    $script:first = $null

    Invoke-TestCase 'Clone install builds with cargo and installs binaries, extension and skill copies' {
        $script:first = Invoke-World $main $mainInstaller @()
        Assert-Exit0 $script:first 'install'
        Assert-Equal $script:first.Stderr '' 'redirected no-options stderr'
        Assert-True ($script:first.Stdout -match 'Done\.' -and $script:first.Stdout -notmatch 'Check for updates') 'redirected no-options run bypasses wizard'
        Assert-True ((Get-LogLines $main 'cargo') -contains 'build --workspace --release') 'cargo build --workspace --release should run'
        Assert-Equal (Read-Text (Join-Path $vpRoot 'bin\video-prompting.exe')).Trim() 'fake app build' 'app binary installed'
        Assert-Equal (Read-Text $mcpExe).Trim() 'fake mcp build' 'MCP binary installed'
        Assert-True (Test-Path -LiteralPath (Join-Path $vpRoot 'extensions\pi-video-prompting\index.ts')) 'Pi extension copied'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $vpRoot 'extensions\pi-video-prompting\extension.test.ts'))) 'test file not copied'
        Assert-True (Test-Path -LiteralPath (Join-Path $vpRoot 'skills\interpret-recordings\references\recording-format.md')) 'skill copied with references'
    }

    Invoke-TestCase 'Pi and Gentle Shell get the MCP server and extension; unrelated settings and secrets are preserved' {
        $mcp = Read-Json (Join-Path $main.Home '.pi\agent\mcp.json')
        Assert-Equal $mcp.mcpServers.'video-prompting'.command $mcpExe 'pi MCP command'
        Assert-Equal $mcp.mcpServers.other.env.TOKEN 'sk-pi-SECRET-456' 'unrelated pi server kept'
        $settings = Read-Json (Join-Path $main.Home '.pi\agent\settings.json')
        Assert-Equal $settings.theme 'dark' 'unrelated pi setting kept'
        Assert-Equal (@($settings.extensions) -join '|') "C:/elsewhere/ext.ts|$extEntry" 'pi extensions list'
        $gs = Read-Json (Join-Path $main.Home '.gentle-shell\agent\mcp.json')
        Assert-Equal $gs.mcpServers.'video-prompting'.command $mcpExe 'gentle-shell MCP command'
        Assert-Equal (@((Read-Json (Join-Path $main.Home '.gentle-shell\agent\settings.json')).extensions) -join '|') $extEntry 'gentle-shell extension'
        Assert-True (-not ($script:first.Combined -match 'SECRET')) 'installer output must never contain config or CLI secrets'
    }

    Invoke-TestCase 'Edited config files get a timestamped backup with the original bytes' {
        foreach ($pair in @(
                @((Join-Path $main.Home '.pi\agent\mcp.json'), $originalPiMcp),
                @((Join-Path $main.Home '.pi\agent\settings.json'), $originalPiSettings),
                @((Join-Path $main.Home '.config\opencode\opencode.json'), $originalOpenCode))) {
            $backups = @(Get-Backups (Split-Path -Parent $pair[0]) | Where-Object { $_.Name -like "$(Split-Path -Leaf $pair[0]).video-prompting-backup-*" })
            Assert-Equal $backups.Count 1 "one backup of $($pair[0])"
            Assert-Equal (Read-Text $backups[0].FullName) $pair[1] "backup content of $($pair[0])"
            Assert-True ($backups[0].Name -match '\.video-prompting-backup-\d{8}-\d{6}$') "timestamped backup name: $($backups[0].Name)"
        }
        Assert-Equal @(Get-Backups (Join-Path $main.Home '.gentle-shell\agent')).Count 0 'new files need no backup'
    }

    Invoke-TestCase 'OpenCode (V1 layout), Codex, Antigravity and Claude Code are registered with their own CLI or config' {
        $oc = Read-Json (Join-Path $main.Home '.config\opencode\opencode.json')
        Assert-Equal $oc.mcp.'video-prompting'.type 'local' 'opencode type'
        Assert-Equal (@($oc.mcp.'video-prompting'.command) -join '|') $mcpExe 'opencode command array'
        Assert-Equal $oc.mcp.'video-prompting'.enabled $true 'opencode V1 enabled'
        Assert-Equal $oc.theme 'system' 'opencode unrelated setting kept'
        Assert-Equal (@($oc.mcp.other.command) -join '|') 'other.exe' 'opencode unrelated server kept'
        Assert-True ((Get-LogLines $main 'claude') -contains "mcp add --scope user video-prompting -- $mcpExe") "claude mcp add: $((Get-LogLines $main 'claude') -join ' / ')"
        Assert-True ((Get-LogLines $main 'codex') -contains "mcp add video-prompting -- $mcpExe") "codex mcp add: $((Get-LogLines $main 'codex') -join ' / ')"
        Assert-True ((Get-LogLines $main 'agy') -contains "mcp add video-prompting $mcpExe") "agy mcp add: $((Get-LogLines $main 'agy') -join ' / ')"
        Assert-Equal @(Get-LogLines $main 'opencode').Count 0 'opencode CLI is not invoked'
        $skill = Join-Path $RepoRoot 'skills\interpret-recordings\SKILL.md'
        Assert-Equal (Get-Sha (Join-Path $main.Home '.agents\skills\interpret-recordings\SKILL.md')) (Get-Sha $skill) 'shared Agent Skills copy'
        Assert-Equal (Get-Sha (Join-Path $main.Home '.claude\skills\interpret-recordings\SKILL.md')) (Get-Sha $skill) 'Claude Code skill copy'
    }

    Invoke-TestCase 'Rerun is idempotent: no duplicates, no rewrites, no new backups, no CLI adds' {
        $before = Get-TreeSnapshot $main.Home
        $logCounts = @{}
        foreach ($t in @('claude', 'codex', 'agy')) { $logCounts[$t] = @(Get-LogLines $main $t).Count }
        $second = Invoke-World $main $mainInstaller @()
        Assert-Exit0 $second 'rerun'
        Assert-Equal (Get-TreeSnapshot $main.Home) $before 'home tree must be byte-identical after rerun'
        foreach ($t in @('claude', 'codex')) {
            $new = @(Get-LogLines $main $t | Select-Object -Skip $logCounts[$t])
            Assert-Equal ($new -join ' / ') ($(if ($t -eq 'claude') { 'mcp get video-prompting' } else { 'mcp get video-prompting --json' })) "$t rerun only checks"
        }
        Assert-Equal @(Get-LogLines $main 'agy').Count $logCounts['agy'] 'agy not called when already registered'
        Assert-True ($second.Combined -match 'unchanged') 'summary reports unchanged'
        Assert-True (-not ($second.Combined -match '\badded\b|\bupdated\b')) "nothing added or updated on rerun:`n$($second.Combined)"
        Assert-True (-not ($second.Combined -match 'SECRET')) 'no secrets printed on rerun'
    }

    Invoke-TestCase '-No still abbreviates -NoBuild with no Cargo invocation' {
        $w = New-World -Repo -Built
        $root = Join-Path $w.Local 'video-prompting'
        $r = Invoke-World $w (Join-Path $w.Repo 'scripts\install.ps1') @('-No', '-Clients', 'none')
        Assert-Exit0 $r 'legacy -No'
        Assert-Equal $r.Stderr '' 'legacy -No stderr'
        Assert-Equal @(Get-LogLines $w 'cargo').Count 0 'Cargo was not invoked'
        $row = '{0,-14} {1,-20} {2,-15} {3}'
        $expected = @(
            'Video Prompting installer'
            "  Install dir : $root"
            '  Clients     : (none)'
            "  Source      : build ($($w.Repo))"
            ''
            'Summary'
            ($row -f 'Client', 'Item', 'Status', 'Detail')
            ($row -f 'install', 'video-prompting.exe', 'added', (Join-Path $root 'bin\video-prompting.exe'))
            ($row -f 'install', 'video-prompting-mcp.exe', 'added', (Join-Path $root 'bin\video-prompting-mcp.exe'))
            ($row -f 'install', 'Pi extension', 'added', (Join-Path $root 'extensions\pi-video-prompting'))
            ($row -f 'install', 'skill', 'added', (Join-Path $root 'skills\interpret-recordings'))
            'Done. Restart your AI clients to load the video-prompting MCP server.'
            ''
        ) -join "`n"
        Assert-Equal ($r.Stdout -replace "`r`n", "`n") $expected 'legacy -No stdout'
        Assert-Equal (Read-Text (Join-Path $root 'bin\video-prompting.exe')) 'prebuilt app' 'reused prebuilt binary'
    }

    Invoke-TestCase '-OmitExtensions skips only the Pi extension, including in the WhatIf plan' {
        $w = New-World -Cli @('claude', 'codex') -Repo -Built
        Add-ClientSeeds $w
        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        $root = Join-Path $w.Local 'video-prompting'
        $mcp = Join-Path $root 'bin\video-prompting-mcp.exe'
        $pi = Join-Path $w.Home '.pi\agent'
        $gentle = Join-Path $w.Home '.gentle-shell\agent'
        $piSettings = Read-Text (Join-Path $pi 'settings.json')
        $argsForInstall = @('-NoBuild', '-Clients', 'pi,claude', '-OmitExtensions')

        $before = Get-TreeSnapshot $w.Root
        $plan = Invoke-World $w $installer ($argsForInstall + '-WhatIf')
        Assert-Exit0 $plan 'extension opt-out preview'
        Assert-Equal $plan.Stderr '' 'preview stderr'
        Assert-Equal (Get-TreeSnapshot $w.Root) $before 'preview writes no files, backups or CLI logs'
        Assert-True ($plan.Combined -match '(?m)^WhatIf: nothing was changed\.\r?$') 'preview reports no changes'
        Assert-True ($plan.Combined -match 'claude\s+MCP server\s+would register') 'preview includes MCP registration'
        Assert-True ($plan.Combined -notmatch 'Pi extension|settings\.json') 'preview excludes extension operations'

        $r = Invoke-World $w $installer $argsForInstall
        Assert-Exit0 $r 'install without extensions'
        Assert-Equal $r.Stderr '' 'install stderr'
        Assert-True ($r.Combined -match '(?m)^Done\. Restart your AI clients to load the video-prompting MCP server\.\r?$') 'success message'
        Assert-True ($r.Combined -notmatch 'Pi extension|settings\.json') 'summary excludes extension operations'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'extensions'))) 'no extension directory copied'
        Assert-Equal (Read-Text (Join-Path $pi 'settings.json')) $piSettings 'existing Pi settings untouched'
        Assert-Equal @(Get-Backups $pi | Where-Object { $_.Name -like 'settings.json.*' }).Count 0 'no settings backup'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $gentle 'settings.json'))) 'no Gentle Shell settings file created'
        foreach ($agent in @($pi, $gentle)) {
            Assert-Equal (Read-Json (Join-Path $agent 'mcp.json')).mcpServers.'video-prompting'.command $mcp "$agent MCP registration"
        }
        Assert-True ((Get-LogLines $w 'claude') -contains "mcp add --scope user video-prompting -- $mcp") 'Claude MCP registration'
        Assert-Equal @(Get-LogLines $w 'codex').Count 0 'unselected Codex not invoked'
        Assert-Equal (Read-Text (Join-Path $root 'bin\video-prompting.exe')) 'prebuilt app' 'app binary copied'
        Assert-Equal (Read-Text $mcp) 'prebuilt mcp' 'MCP binary copied'
        $skill = 'skills\interpret-recordings\SKILL.md'
        foreach ($base in @($root, (Join-Path $w.Home '.agents'), (Join-Path $w.Home '.claude'))) {
            Assert-Equal (Get-Sha (Join-Path $base $skill)) (Get-Sha (Join-Path $w.Repo $skill)) "$base skill copied"
        }
    }

    Invoke-TestCase '-WhatIf leaves files, configs and CLIs untouched' {
        $w = New-World -Cli @('claude', 'codex', 'agy') -Repo
        Add-ClientSeeds $w
        $before = Get-TreeSnapshot $w.Root
        $r = Invoke-World $w (Join-Path $w.Repo 'scripts\install.ps1') @('-WhatIf', '-Whisper')
        Assert-Exit0 $r 'WhatIf'
        Assert-Equal (Get-TreeSnapshot $w.Root) $before 'world tree unchanged (no build, files, logs or backups)'
        Assert-True ($r.Combined -match 'What ?if:') 'WhatIf messages shown (localized hosts print "Whatif:")'
        Assert-True ($r.Combined -match 'claude\s+MCP server\s+would register') 'plan lists CLI registrations'
        Assert-True ($r.Combined -match 'whisper\s+install-whisper\.ps1\s+would run') 'plan lists Whisper'
        Assert-True ($r.Combined -match 'would build') 'plan mentions the build'
        Assert-True ($r.Combined -match 'nothing was changed') 'WhatIf summary'
    }

    Invoke-TestCase 'Without client CLIs: Codex TOML and Antigravity JSON are edited with backups; Claude gets a manual step' {
        $w = New-World -Repo -Built
        $toml = "model = `"gpt-5`"`n`n[mcp_servers.other]`ncommand = `"other.exe`"`nenv = { TOKEN = `"sk-codex-SECRET-789`" }`n"
        Write-Text (Join-Path $w.Home '.codex\config.toml') $toml
        $agyJson = '{"mcpServers":{"other":{"serverUrl":"https://x.invalid/mcp","headers":{"Authorization":"Bearer sk-agy-SECRET"}}},"keep":1}'
        Write-Text (Join-Path $w.Home '.gemini\config\mcp_config.json') $agyJson
        New-Item -ItemType Directory -Path (Join-Path $w.Home '.claude') -Force | Out-Null
        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        $r = Invoke-World $w $installer @('-NoBuild')
        Assert-Exit0 $r 'fallback install'
        $mcp = Join-Path $w.Local 'video-prompting\bin\video-prompting-mcp.exe'
        $newToml = Read-Text (Join-Path $w.Home '.codex\config.toml')
        Assert-True ($newToml.StartsWith($toml)) 'existing TOML kept verbatim'
        Assert-True ($newToml.Contains("[mcp_servers.video-prompting]`ncommand = `"$($mcp.Replace('\', '\\'))`"")) "TOML table appended:`n$newToml"
        Assert-Equal (Read-Text (Get-Backups (Join-Path $w.Home '.codex'))[0].FullName) $toml 'TOML backup'
        $agy = Read-Json (Join-Path $w.Home '.gemini\config\mcp_config.json')
        Assert-Equal $agy.mcpServers.'video-prompting'.command $mcp 'antigravity command'
        Assert-Equal $agy.mcpServers.other.headers.Authorization 'Bearer sk-agy-SECRET' 'antigravity unrelated server kept'
        Assert-Equal $agy.keep 1 'antigravity unrelated key kept'
        Assert-True ($r.Combined -match 'claude\s+MCP server\s+manual') "claude manual step:`n$($r.Combined)"
        Assert-True (Test-Path -LiteralPath (Join-Path $w.Home '.claude\skills\interpret-recordings\SKILL.md')) 'claude skill still installed'
        Assert-True (-not ($r.Combined -match 'SECRET')) 'no secrets printed'

        $snapshot = Get-TreeSnapshot $w.Home
        Assert-Exit0 (Invoke-World $w $installer @('-NoBuild')) 'fallback rerun'
        Assert-Equal (Get-TreeSnapshot $w.Home) $snapshot 'fallback rerun leaves files unchanged'

        $stale = $newToml.Replace($mcp.Replace('\', '\\'), 'C:\\old\\video-prompting-mcp.exe')
        Write-Text (Join-Path $w.Home '.codex\config.toml') $stale
        $r2 = Invoke-World $w $installer @('-NoBuild', '-Clients', 'codex')
        Assert-Exit0 $r2 'entry pointing elsewhere'
        Assert-Equal (Read-Text (Join-Path $w.Home '.codex\config.toml')) $stale 'TOML entry for another command is kept byte-identical'
        Assert-True ($r2.Combined -match 'codex\s+MCP server\s+manual') "manual step for a foreign entry:`n$($r2.Combined)"
    }

    Invoke-TestCase 'OpenCode V2 layout is used when present; unparseable configs are left untouched' {
        $w = New-World -Repo -Built
        Write-Text (Join-Path $w.Home '.config\opencode\opencode.json') '{"mcp":{"servers":{"other":{"type":"local","command":["o.exe"]}}}}'
        Assert-Exit0 (Invoke-World $w (Join-Path $w.Repo 'scripts\install.ps1') @('-NoBuild', '-Clients', 'opencode')) 'opencode v2'
        $oc = Read-Json (Join-Path $w.Home '.config\opencode\opencode.json')
        Assert-Equal (@($oc.mcp.servers.'video-prompting'.command) -join '|') (Join-Path $w.Local 'video-prompting\bin\video-prompting-mcp.exe') 'V2 entry under mcp.servers'
        Assert-True ($null -eq $oc.mcp.servers.'video-prompting'.PSObject.Properties['enabled']) 'V2 entry has no V1 enabled flag'
        Assert-True ($null -eq $oc.mcp.PSObject.Properties['video-prompting']) 'no V1 duplicate'

        $w2 = New-World -Repo -Built
        $jsonc = "{`n  // my comment`n  `"theme`": `"x`",`n}`n"
        Write-Text (Join-Path $w2.Home '.config\opencode\opencode.json') $jsonc
        $r = Invoke-World $w2 (Join-Path $w2.Repo 'scripts\install.ps1') @('-NoBuild', '-Clients', 'opencode')
        Assert-Exit0 $r 'unparseable opencode'
        Assert-Equal (Read-Text (Join-Path $w2.Home '.config\opencode\opencode.json')) $jsonc 'unparseable config untouched'
        Assert-Equal @(Get-Backups (Join-Path $w2.Home '.config\opencode')).Count 0 'no backup when untouched'
        Assert-True ($r.Combined -match 'opencode\s+MCP server\s+manual') 'manual step reported'
    }

    Invoke-TestCase '-Clients registers only the chosen clients' {
        $w = New-World -Cli @('claude', 'codex', 'agy') -Repo -Built
        Add-ClientSeeds $w
        $piBefore = Read-Text (Join-Path $w.Home '.pi\agent\mcp.json')
        Assert-Exit0 (Invoke-World $w (Join-Path $w.Repo 'scripts\install.ps1') @('-NoBuild', '-Clients', 'codex')) 'codex only'
        Assert-True ((Get-LogLines $w 'codex') -contains "mcp add video-prompting -- $(Join-Path $w.Local 'video-prompting\bin\video-prompting-mcp.exe')") 'codex registered'
        Assert-Equal @(Get-LogLines $w 'claude').Count 0 'claude untouched'
        Assert-Equal @(Get-LogLines $w 'agy').Count 0 'agy untouched'
        Assert-Equal (Read-Text (Join-Path $w.Home '.pi\agent\mcp.json')) $piBefore 'pi untouched'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $w.Home '.claude'))) 'no claude skill'
        Assert-True (Test-Path -LiteralPath (Join-Path $w.Home '.agents\skills\interpret-recordings\SKILL.md')) 'codex reads the shared Agent Skills copy'
    }

    Invoke-TestCase 'package-release output installs offline from -ReleaseDir; tampered hashes are rejected' {
        $w = New-World -Repo -Built
        $out = Join-Path $w.Root 'dist'
        $p = Invoke-World $w (Join-Path $w.Repo 'scripts\package-release.ps1') @('-NoBuild', '-OutputDir', $out)
        Assert-Exit0 $p 'package'
        $zip = Join-Path $out 'video-prompting-windows-x64.zip'
        $sum = Read-Text "$zip.sha256"
        Assert-Equal $sum "$(Get-Sha $zip)  video-prompting-windows-x64.zip`n" 'sha256 file format'
        Assert-Equal (Get-Sha (Join-Path $out 'install.ps1')) (Get-Sha (Join-Path $w.Repo 'scripts\install.ps1')) 'install.ps1 copied next to the zip'
        $archive = [System.IO.Compression.ZipFile]::OpenRead($zip)
        try { $names = @($archive.Entries | ForEach-Object { $_.FullName }) } finally { $archive.Dispose() }
        foreach ($n in @('bin/video-prompting.exe', 'bin/video-prompting-mcp.exe', 'extensions/pi-video-prompting/index.ts', 'skills/interpret-recordings/SKILL.md', 'skills/interpret-recordings/references/recording-format.md', 'scripts/install-whisper.ps1', 'release.json')) {
            Assert-True ($names -contains $n) "zip contains $n"
        }
        Assert-True (-not ($names -match 'test\.ts$')) 'zip excludes tests'

        $standalone = Join-Path $w.Root 'standalone'
        New-Item -ItemType Directory -Path $standalone -Force | Out-Null
        Copy-Item -LiteralPath $InstallerPath -Destination (Join-Path $standalone 'install.ps1')
        $r = Invoke-World $w (Join-Path $standalone 'install.ps1') @('-ReleaseDir', $out, '-Clients', 'none')
        Assert-Exit0 $r 'release install'
        Assert-True ($r.Combined -match 'Verified SHA-256') 'hash verified'
        Assert-Equal (Read-Text (Join-Path $w.Local 'video-prompting\bin\video-prompting-mcp.exe')) 'prebuilt mcp' 'release binary installed'

        $w2 = New-World
        $bad = Join-Path $w2.Root 'bad'
        New-Item -ItemType Directory -Path $bad -Force | Out-Null
        Copy-Item -LiteralPath $zip -Destination $bad
        Write-Text (Join-Path $bad 'video-prompting-windows-x64.zip.sha256') (('0' * 64) + '  video-prompting-windows-x64.zip')
        Copy-Item -LiteralPath $InstallerPath -Destination (Join-Path $w2.Root 'install.ps1')
        $before = Get-TreeSnapshot $w2.Home
        $r2 = Invoke-World $w2 (Join-Path $w2.Root 'install.ps1') @('-ReleaseDir', $bad, '-Clients', 'all')
        Assert-True ($r2.ExitCode -ne 0) 'mismatch must fail'
        Assert-True ($r2.Combined -match 'SHA-256 mismatch') "mismatch message:`n$($r2.Combined)"
        Assert-Equal (Get-TreeSnapshot $w2.Home) $before 'nothing installed or registered after mismatch'
        $r3 = Invoke-World $w2 (Join-Path $w2.Root 'install.ps1') @('-ReleaseDir', $out, '-Sha256', ('a' * 64), '-Clients', 'none')
        Assert-True ($r3.ExitCode -ne 0 -and $r3.Combined -match 'SHA-256 mismatch') 'pinned -Sha256 mismatch rejected'
        Assert-Equal (Get-TreeSnapshot $w2.Home) $before 'nothing installed after pinned mismatch'
    }

    Invoke-TestCase '-Update forces the release path in a clone and updates an older install idempotently' {
        $w = New-World -Repo -Built
        $out = Join-Path $w.Root 'dist'
        $p = Invoke-World $w (Join-Path $w.Repo 'scripts\package-release.ps1') @('-NoBuild', '-OutputDir', $out)
        Assert-Exit0 $p 'package for update'

        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        Assert-Exit0 (Invoke-World $w $installer @('-NoBuild', '-Clients', 'pi')) 'seed clone install with default extension'
        $vpRoot = Join-Path $w.Local 'video-prompting'
        Write-Text (Join-Path $vpRoot 'bin\video-prompting.exe') 'old exe'
        Write-Text (Join-Path $vpRoot 'release.json') '{"name":"video-prompting","version":"0.0.1","asset":"video-prompting-windows-x64.zip"}'
        $cargoLog = @(Get-LogLines $w 'cargo')

        $r = Invoke-World $w $installer @('-Update', '-ReleaseDir', $out, '-Clients', 'none')
        Assert-Exit0 $r 'update from release'
        Assert-Equal (@(Get-LogLines $w 'cargo') -join '|') ($cargoLog -join '|') 'cargo is not run by -Update inside a clone'
        Assert-Equal (Read-Text (Join-Path $vpRoot 'bin\video-prompting.exe')) 'prebuilt app' 'release binary replaced the old install'
        $meta = Read-Json (Join-Path $vpRoot 'release.json')
        Assert-Equal ([string]$meta.version) '9.9.9' 'release.json installed in the install root'
        Assert-True ($r.Combined -match 'Updating installed release 0\.0\.1 -> 9\.9\.9') "version transition reported:`n$($r.Combined)"

        $before = Get-TreeSnapshot $w.Home
        $r2 = Invoke-World $w $installer @('-Update', '-ReleaseDir', $out, '-Clients', 'none')
        Assert-Exit0 $r2 'idempotent update'
        Assert-Equal (Get-TreeSnapshot $w.Home) $before 'update rerun leaves the home tree unchanged'
        Assert-True ($r2.Combined -match 'already 9\.9\.9') "same-version message:`n$($r2.Combined)"
        Assert-True (-not ($r2.Combined -match '\badded\b|\bupdated\b')) "update rerun reports only unchanged:`n$($r2.Combined)"

        $conflict = Invoke-World $w $installer @('-Update', '-Source', 'build', '-Clients', 'none')
        Assert-True ($conflict.ExitCode -ne 0 -and $conflict.Combined -match 'cannot be combined with -Source build') "-Update -Source build rejected:`n$($conflict.Combined)"

        $extension = Join-Path $vpRoot 'extensions\pi-video-prompting\index.ts'
        $settings = Join-Path $w.Home '.pi\agent\settings.json'
        $savedSettings = Read-Text $settings
        Write-Text $extension 'previously installed extension'
        Write-Text (Join-Path $vpRoot 'bin\video-prompting.exe') 'previously installed app'
        $r3 = Invoke-World $w $installer @('-Update', '-ReleaseDir', $out, '-Clients', 'pi', '-OmitExtensions')
        Assert-Exit0 $r3 'update with extension opt-out'
        Assert-Equal $r3.Stderr '' 'update stderr'
        Assert-True ($r3.Combined -notmatch 'Pi extension|settings\.json') 'update summary excludes extension operations'
        Assert-Equal (Read-Text (Join-Path $vpRoot 'bin\video-prompting.exe')) 'prebuilt app' 'release app updated'
        Assert-Equal (Read-Text $extension) 'previously installed extension' 'existing extension file left intact'
        Assert-Equal (Read-Text $settings) $savedSettings 'existing extension registration left intact'

        $u = Invoke-World $w $installer @('-Uninstall', '-Clients', 'pi')
        Assert-Exit0 $u 'uninstall after update'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $vpRoot 'release.json'))) 'release.json removed on uninstall'
        Assert-True (-not (Test-Path -LiteralPath $extension)) 'retained extension file removed on uninstall'
        Assert-Equal ((Read-Json $settings).extensions -join '|') '' 'retained extension registration removed on uninstall'
    }

    Invoke-TestCase 'Unsafe install paths are refused before anything is written' {
        $w = New-World -Repo -Built
        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        $before = Get-TreeSnapshot $w.Root
        foreach ($bad in @('C:\', $w.Home, $w.Local, (Join-Path $w.Local 'vp&calc'), 'relative\dir', (Join-Path $env:SystemRoot 'video-prompting'))) {
            $r = Invoke-World $w $installer @('-NoBuild', '-Clients', 'none', '-InstallDir', $bad)
            Assert-True ($r.ExitCode -ne 0) "must refuse '$bad'"
            Assert-True ($r.Combined -match 'Refusing unsafe install path') "refusal message for '$bad':`n$($r.Combined)"
        }
        Assert-Equal (Get-TreeSnapshot $w.Root) $before 'nothing written for refused paths'
    }

    Invoke-TestCase '-Uninstall with a custom -InstallDir keeps files it did not install' {
        $w = New-World -Repo -Built
        $custom = Join-Path $w.Home '.local'
        Write-Text (Join-Path $custom 'bin\user-tool.exe') 'user tool'
        Write-Text (Join-Path $custom 'skills\other-skill\SKILL.md') 'other skill'
        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        Assert-Exit0 (Invoke-World $w $installer @('-NoBuild', '-Clients', 'none', '-InstallDir', $custom)) 'custom install'
        Assert-True (Test-Path -LiteralPath (Join-Path $custom 'bin\video-prompting-mcp.exe')) 'installed into the custom dir'
        $r = Invoke-World $w $installer @('-Uninstall', '-Clients', 'none', '-InstallDir', $custom)
        Assert-Exit0 $r 'custom uninstall'
        Assert-Equal (Read-Text (Join-Path $custom 'bin\user-tool.exe')) 'user tool' 'user binary kept'
        Assert-Equal (Read-Text (Join-Path $custom 'skills\other-skill\SKILL.md')) 'other skill' 'user skill kept'
        foreach ($gone in @('bin\video-prompting.exe', 'bin\video-prompting-mcp.exe', 'extensions\pi-video-prompting', 'skills\interpret-recordings')) {
            Assert-True (-not (Test-Path -LiteralPath (Join-Path $custom $gone))) "$gone removed"
        }
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $custom 'extensions'))) 'extensions folder the installer created is removed once empty'
        Assert-True (Test-Path -LiteralPath $custom) 'pre-existing install root kept'
    }

    Invoke-TestCase 'Zip Slip entries and a missing checksum are refused before any write' {
        $w = New-World
        Copy-Item -LiteralPath $InstallerPath -Destination (Join-Path $w.Root 'install.ps1')
        $evilName = 'vp-evil-' + [Guid]::NewGuid().ToString('N') + '.txt'
        $slip = Join-Path $w.Root 'slip'
        New-Item -ItemType Directory -Path $slip -Force | Out-Null
        $zip = Join-Path $slip 'video-prompting-windows-x64.zip'
        $fs = [System.IO.File]::Open($zip, [System.IO.FileMode]::CreateNew)
        try {
            $archive = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create, $false)
            try {
                foreach ($n in @('bin/video-prompting.exe', 'bin/video-prompting-mcp.exe', 'extensions/pi-video-prompting/index.ts', 'skills/interpret-recordings/SKILL.md', "../../$evilName")) {
                    $s = $archive.CreateEntry($n).Open()
                    try { $b = [System.Text.Encoding]::UTF8.GetBytes('x'); $s.Write($b, 0, $b.Length) } finally { $s.Dispose() }
                }
            }
            finally { $archive.Dispose() }
        }
        finally { $fs.Dispose() }
        Write-Text "$zip.sha256" "$(Get-Sha $zip)  video-prompting-windows-x64.zip`n"
        $before = Get-TreeSnapshot $w.Home
        $r = Invoke-World $w (Join-Path $w.Root 'install.ps1') @('-ReleaseDir', $slip, '-Clients', 'all')
        Assert-True ($r.ExitCode -ne 0) 'Zip Slip archive must fail'
        Assert-True ($r.Combined -match 'Zip Slip') "Zip Slip message:`n$($r.Combined)"
        Assert-Equal (Get-TreeSnapshot $w.Home) $before 'nothing installed or registered after Zip Slip'
        $tempRoot = [System.IO.Path]::GetTempPath()
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $tempRoot $evilName))) 'no file escaped the staging folder'

        $nosum = Join-Path $w.Root 'nosum'
        New-Item -ItemType Directory -Path $nosum -Force | Out-Null
        Copy-Item -LiteralPath $zip -Destination $nosum
        $r2 = Invoke-World $w (Join-Path $w.Root 'install.ps1') @('-ReleaseDir', $nosum, '-Clients', 'all')
        Assert-True ($r2.ExitCode -ne 0) 'missing checksum must fail'
        Assert-True ($r2.Combined -match 'Checksum file') "missing checksum message:`n$($r2.Combined)"
        Assert-Equal (Get-TreeSnapshot $w.Home) $before 'nothing installed or registered without a checksum'
    }

    Invoke-TestCase 'A user-owned video-prompting MCP entry with another command is kept on install and uninstall' {
        $w = New-World -Cli @('claude') -Repo -Built
        $foreign = 'C:\dev\vp\video-prompting-mcp.exe'
        $foreignJson = $foreign.Replace('\', '\\')
        $piMcp = Join-Path $w.Home '.pi\agent\mcp.json'
        $ocPath = Join-Path $w.Home '.config\opencode\opencode.json'
        $tomlPath = Join-Path $w.Home '.codex\config.toml'
        Write-Text $piMcp "{`"mcpServers`":{`"video-prompting`":{`"command`":`"$foreignJson`"}}}"
        Write-Text $ocPath "{`"mcp`":{`"video-prompting`":{`"type`":`"local`",`"command`":[`"$foreignJson`"]}}}"
        Write-Text $tomlPath "[mcp_servers.video-prompting]`ncommand = `"$foreignJson`"`n"
        Write-Text (Join-Path $w.State 'claude.servers.json') "{`"mcpServers`":{`"video-prompting`":{`"command`":`"$foreignJson`"}}}"
        $files = @($piMcp, $ocPath, $tomlPath, (Join-Path $w.State 'claude.servers.json'))
        $original = @($files | ForEach-Object { Read-Text $_ })
        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        foreach ($runArgs in @(@('-NoBuild', '-Clients', 'pi,opencode,codex,claude'), @('-Uninstall', '-Clients', 'pi,opencode,codex,claude'))) {
            $r = Invoke-World $w $installer $runArgs
            Assert-Exit0 $r ($runArgs -join ' ')
            for ($i = 0; $i -lt $files.Count; $i++) {
                Assert-Equal (Read-Text $files[$i]) $original[$i] "$($files[$i]) kept byte-identical ($($runArgs[0]))"
            }
            foreach ($client in @('pi', 'opencode', 'codex', 'claude')) {
                Assert-True ($r.Combined -match "$client\s+MCP server\s+manual") "$client reports manual ($($runArgs[0])):`n$($r.Combined)"
            }
        }
        Assert-Equal @(Get-Backups (Split-Path -Parent $piMcp)).Count 0 'no backup of an untouched pi config'
        Assert-Equal @(Get-LogLines $w 'claude' | Where-Object { $_ -match '^mcp (add|remove)' }).Count 0 'claude entry never added or removed'
    }

    foreach ($redirect in @('Output', 'All', 'Continued')) {
        Invoke-TestCase "Windows console: $redirect redirection preserves unattended install" {
            $w = New-World -Repo
            $r = Invoke-ConsoleWorld $w '' -Redirect $redirect
            Assert-Equal $r.ExitCode 0 "$redirect redirection exit: $($r.Stderr)"
            Assert-Equal $r.Stderr '' "$redirect redirection stderr"
            Assert-Equal $r.Requests '' 'no metadata or asset requests'
            $expected = 'Done. Restart your AI clients to load the video-prompting MCP server.'
            if ($redirect -eq 'Output') {
                Assert-Equal $r.Redirected '' 'success stream log is empty (host output is not redirected)'
                $output = $r.Stdout
            }
            else {
                Assert-True ($r.Stdout -notmatch 'Done\.') 'all-stream redirection keeps completion out of the console'
                $output = $r.Redirected
            }
            Assert-True ($output -match ('(?m)^' + [regex]::Escape($expected) + '\r?$')) "missing completion for $redirect redirection; host output: $($r.Stdout)"
            Assert-True (($r.Stdout + $r.Redirected) -notmatch 'Check for updates|Cancelled\.') 'wizard never opens'
            Assert-Equal ((Get-LogLines $w 'cargo') -join '|') 'build --workspace --release' 'Cargo ran exactly once'
            $app = Join-Path $w.Local 'video-prompting\bin\video-prompting.exe'
            Assert-Equal (Read-Text $app).Trim() 'fake app build' 'normal install output was written'
        }
    }

    Invoke-TestCase 'Windows console: guided install, update check and unattended overrides' {
        $w = New-World -Repo -Built
        Add-ClientSeeds $w
        $package = Invoke-World $w (Join-Path $w.Repo 'scripts\package-release.ps1') @('-NoBuild', '-OutputDir', $w.State)
        Assert-Exit0 $package 'package update fixture'
        $root = Join-Path $w.Local 'video-prompting'
        $app = Join-Path $root 'bin\video-prompting.exe'
        $meta = Join-Path $root 'release.json'
        $pi = Join-Path $w.Home '.pi\agent'
        $open = Join-Path $w.Home '.config\opencode\opencode.json'
        $openOriginal = Read-Text $open
        $settings = Read-Text (Join-Path $pi 'settings.json')
        $keptModel = Join-Path $root 'whisper\keep.bin'
        Write-Text $keptModel 'previous model'
        $before = Get-TreeSnapshot $w.Root

        foreach ($inputText in @('', "\n", "1\nauto\nn\nskip\n", "2\nnone\ny\nturbo\n\n", "1\nnone\nn\nskip\nn\n", "1\nunknown-client")) {
            $r = Invoke-ConsoleWorld $w ($inputText.Replace('\n', [string][char]10))
            Assert-Equal $r.ExitCode 0 "cancel exit: $($r.Stderr)"
            Assert-Equal $r.Stderr '' 'cancel stderr'
            Assert-True ($r.Stdout -match '3\) Check for updates' -and $r.Stdout -match 'Cancelled\. Nothing was changed\.') "cancel output: $($r.Stdout)"
            if ($inputText -match 'unknown-client') { Assert-True ($r.Stdout -match "Unknown client 'unknown-client'") 'invalid selection diagnosed' }
            Assert-Equal $r.Requests '' 'no metadata or asset requests on cancel'
            Assert-Equal (Get-TreeSnapshot $w.Root) $before 'cancel preserves full fixture'
        }

        $metadataUrl = 'https://api.github.com/repos/JoseGomis299/video-prompting/releases/latest'
        $checkInput = "3" + [char]10
        foreach ($case in @(
            @{ Installed = ''; Latest = 'v9.9.9'; Expected = 'Not installed. Latest release: v9.9.9.' },
            @{ Installed = 'invalid'; Latest = 'v9.9.9'; Expected = 'Installed version unknown. Latest release: v9.9.9.' },
            @{ Installed = '9.9.8'; Latest = 'v9.9.9'; Expected = 'Update available: 9.9.8 -> v9.9.9.' },
            @{ Installed = '9.9.9'; Latest = 'v9.9.9'; Expected = 'Up to date: 9.9.9 (latest v9.9.9).' },
            @{ Installed = '9.10.0'; Latest = 'v9.9.9'; Expected = 'Up to date: 9.10.0 (newer than v9.9.9).' },
            @{ Installed = '9.9.9'; Latest = 'preview'; Expected = 'Latest release version unknown (tag: preview).' },
            @{ Installed = '9.9.9'; Latest = 'offline'; Expected = 'Unable to check for updates: fixture is offline' }
        )) {
            if ($case.Installed) { Write-Text $meta ('{"version":"' + $case.Installed + '"}') }
            $before = Get-TreeSnapshot $w.Root
            $r = Invoke-ConsoleWorld $w $checkInput -Latest $case.Latest
            if ($case.Latest -eq 'offline') {
                Assert-Equal $r.ExitCode 1 'offline status exit'
                Assert-Equal $r.Stderr $case.Expected 'offline diagnostic'
            }
            else {
                Assert-Equal $r.ExitCode 0 "version status exit: $($r.Stderr)"
                Assert-Equal $r.Stderr '' 'version status stderr'
                Assert-True ($r.Stdout -match ('(?m)^' + [regex]::Escape($case.Expected) + '\r?$')) "version status: $($r.Stdout)"
            }
            Assert-Equal $r.Requests.Trim() $metadataUrl 'only one metadata request'
            Assert-True ($r.Stdout -notmatch 'Apply changes|Downloading|Done\.') 'check never starts installation'
            Assert-Equal (Get-TreeSnapshot $w.Root) $before 'check preserves full fixture'
        }

        $r = Invoke-ConsoleWorld $w ([string]::Join([char]10, @('1','pi','n','skip','yes','')))
        Assert-Equal $r.ExitCode 0 "guided build exit: $($r.Stderr)"
        Assert-Equal $r.Stderr '' 'guided build stderr'
        Assert-True ($r.Stdout -match 'Detected clients: pi, opencode' -and $r.Stdout -match 'Done\.') 'detected clients and completion'
        Assert-True ($r.Stdout -match 'tiny \(~32 MB\), small \(~190 MB\), turbo \(~574 MB\)') 'model sizes shown'
        Assert-True ($r.Stdout -match 'MCP / skills: pi' -and $r.Stdout -match 'Extension   : skip' -and
            $r.Stdout -match 'Whisper     : skip' -and $r.Stdout -match 'Source      : local build') 'review shows effective choices'
        Assert-Equal $r.Requests '' 'guided build needs no network in fixture'
        Assert-Equal (Read-Text $app).Trim() 'fake app build' 'build is default in clone'
        Assert-Equal (Read-Json (Join-Path $pi 'mcp.json')).mcpServers.'video-prompting'.command (Join-Path $root 'bin\video-prompting-mcp.exe') 'selected Pi MCP applied'
        Assert-Equal (Read-Text $open) $openOriginal 'unselected detected client untouched'
        Assert-Equal (Read-Text (Join-Path $pi 'settings.json')) $settings 'extension setting left unchanged'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'extensions'))) 'extension files omitted'
        Assert-Equal (Read-Text $keptModel) 'previous model' 'skipping Whisper preserves existing model'
        Assert-Equal @(Get-LogLines $w 'whisper').Count 0 'skipping Whisper does not invoke setup'

        $assetUrl = 'https://github.com/JoseGomis299/video-prompting/releases/latest/download/video-prompting-windows-x64.zip'
        foreach ($model in @('tiny', 'small', 'turbo')) {
            $bootstrap = $model -eq 'turbo'
            $action = if ($bootstrap) { '1' } else { '2' }
            $r = Invoke-ConsoleWorld $w ([string]::Join([char]10, @($action,'auto','y',$model,'yes',''))) -Bootstrap:$bootstrap
            Assert-Equal $r.ExitCode 0 "guided update exit: $($r.Stderr)"
            Assert-Equal $r.Stderr '' 'guided update stderr'
            Assert-True ($r.Stdout -match 'Verified SHA-256' -and $r.Stdout -match 'Done\.') 'guided update verified and completed'
            Assert-Equal (($r.Requests.Trim() -split '\r?\n') -join '|') "$assetUrl|$assetUrl.sha256" 'guided update downloads zip and checksum'
            Assert-Equal (Read-Text $app) 'prebuilt app' 'update installed release rather than building'
            Assert-Equal (Read-Json $meta).version '9.9.9' 'release metadata installed'
            Assert-Equal @(Get-LogLines $w 'cargo').Count 1 'updates bypass cargo'
            Assert-Equal @(Get-LogLines $w 'whisper')[-1] "-Model $model -Backend auto" 'selected Whisper arguments'
        }
        $installedMcp = Join-Path $root 'bin\video-prompting-mcp.exe'
        Assert-Equal (Read-Json $open).mcp.'video-prompting'.command[0] $installedMcp 'detected OpenCode MCP applied'
        $extIndex = Join-Path $root 'extensions\pi-video-prompting\index.ts'
        Assert-True (Test-Path -LiteralPath $extIndex) 'extension installed when requested'
        Assert-True ((Read-Json (Join-Path $pi 'settings.json')).extensions -contains $extIndex.Replace('\', '/')) 'extension registered with Pi'

        $before = Get-TreeSnapshot $w.Root
        $r = Invoke-ConsoleWorld $w '' -WhatIf
        Assert-Equal $r.ExitCode 0 "explicit WhatIf exit: $($r.Stderr)"
        Assert-Equal $r.Stderr '' 'explicit WhatIf stderr'
        Assert-True ($r.Stdout -match 'WhatIf: nothing was changed\.' -and $r.Stdout -notmatch 'Check for updates') 'common option bypasses wizard'
        Assert-Equal $r.Requests '' 'WhatIf needs no network'
        Assert-Equal (Get-TreeSnapshot $w.Root) $before 'WhatIf preserves full fixture'

        $r = Invoke-ConsoleWorld $w '' -NonInteractive
        Assert-Equal $r.ExitCode 0 "host NonInteractive exit: $($r.Stderr)"
        Assert-Equal $r.Stderr '' 'host NonInteractive stderr'
        Assert-True ($r.Stdout -match 'Done\.' -and $r.Stdout -notmatch 'Check for updates') 'host flag bypasses wizard on a console'
        Assert-Equal $r.Requests '' 'host noninteractive clone build needs no network'
        Assert-Equal @(Get-LogLines $w 'cargo').Count 2 'host NonInteractive preserves automatic build'
    }

    Invoke-TestCase '-Whisper reuses scripts\install-whisper.ps1 with the chosen model and backend' {
        $w = New-World -Repo -Built
        $r = Invoke-World $w (Join-Path $w.Repo 'scripts\install.ps1') @('-NoBuild', '-Clients', 'none', '-Whisper', '-WhisperModel', 'small', '-WhisperBackend', 'cpu')
        Assert-Exit0 $r 'whisper'
        Assert-Equal ((Get-LogLines $w 'whisper') -join '|') '-Model small -Backend cpu' 'whisper installer arguments'
        $r2 = Invoke-World $w (Join-Path $w.Repo 'scripts\install.ps1') @('-NoBuild', '-Clients', 'none')
        Assert-Exit0 $r2 'no whisper'
        Assert-Equal @(Get-LogLines $w 'whisper').Count 1 'whisper only runs with -Whisper'
    }

    Invoke-TestCase '-Uninstall rejects -OmitExtensions before changing files, configs or state' {
        $w = New-World -Repo -Built
        Add-ClientSeeds $w
        $installer = Join-Path $w.Repo 'scripts\install.ps1'
        Assert-Exit0 (Invoke-World $w $installer @('-NoBuild', '-Clients', 'pi')) 'seed Pi with default extension'
        $before = Get-TreeSnapshot $w.Root

        $r = Invoke-World $w $installer @('-Uninstall', '-Clients', 'pi', '-OmitExtensions')
        Assert-True ((Get-TreeSnapshot $w.Root) -ceq $before) "rejected uninstall leaves the fixture unchanged (actual exit $($r.ExitCode))"
        Assert-Equal $r.ExitCode 1 'incompatible uninstall exit'
        Assert-Equal $r.Stdout '' 'incompatible uninstall stdout'
        Assert-True ($r.Stderr -cmatch '(?m)^-OmitExtensions cannot be combined with -Uninstall\.\r?$') 'diagnostic names both incompatible switches'
    }

    Invoke-TestCase '-Uninstall removes registrations, skills and binaries but keeps unrelated settings and Whisper' {
        $whisperFile = Join-Path $vpRoot 'whisper\keep.bin'
        Write-Text $whisperFile 'model'
        $r = Invoke-World $main $mainInstaller @('-Uninstall')
        Assert-Exit0 $r 'uninstall'
        $mcp = Read-Json (Join-Path $main.Home '.pi\agent\mcp.json')
        Assert-True ($null -eq $mcp.mcpServers.PSObject.Properties['video-prompting']) 'pi MCP entry removed'
        Assert-Equal $mcp.mcpServers.other.env.TOKEN 'sk-pi-SECRET-456' 'pi unrelated server kept'
        Assert-Equal (@((Read-Json (Join-Path $main.Home '.pi\agent\settings.json')).extensions) -join '|') 'C:/elsewhere/ext.ts' 'pi extension entry removed'
        $oc = Read-Json (Join-Path $main.Home '.config\opencode\opencode.json')
        Assert-True ($null -eq $oc.mcp.PSObject.Properties['video-prompting']) 'opencode entry removed'
        Assert-True ($null -ne $oc.mcp.PSObject.Properties['other']) 'opencode unrelated server kept'
        Assert-True ((Get-LogLines $main 'claude') -contains 'mcp remove video-prompting --scope user') 'claude remove'
        Assert-True ((Get-LogLines $main 'codex') -contains 'mcp remove video-prompting') 'codex remove'
        Assert-True ((Get-LogLines $main 'agy') -contains 'mcp remove video-prompting') 'agy remove'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $main.Home '.agents\skills\interpret-recordings'))) 'shared skill removed'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $main.Home '.claude\skills\interpret-recordings'))) 'claude skill removed'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $vpRoot 'bin'))) 'binaries removed'
        Assert-True (Test-Path -LiteralPath $whisperFile) 'whisper files kept'
        Assert-True (-not ($r.Combined -match 'SECRET')) 'no secrets printed on uninstall'
    }
}
finally {
    if (Test-Path -LiteralPath $TestRoot) {
        Remove-Item -LiteralPath $TestRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ''
Write-Host "Summary: $($script:Passed) passed, $($script:Failed) failed."
if ($script:Failed -gt 0) { exit 1 }
exit 0
