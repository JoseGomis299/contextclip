# Installing ContextClip

**Local MCP access:** Connected local MCP clients can take screenshots, record the screen or microphone, and read any recording. The desktop app does not prompt for MCP capture requests; the MCP tool descriptions and skill require the agent to confirm screen or audio capture with you in the conversation first. Neither installer has a permission selector or reads or writes the recorder's `config.toml` for MCP permissions. ContextClip ignores the old `mcp.unattended_annotated_capture` setting and preserves other preferences.

## Native Windows installer

Run `contextclip-installer.exe` from Windows Terminal. Use a release that includes the executable and its `.sha256` sidecar, or build it with `cargo build --locked --release -p contextclip-installer` and run `target\release\contextclip-installer.exe`. The Rust installer does not run the PowerShell installer. It downloads the latest Windows ZIP and checks its SHA-256 before extraction. A checksum detects corruption, not a compromised publisher.

1. On entry the wizard checks the latest release. When an older version is installed it shows `Update available: installed -> available` and preselects Update. Choose Install, Update, Check, or Uninstall. Check compares versions without downloading the package or installing anything. Close the recording app before updating.
2. Select the MCP clients you want to connect. Detected clients start selected. Plugins are separate: the native installer offers Pi / Gentle Shell and OpenClaw plugins. Skipping a component does not remove a previous installation.
3. Choose Turbo (~574 MB, first and recommended), Small (~190 MB), Tiny (~32 MB), or Do not install Whisper, plus CPU, CUDA, or Auto. Sizes exclude the runtime. The wizard reports lighter options when the PC has less RAM, CPU threads or CUDA VRAM, but Turbo is preselected for accuracy. Auto reuses an existing verified Whisper backend, then chooses CUDA when detected or CPU otherwise. Existing verified Whisper models, runtime and VAD are reused without downloading again.
4. Review the plan. Press **Y** to apply or **Esc** to cancel. Restart affected clients. Uninstall removes the selected integrations and managed application files, not recordings or Whisper models.

For automation, run `contextclip-installer.exe --help`. Examples:

```powershell
.\contextclip-installer.exe --install --clients pi,codex,openclaw --plugins pi,openclaw --model turbo --dry-run
.\contextclip-installer.exe --install --clients auto --plugins pi --release-dir C:\Downloads\ContextClip
.\contextclip-installer.exe --check
.\contextclip-installer.exe --uninstall --clients pi,codex,openclaw --plugins pi,openclaw
```

`--release-dir` expects `contextclip-windows-x64.zip` and its `.sha256` alongside it. Whisper downloads are separate. Automation defaults to detected clients, no plugin and no Whisper download. Existing Pi-only payloads remain valid; selecting the OpenClaw plugin requires a payload containing `extensions/openclaw-contextclip`.

With `--root PATH`, the installer puts Whisper in `PATH\whisper` beside `PATH\bin\contextclip.exe`. The recorder looks there first, then in `%LOCALAPPDATA%\contextclip\whisper` if required files are missing. Nonempty `CONTEXTCLIP_WHISPER_CLI`, `CONTEXTCLIP_WHISPER_MODEL`, and `CONTEXTCLIP_WHISPER_VAD_MODEL` values still override discovery.

### Run the wizard with `contextclip`

After an install or update, open a new terminal and run `contextclip` with no arguments to open the same wizard from any working directory. The installer manages its own copy under `%LOCALAPPDATA%\contextclip\command\contextclip.exe` and adds only that directory to the current user's `PATH`, preserving existing entries. This command directory is separate from the recorder executable in `bin`, so the names do not compete. The command opens the installer wizard; it does not start or control a recording. Uninstalling the application keeps the command available for reinstalling or updating; remove the `command` directory and its `PATH` entry manually if you no longer want it.

## Native Linux installer

Download and verify `contextclip-installer-linux-x64` and its `.sha256`, or build it with `cargo build --locked --release -p contextclip-installer`. It uses the same actions, client and plugin flags, release directory, checks, and uninstall behavior as the Windows installer.

