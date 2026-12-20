# contextclip (npm)

Windows setup command for [ContextClip](https://github.com/JoseGomis299/contextclip).

```powershell
npx @jose299/contextclip
```

Or install the command globally:

```powershell
npm install -g @jose299/contextclip
contextclip
```

Requires Windows 11 and Node.js 18 or newer. The launcher fetches the published installer checksum from the latest GitHub release, downloads the installer, verifies its SHA-256 before execution, and passes arguments such as `--help` or `--check` through unchanged.

The verified installer is cached by content hash under `%LOCALAPPDATA%\contextclip\npm-cache`. After choosing Install or Update in the wizard, the installer also exposes `contextclip` on your user `PATH` for new terminals, without requiring npm.

Advance notice: unattended capture remains disabled unless explicitly enabled in the wizard. Reading recordings still requires app approval.
