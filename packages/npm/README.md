# contextclip (npm)

Setup command for [ContextClip](https://github.com/JoseGomis299/contextclip) on Windows 11 x64 and Linux x64.

```sh
npx @jose299/contextclip
```

Or install the command globally:

```sh
npm install -g @jose299/contextclip
contextclip
```

Requires Node.js 18 or newer. The launcher fetches the published installer checksum from the latest GitHub release, downloads the platform installer, verifies its SHA-256 before execution, and passes arguments such as `--help` or `--check` through unchanged.

On Windows it uses `contextclip-installer.exe`; on Linux x64 it uses `contextclip-installer-linux-x64`. The verified installer is cached by content hash under `%LOCALAPPDATA%\contextclip\npm-cache` on Windows, or `$XDG_CACHE_HOME/contextclip/npm-cache` (falling back to `~/.cache/contextclip/npm-cache`) on Linux. `CONTEXTCLIP_CACHE_DIR` overrides that location. On Linux the cache directory and cached executable are restricted to the current user.

After choosing Install or Update in the wizard, the installer exposes `contextclip` for new terminals, without requiring npm. On Linux it links the command under `~/.local/bin`; ensure that directory is on your `PATH`.

Advance notice: once connected, local MCP clients can read recordings and request captures. The desktop app does not prompt for those requests; the MCP tool descriptions and skill require the agent to confirm screen or audio capture with you in the conversation first. Connect only clients you trust.
