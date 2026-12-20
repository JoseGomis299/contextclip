# video-prompting (npm)

Windows setup command for [Video Prompting](https://github.com/JoseGomis299/video-prompting).

```powershell
npx video-prompting
```

Or install the command globally:

```powershell
npm install -g video-prompting
video-prompting
```

Requires Windows 11 and Node.js 18 or newer. The launcher fetches the published installer checksum from the latest GitHub release, downloads the installer, verifies its SHA-256 before execution, and passes arguments such as `--help` or `--check` through unchanged.

The verified installer is cached by content hash under `%LOCALAPPDATA%\video-prompting\npm-cache`. After choosing Install or Update in the wizard, the installer also exposes `video-prompting` on your user `PATH` for new terminals, without requiring npm.

Advance notice: unattended capture remains disabled unless explicitly enabled in the wizard. Reading recordings still requires app approval.
