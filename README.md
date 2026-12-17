# Video Prompting

A Windows-first screen recorder for preparing recordings for AI tools.

**Status:** implementation in progress. This workspace is not yet a recorder or an MCP server.

## Development

Use Windows 11 with the Rust MSVC toolchain, Visual Studio C++ Build Tools, and a Windows SDK. If Cargo is not on PATH, add `%USERPROFILE%\.cargo\bin` for the current shell. Use a Visual Studio Developer shell if another tool supplies a `link.exe` earlier on PATH.

Run the workspace tests from the repository root:

```sh
cargo test --workspace
```

The workspace contains the recording timeline, artifact paths, and platform-independent region picker and annotation state. The [native single-frame probe](crates/recorder-capture/README.md) is a separate crate; it opens the Windows source picker and does not record audio or video.

The feature spec and verification log are in [odd/tasks/windows-recorder.md](odd/tasks/windows-recorder.md).