- The default root is `$XDG_DATA_HOME/contextclip` when `XDG_DATA_HOME` is absolute, otherwise `~/.local/share/contextclip`. The release asset is `contextclip-linux-x64.zip` and contains `bin/contextclip` and `bin/contextclip-mcp` (mode 0755) plus the Pi and OpenClaw extensions, the shared skill, and `release.json`.
- `--model tiny|small|turbo` installs the pinned Whisper CPU archive from whisper.cpp v1.9.2, its matching model and Silero VAD under `<root>/whisper`. `--backend auto` chooses CPU on Linux. Automatic CUDA downloads are not provided on Linux; requesting `--backend cuda` fails before installation. Archive extraction needs `/usr/bin/tar` (or `/bin/tar`) and verifies the pinned SHA-256 first. `--model skip` or omitting `--model` skips Whisper.
- After an install or update, the installer links `~/.local/bin/contextclip` to `<root>/bin/contextclip`. It refuses to overwrite an unrelated command or unsafe directory. It does not edit shell profiles; if `~/.local/bin` is not already on `PATH`, add it there. The link starts the same installed application as Windows' `contextclip` command.
- `scripts/install.sh` is the checksum-verifying bootstrap. It downloads the standalone Linux installer into `$XDG_CACHE_HOME/contextclip/npm-cache` (default `~/.cache/contextclip/npm-cache`), restricts the cache and executable to the current user, rejects links at the cached path, verifies SHA-256 before execution, and forwards arguments and exit status unchanged. `CONTEXTCLIP_CACHE_DIR` must be an absolute path. `CONTEXTCLIP_RELEASE_BASE_URL` must be HTTPS, or loopback HTTP for local tests.
- `bash scripts/package-release.sh [--no-build] [--output DIR]` writes `contextclip-linux-x64.zip`, `contextclip-installer-linux-x64`, both `.sha256` files, and `install.sh` into `target/package` by default. It never publishes. The Linux CI workflow runs the Rust workspace, Node extension and npm tests, FFmpeg-backed frame tests, package smoke tests, and installer bootstrap smoke tests on Ubuntu.

## Legacy PowerShell installer

`scripts/install.ps1` installs ContextClip for the current Windows user and registers it with the AI clients it finds. It runs on Windows PowerShell 5.1 and PowerShell 7+.

## One command (no clone)

The installer script itself ships in every GitHub release. This downloads and runs the one-file installer:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "& ([scriptblock]::Create((irm https://github.com/JoseGomis299/contextclip/releases/latest/download/install.ps1)))"
```

In an interactive terminal with no options, the installer displays an action menu. Choose **Install or reinstall** to use the default source (build from a clone, otherwise download), **Install/update** to use the latest GitHub release even inside a clone, or **Check for updates** to fetch release metadata without downloading or installing any assets.

For an install, use the detected clients or select your own list for MCP and Agent Skills. Separately choose whether to include the Pi / Gentle Shell extension, then choose `skip`, `tiny` (~32 MB), `small` (~190 MB), or `turbo` (~574 MB) for Whisper. Sizes are for the model only; the Whisper backend is selected automatically. Skipping a component leaves any existing installation of it in place. Review the choices and enter `y` or `yes` to apply them; Enter cancels. No installation work starts before confirmation.

Passing any installer option (including `-WhatIf`), redirecting console input/output or streams on the installer call (for example `> install.log` or `*> install.log`), or using the PowerShell host's `-NonInteractive` switch keeps the original unattended behavior. If a separate wrapper redirects its own output, pass an explicit option such as `-Source auto` to the installer inside it. Use a single, unredirected command line to open the wizard. Add installer options after the closing parentheses, for example `-Whisper`:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "& ([scriptblock]::Create((irm https://github.com/JoseGomis299/contextclip/releases/latest/download/install.ps1))) -Whisper"
```

