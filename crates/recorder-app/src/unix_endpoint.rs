//! Unix endpoint policy, shared with the workspace's MCP client.

use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

pub(crate) const MISSING_ENDPOINT: &str =
    "set XDG_RUNTIME_DIR or CONTEXTCLIP_CONTROL_SOCKET to use the Linux control socket";

pub(crate) fn resolve(socket: Option<OsString>, runtime: Option<OsString>) -> io::Result<PathBuf> {
    let path = if let Some(socket) = socket.filter(|value| !value.is_empty()) {
        PathBuf::from(socket)
    } else if let Some(runtime) = runtime.filter(|value| !value.is_empty()) {
        PathBuf::from(runtime).join("contextclip-control.sock")
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, MISSING_ENDPOINT));
    };
    check_path(&path)?;
    Ok(path)
}

fn check_path(path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() || path.file_name().is_none()
        || path.components().any(|part| part == Component::ParentDir)
        || bytes.contains(&0) || bytes.len() > 107
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Unix control socket path"));
    }
    Ok(())
}

fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid has no arguments, side effects, or preconditions.
    unsafe { geteuid() }
}

/// The parent must be an actual 0700 directory owned by this user. Walking
/// upward also rejects symlinks and untrusted writable ancestors that could
/// let another user replace that directory between validation and use.
pub(crate) fn check_parent(path: &Path) -> io::Result<()> {
    check_path(path)?;
    let uid = effective_uid();
    let parent = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing socket parent"))?;
    let unsafe_parent = || io::Error::new(io::ErrorKind::PermissionDenied,
        "control socket requires a user-owned 0700 parent directory with trusted ancestors");
    // Check from the root down: an untrusted ancestor must not redirect a check
    // of a descendant. A trusted sticky ancestor (e.g. /tmp) is OK only above
    // the private directory; its child must also be owned by root or this user.
    let ancestors: Vec<_> = parent.ancestors().collect();
    for (index, directory) in ancestors.into_iter().enumerate().rev() {
        let meta = fs::symlink_metadata(directory).map_err(|error| {
            // A missing runtime directory is not an absent app and must not trigger launch.
            if error.kind() == io::ErrorKind::NotFound { unsafe_parent() } else { error }
        })?;
        let mode = meta.mode();
        if !meta.is_dir() || (meta.uid() != uid && meta.uid() != 0)
            || (mode & 0o022 != 0 && mode & 0o1000 == 0)
            || (index == 0 && (meta.uid() != uid || mode & 0o777 != 0o700))
        {
            return Err(unsafe_parent());
        }
    }
    Ok(())
}

/// Inspect without following symlinks. `private` is false only immediately
/// after bind, before the app sets the freshly created socket's mode to 0600.
pub(crate) fn socket_metadata(path: &Path, private: bool) -> io::Result<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != effective_uid()
        || (private && meta.mode() & 0o077 != 0)
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "control endpoint is not a private, user-owned socket"));
    }
    Ok(meta)
}

/// Separate absolute read/write deadlines, each starting on its first I/O.
/// Unlike a per-syscall timeout, a peer trickling bytes cannot extend one.
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub(crate) struct DeadlineIo<'a> {
    stream: &'a UnixStream,
    read: (Duration, Option<Instant>),
    write: (Duration, Option<Instant>),
}

impl<'a> DeadlineIo<'a> {
    pub(crate) fn new(stream: &'a UnixStream, read: Duration, write: Duration) -> Self {
        Self { stream, read: (read, None), write: (write, None) }
    }
}

fn remaining((duration, deadline): &mut (Duration, Option<Instant>)) -> io::Result<Duration> {
    let now = Instant::now();
    deadline.get_or_insert_with(|| now + *duration)
        .checked_duration_since(now)
        .filter(|time| !time.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

impl Read for DeadlineIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(remaining(&mut self.read)?))?;
        self.stream.read(buf)
    }
}

impl Write for DeadlineIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(remaining(&mut self.write)?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
