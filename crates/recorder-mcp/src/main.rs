//! `contextclip-mcp`: MCP over stdio. stdout carries only JSON-RPC
//! messages; diagnostics go to stderr.

use recorder_mcp::{PipeControl, Server};
use std::ffi::OsString;
use std::path::PathBuf;

/// `CONTEXTCLIP_LIBRARY`, else the platform's desktop-app library default.
fn library_root() -> PathBuf {
    library_root_from_parts(
        std::env::var_os("CONTEXTCLIP_LIBRARY"),
        std::env::var_os("USERPROFILE"),
        std::env::var_os("HOME"),
        std::env::var_os("XDG_DATA_HOME"),
    )
}

fn library_root_from_parts(
    library: Option<OsString>,
    user_profile: Option<OsString>,
    home: Option<OsString>,
    xdg_data_home: Option<OsString>,
) -> PathBuf {
    if let Some(root) = library.filter(|root| !root.is_empty()) {
        return PathBuf::from(root);
    }
    #[cfg(windows)]
    {
        let _ = (home, xdg_data_home);
        PathBuf::from(user_profile.unwrap_or_default()).join("Videos").join("ContextClip")
    }
    #[cfg(not(windows))]
    {
        let _ = user_profile;
        xdg_data_home.map(PathBuf::from).filter(|root| root.is_absolute())
            .unwrap_or_else(|| PathBuf::from(home.unwrap_or_default()).join(".local/share"))
            .join("contextclip/recordings")
    }
}

fn main() {
    #[cfg(windows)]
    let mut root = library_root();
    #[cfg(not(windows))]
    let root = library_root();
    #[cfg(windows)]
    if std::env::var_os("CONTEXTCLIP_LIBRARY").is_none()
        && let Some(legacy) = root.parent().map(|parent| parent.join("VideoPrompting"))
        && !root.exists()
        && legacy.exists()
    {
        root = legacy;
    }
    eprintln!("contextclip-mcp {}: library {}", env!("CARGO_PKG_VERSION"), root.display());
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if let Err(error) = Server::new(root, PipeControl::from_env()).serve(stdin.lock(), stdout.lock()) {
        eprintln!("contextclip-mcp: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[cfg(not(windows))]
    #[test]
    fn unix_library_root_prefers_the_override_then_xdg_data_home() {
        let home = Some(OsString::from("/home/ana"));
        let xdg = Some(OsString::from("/run/user/1000/data"));
        assert_eq!(
            library_root_from_parts(Some(OsString::from("/mnt/clips")), None, home.clone(), xdg.clone()),
            PathBuf::from("/mnt/clips")
        );
        assert_eq!(
            library_root_from_parts(None, None, home.clone(), xdg),
            PathBuf::from("/run/user/1000/data/contextclip/recordings")
        );
        assert_eq!(
            library_root_from_parts(None, None, home.clone(), None),
            PathBuf::from("/home/ana/.local/share/contextclip/recordings")
        );
        assert_eq!(
            library_root_from_parts(None, None, home, Some(OsString::from("relative"))),
            PathBuf::from("/home/ana/.local/share/contextclip/recordings")
        );
    }
}