`https://raw.githubusercontent.com/JoseGomis299/contextclip/main/scripts/install.ps1` serves the same script from `main` if you prefer the repository copy.

From a clone (builds with Rust):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install.ps1
```

Add `-Whisper` for local transcription, `-Update` to install the latest release instead of building, or `-WhatIf` to see the plan without changing anything. Restart your AI clients afterwards.

To install without the Pi / Gentle Shell extension, add `-OmitExtensions`. For example, `-Clients pi -OmitExtensions` still registers the MCP server with Pi / Gentle Shell and installs the skill. By default the installer copies the extension even with `-Clients none`, but only adds it to settings when Pi / Gentle Shell is selected.

## Update

Rerun the same command and choose **Install/update**. This verifies the release ZIP against the published SHA-256 and updates only files and registrations that changed. **Check for updates** compares the version recorded in the default install directory's `release.json` against GitHub's latest release. It reports whether an update is available, the release is current, the app isn't installed there, or the version is unknown (for example after a clone build with no recorded release). An offline check reports that it could not reach release metadata; it never starts an update.

For unattended updates, pass `-Update` to force the release path and skip `cargo build`:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -Update
```

`-Update` uses the latest release unless `-Version <tag>` or `-ReleaseDir <folder>` is given, and cannot be combined with `-Source build`. Release installs store `release.json` in the install root and report both versions (`Updating installed release 0.0.1 -> 0.1.0`). Rerunning the same version reports every item as `unchanged` and leaves files, client configs and backups untouched.

## What it does

1. **Binaries.**
   - **From a clone** (`scripts\install.ps1` next to `Cargo.toml`): runs `cargo build --workspace --release` and uses `target\release`. `-NoBuild` reuses an existing build, and `-Update` skips the build and uses the release assets instead.
   - **Otherwise**: downloads `contextclip-windows-x64.zip` and `contextclip-windows-x64.zip.sha256` from the GitHub release (`-Version latest` by default). It verifies the SHA-256 before extracting and refuses to install on a mismatch.
2. **Install.** Copies `contextclip.exe` and `contextclip-mcp.exe` to `%LOCALAPPDATA%\contextclip\bin`. By default the Pi extension (without tests) goes to `...\extensions\pi-contextclip` and the `interpret-recordings` skill to `...\skills\interpret-recordings`; release installs also copy `release.json` to the install root. Identical files are not copied again. If a binary is in use, close ContextClip from the tray and rerun.
3. **Whisper (optional, `-Whisper`).** Runs the existing [`scripts/install-whisper.ps1`](../scripts/install-whisper.ps1) with `-Model <-WhisperModel>` and `-Backend <-WhisperBackend>` (defaults `tiny`, `auto`). See the README's Whisper section.
4. **Clients.** Registers the stdio MCP server `contextclip` → `%LOCALAPPDATA%\contextclip\bin\contextclip-mcp.exe` with every detected client, and installs the skill where the client supports skills. The MCP server finds `contextclip.exe` next to itself, so no environment variables are written.

The installer prints a summary table (client, item, status, detail). Status is one of `added`, `updated`, `unchanged`, `removed`, `absent`, `manual` (a step you must do yourself, with the exact command), `skipped`, `failed` (exit code 1), or `would …` under `-WhatIf`. Client config contents and CLI output are never printed.

## Options

| Option | Meaning |
|---|---|
| `-Clients auto\|all\|none\|<list>` | `auto` (default) = every detected client; list from `pi`, `opencode`, `codex`, `antigravity`, `claude` (aliases `gentle-shell`, `agy`, `claude-code`), e.g. `-Clients claude,codex`. |
| `-OmitExtensions` | On install or update, skip copying the Pi / Gentle Shell extension and adding it to `settings.json`. Existing extension files and entries stay in place; binaries, selected clients, MCP registrations and skill installation are unaffected. Cannot be combined with `-Uninstall`. |
| `-Source auto\|build\|release` | `auto`: build from a clone, otherwise download. |
| `-Update` | Force the release path (latest by default) even inside a clone; equivalent to `-Source release` and incompatible with `-Source build`. |
| `-Version <tag>` / `-Repository owner/name` | Release to download (default `latest` from `JoseGomis299/contextclip`). |
| `-ReleaseDir <folder>` | Use a local copy of the zip (+ `.sha256`) instead of downloading. |
| `-Sha256 <hex>` | Pin the expected zip hash. This overrides the `.sha256` file. |
| `-InstallDir <path>` | Install root (default `%LOCALAPPDATA%\contextclip`). |
| `-NoBuild` | From a clone, skip `cargo build` and use `target\release` as is. |
| `-Whisper`, `-WhisperModel tiny\|small\|turbo`, `-WhisperBackend auto\|cpu\|cuda` | Also run `install-whisper.ps1`. |
| `-WhatIf` | Print the plan; build, download, write and client CLIs are all skipped. |
| `-Uninstall` | Remove the registrations, the skill copies that still match the installed copy, and the exact files and folders the installer copied (`bin\contextclip.exe`, `bin\contextclip-mcp.exe`, `extensions\pi-contextclip`, `skills\interpret-recordings`, `release.json`). `bin`, `extensions` and `skills` are deleted only when nothing else is left in them, so a custom `-InstallDir` keeps your own files. The `whisper` folder and backups are kept. |

**Safety**

- Reruns are idempotent. An entry that is already correct is left alone: the file is not rewritten, no backup is made and no CLI `add` runs.
- The installer only touches an entry whose command is exactly the `contextclip-mcp.exe` it installs. An existing `contextclip` entry that points to another command (another checkout, a manual setup) is treated as yours: install and uninstall leave it byte-identical and report a `manual` step. If you want the installer to manage it, remove that entry yourself (or point it at the installed path) and rerun.
- Before a config edit that adds or changes entries, the original is copied to `<file>.contextclip-backup-<yyyyMMdd-HHmmss>`. A replaced skill folder is moved to `%LOCALAPPDATA%\contextclip\backups\<stamp>\`. Removing the installer's own entries on `-Uninstall` trims the file without making a backup; everything that is not ours stays untouched.
- The installer only touches its own entry. Every unrelated key, server and extension is kept.
- A config it cannot parse (for example JSON with comments) is left untouched and reported as `manual`. So is a config file that is a symlink.
- `-InstallDir` must be an absolute local path. It cannot be a drive root, a system folder, your profile, `%LOCALAPPDATA%`/`%APPDATA%` itself, a link, or a path with shell metacharacters.
- Release archives are checked for Zip Slip before extraction.
- The `.sha256` comes from the same release as the zip. It detects corruption but does not prove who published it. Use `-Sha256` with a hash from a channel you trust to pin it.

## Per-client registration

Detection: a client counts as installed when its CLI is on `PATH` or its config folder exists. When a client has a CLI, the installer uses it; otherwise it edits the documented config file.

| Client | MCP registration | Skill | Detected by |
|---|---|---|---|
| **Claude Code** | `claude mcp add --scope user contextclip -- <mcp.exe>` (checked first with `claude mcp get contextclip`; an entry that points to another command is left alone and reported as `manual`). Without the CLI the installer prints this command as a `manual` step; it does not edit `~/.claude.json`. | `~/.claude/skills/interpret-recordings/` | `claude`, `~/.claude` |
| **Codex** | `codex mcp add contextclip -- <mcp.exe>` (checked with `codex mcp get contextclip --json`). Without the CLI: `[mcp_servers.contextclip]` `command = "<mcp.exe>"` in `%CODEX_HOME%\config.toml` or `~/.codex/config.toml`. | `~/.agents/skills/interpret-recordings/` | `codex`, `~/.codex` |
| **OpenCode** | Edits `~/.config/opencode/opencode.json` (or `opencode.jsonc`; `$XDG_CONFIG_HOME` is honoured). If the file already uses the V2 `mcp.servers` map: `mcp.servers.contextclip = { "type": "local", "command": ["<mcp.exe>"] }`. Otherwise the V1 form `mcp.contextclip = { "type": "local", "command": ["<mcp.exe>"], "enabled": true }`, which V2 still reads. | `~/.agents/skills/` (OpenCode reads it) | `opencode`, `~/.config/opencode` |
| **Antigravity** | `agy mcp add contextclip <mcp.exe>` (add-or-update). It is skipped when `~/.gemini/config/mcp_config.json` already has the same command. Without the CLI the installer edits that file: `mcpServers.contextclip.command`. | `~/.agents/skills/` (read by the Antigravity App and CLI) | `agy`, `~/.gemini/config`, `~/.gemini/antigravity` |
| **Pi / Gentle Shell** | For each agent dir that exists (`$PI_CODING_AGENT_DIR`, `~/.pi/agent`, `~/.gentle-shell/agent`), sets `mcpServers.contextclip.command` in `<agent-dir>/mcp.json`. By default it also adds `<install>/extensions/pi-contextclip/index.ts` to `extensions` in `<agent-dir>/settings.json`, unless a `pi-contextclip` extension is already listed. `-OmitExtensions` skips the settings edit without affecting `mcp.json`. | `~/.agents/skills/` (Pi reads it) | `pi`, those dirs |
| **OpenClaw** (native installer) | Edits `$OPENCLAW_CONFIG_PATH`, else `$OPENCLAW_STATE_DIR/openclaw.json`, else `~/.openclaw/openclaw.json`. Sets `mcp.servers.contextclip` to `{ "command": "<mcp.exe>", "args": [] }`. With `--plugins openclaw`, adds `<install>/extensions/openclaw-contextclip` to `plugins.load.paths`, enables `plugins.entries.contextclip`, and adds `contextclip` to an existing nonempty `plugins.allow`. Uninstall removes only those ContextClip entries. | `~/.agents/skills/interpret-recordings/` | `openclaw`, the resolved config directory |

Notes:

- **One shared skill copy.** `~/.agents/skills` is the cross-tool Agent Skills folder that Codex, OpenCode, Antigravity, Pi and OpenClaw all read, so the skill is copied there once instead of into each tool's own folder (which would create name collisions in Pi). Claude Code only reads `~/.claude/skills`. OpenCode also reads `~/.claude/skills`, but it resolves duplicate IDs by precedence, so the identical second copy is harmless.
- **Pi edits files directly.** The installer edits `mcp.json` for MCP and `settings.json` for the extension. Gentle Shell keeps a separate agent dir and has no standalone CLI on `PATH`. The extension finds the installed app via `CONTEXTCLIP_APP`, a clone's `target\release|debug`, the `bin\contextclip.exe` next to the installed extension (`<InstallDir>\bin`, so a custom `-InstallDir` works), or `%LOCALAPPDATA%\contextclip\bin\contextclip.exe`.
- **OpenCode is edited directly.** OpenCode V2 has a non-interactive `opencode mcp add --global`, but it has no read-only `get` to check for an existing entry, and V1's `mcp add` is interactive. A documented config edit is therefore the only idempotent option that covers both versions.

## Release asset (packaging only)

`scripts/package-release.ps1` builds with `cargo build --workspace --release` (`-NoBuild` to skip) and writes:

```text
target\package\contextclip-windows-x64.zip
target\package\contextclip-windows-x64.zip.sha256   # "<sha256>  contextclip-windows-x64.zip"
target\package\install.ps1                              # compatibility installer
target\package\contextclip-installer.exe
target\package\contextclip-installer.exe.sha256
```

Zip layout: `bin\contextclip.exe`, `bin\contextclip-mcp.exe`, `extensions\pi-contextclip\*`, `extensions\openclaw-contextclip\*` (extensions exclude tests), `skills\interpret-recordings\*`, `scripts\install-whisper.ps1`, `release.json`. The script does not publish. To publish, upload all five files to a GitHub release yourself, for example:

```powershell
gh release create v0.1.0 target\package\contextclip-windows-x64.zip target\package\contextclip-windows-x64.zip.sha256 target\package\install.ps1 target\package\contextclip-installer.exe target\package\contextclip-installer.exe.sha256 --title "ContextClip v0.1.0" --notes "Initial Windows release"
```

The installer's default `-Version latest` and the one-command URL both read from `releases/latest/download/`.

## Tests

On Ubuntu or WSL with Rust, FFmpeg, Node.js, Python 3 and Bash:

```sh
bash scripts/package-release.test.sh
bash scripts/install.test.sh
```

Both shell suites use temporary directories, a temporary loopback fixture server, and synthetic executables; neither downloads a real release or modifies a real profile.


```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install.test.ps1
```

The suite runs offline. Each case uses a fresh temp folder as `USERPROFILE`/`HOME`, `APPDATA` and `LOCALAPPDATA`, with `PATH` limited to fake `claude`, `codex`, `agy`, `opencode` and `cargo` CLIs plus System32. It never reads or writes your real profile or client configs.

## Sources

Retrieved 2026-12-17 from each vendor's official documentation:

- Claude Code MCP: <https://code.claude.com/docs/en/mcp>. Covers `claude mcp add [options] <name> -- <command>`, `--scope user` stored in `~/.claude.json`, and `claude mcp get` / `claude mcp remove`.
- Claude Code skills: <https://code.claude.com/docs/en/skills>. Personal skills live in `~/.claude/skills/<skill-name>/SKILL.md`.
- Codex MCP: <https://developers.openai.com/codex/mcp>. Covers `codex mcp add <name> --env K=V -- <command>` and `[mcp_servers.<name>]` in `~/.codex/config.toml`. `codex mcp get --json` is from `codex mcp --help`.
- Codex skills: <https://developers.openai.com/codex/skills>. User skills live in `$HOME/.agents/skills`.
- OpenCode MCP (V2): <https://opencode.ai/docs/mcp-servers/>. Covers `mcp.servers.<name>` with `type: "local"`, a `command` array and `environment`.
- OpenCode MCP (V1): <https://opencode.ai/v1/docs/mcp-servers/>. Covers `mcp.<name>` with `type: "local"`, `command` and `enabled`.
- OpenCode migration: <https://opencode.ai/docs/migrate-v1/>. V2 recognizes V1 members inside `mcp`.
- OpenCode config: <https://opencode.ai/docs/config/>. The global config is `~/.config/opencode/opencode.json(c)`.
- OpenCode skills: <https://opencode.ai/docs/skills/>. Skills are read from `~/.config/opencode/skills`, `~/.claude/skills` and `~/.agents/skills`, with precedence rules for duplicates.
- Antigravity MCP: <https://antigravity.google/docs/mcp>. Covers `agy mcp add [flags] <name> <command>` (add or update), `~/.gemini/config/mcp_config.json`, and `mcpServers.<name>` with `command`/`args`/`env`.
- Antigravity skills: <https://antigravity.google/docs/skills>. Covers `~/.gemini/config/skills/` and `~/.agents/skills/` for the App and CLI.
- Pi: the documentation shipped with `@earendil-works/pi-coding-agent` (`docs/mcp.md`, `docs/skills.md`, `docs/settings.md`, `docs/configuration.md`, `docs/environment-variables.md`):
  - user servers live in `<agent-dir>/mcp.json` under `mcpServers` (`command`/`args`/`env`);
  - `settings.json` has an `extensions` array;
  - skills are also read from `~/.agents/skills`, and name collisions keep the first skill with a warning;
  - `PI_CODING_AGENT_DIR` overrides the default `~/.pi/agent`.

  Gentle Shell uses the same layout under `~/.gentle-shell/agent`.
