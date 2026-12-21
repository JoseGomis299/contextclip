use sha2::{Digest, Sha256};
use std::{fs::{self, File}, io::{self, Read}, path::Path, time::Duration};

fn error(e: impl std::fmt::Display) -> String { e.to_string() }

pub fn get_text(url: &str) -> Result<String, String> {
    let config = ureq::Agent::config_builder().https_only(true)
        .timeout_global(Some(Duration::from_secs(30))).build();
    let mut response = ureq::Agent::new_with_config(config).get(url)
        .header("User-Agent", "contextclip-installer").header("Accept", "application/vnd.github+json").call().map_err(error)?;
    let mut text = String::new();
    response.body_mut().as_reader().take(512 * 1024 + 1).read_to_string(&mut text).map_err(error)?;
    if text.len() > 512 * 1024 { return Err("Metadata response is too large".into()); }
    Ok(text)
}

pub fn download(url: &str, dest: &Path) -> Result<(), String> {
    let config = ureq::Agent::config_builder().https_only(true)
        .timeout_global(Some(Duration::from_secs(1800))).build();
    let mut response = ureq::Agent::new_with_config(config).get(url)
        .header("User-Agent", "contextclip-installer").call().map_err(error)?;
    let mut file = File::create_new(dest).map_err(error)?;
    let limit = 2_u64 << 30;
    let bytes = io::copy(&mut response.body_mut().as_reader().take(limit + 1), &mut file).map_err(error)?;
    if bytes == 0 || bytes > limit { return Err("Invalid download length".into()); }
    Ok(())
}

pub fn verify(file: &Path, sha256: &str) -> Result<(), String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(file).map_err(error)?, &mut hash).map_err(error)?;
    if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(sha256) {
        return Err("SHA-256 mismatch; installation stopped".into());
    }
    Ok(())
}

fn unsafe_component(s:&str)->bool {
    let base=s.split('.').next().unwrap_or_default().trim().to_ascii_uppercase();
    s.is_empty() || s.ends_with([' ','.']) || s.contains([':', '\\', '\0']) ||
    matches!(base.as_str(),"CON"|"PRN"|"AUX"|"NUL"|"CONIN$"|"CONOUT$") ||
    (base.starts_with("COM") || base.starts_with("LPT")) && base.chars().count()==4
}

/// The caller owns a private temporary directory; never extract over an install.
pub fn extract(file:&Path,dest:&Path)->Result<(),String>{
    let mut zip=zip::ZipArchive::new(File::open(file).map_err(error)?).map_err(error)?;
    let mut remaining=4_u64<<30;
    for i in 0..zip.len(){
        let entry=zip.by_index(i).map_err(error)?;
        if entry.is_symlink() || entry.enclosed_name().is_none() || entry.name().trim_end_matches('/').split('/').any(unsafe_component){
            return Err("Unsafe ZIP entry".into());
        }
        remaining=remaining.checked_sub(entry.size()).ok_or("ZIP size limit exceeded")?;
    }
    fs::create_dir_all(dest).map_err(error)?;
    if dest.is_symlink() || fs::read_dir(dest).map_err(error)?.next().is_some(){return Err("Extraction requires an empty directory".into());}
    for i in 0..zip.len(){
        let entry=zip.by_index(i).map_err(error)?;
        let path=dest.join(entry.enclosed_name().ok_or("Invalid ZIP path")?);
        if entry.is_dir(){fs::create_dir_all(path).map_err(error)?;continue;}
        fs::create_dir_all(path.parent().ok_or("Missing parent")?).map_err(error)?;
        let mut out=File::create_new(path).map_err(error)?;
        let size=entry.size();
        if io::copy(&mut entry.take(size+1),&mut out).map_err(error)?!=size{return Err("Invalid ZIP entry length".into());}
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn extract_tar_gz(file: &Path, dest: &Path) -> Result<(), String> {
    use std::{os::unix::ffi::OsStrExt, process::Command};
    let tar = ["/usr/bin/tar", "/bin/tar"].into_iter().find(|path| Path::new(path).is_file())
        .ok_or("Cannot extract the Whisper archive: tar was not found")?;
    fs::create_dir_all(dest).map_err(error)?;
    if dest.is_symlink() || fs::read_dir(dest).map_err(error)?.next().is_some() {
        return Err("Extraction requires an empty directory".into());
    }
    let status = Command::new(tar)
        .args(["--no-same-owner", "--no-same-permissions", "-xzf"])
        .arg(file).arg("-C").arg(dest).status().map_err(error)?;
    if !status.success() { return Err(format!("Cannot extract the Whisper archive (tar exit {status})")); }
    let root = fs::canonicalize(dest).map_err(error)?;
    let mut pending = vec![dest.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(error)? {
            let entry = entry.map_err(error)?;
            let path = entry.path();
            let mut info = fs::symlink_metadata(&path).map_err(error)?;
            if info.file_type().is_symlink() {
                let target = fs::canonicalize(&path).map_err(error)?;
                if !target.starts_with(&root) || !target.is_file() {
                    return Err(format!("Unsafe Whisper archive link '{}'", path.display()));
                }
                let permissions = fs::metadata(&target).map_err(error)?.permissions();
                let bytes = fs::read(&target).map_err(error)?;
                fs::remove_file(&path).map_err(error)?;
                fs::write(&path, bytes).map_err(error)?;
                fs::set_permissions(&path, permissions).map_err(error)?;
                info = fs::symlink_metadata(&path).map_err(error)?;
            }
            if info.file_type().is_dir() { pending.push(path); continue; }
            if !info.is_file() || path.components().any(|part| match part {
                std::path::Component::Normal(name) => name.to_str().is_none_or(unsafe_component),
                std::path::Component::RootDir | std::path::Component::CurDir => false,
                _ => true,
            }) || entry.file_name().as_bytes().contains(&b'\\')
            {
                return Err(format!("Unsafe Whisper archive entry '{}'", path.display()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};

    #[cfg(unix)]
    #[test]
    fn tar_gz_materialises_internal_library_links_but_rejects_escaping_links() {
        use std::{os::unix::fs::PermissionsExt, process::Command};
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        fs::create_dir(&source).unwrap();
        let cli = source.join("whisper-cli");
        fs::write(&cli, b"cli").unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(source.join("libwhisper.so.1"), b"library").unwrap();
        std::os::unix::fs::symlink("libwhisper.so.1", source.join("libwhisper.so")).unwrap();
        let archive = tmp.path().join("release.tar.gz");
        assert!(Command::new("tar").args(["-czf"]).arg(&archive).arg("-C").arg(tmp.path()).arg("source").status().unwrap().success());
        let out = tmp.path().join("out");
        extract_tar_gz(&archive, &out).unwrap();
        let link = out.join("source/libwhisper.so");
        assert!(fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(fs::read(&link).unwrap(), b"library");
        assert_eq!(fs::metadata(out.join("source/whisper-cli")).unwrap().permissions().mode() & 0o111, 0o111);

        let outside = tmp.path().join("outside");
        fs::write(&outside, b"private").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("libescape.so")).unwrap();
        let unsafe_archive = tmp.path().join("unsafe.tar.gz");
        assert!(Command::new("tar").args(["-czf"]).arg(&unsafe_archive).arg("-C").arg(tmp.path()).arg("source").status().unwrap().success());
        let rejected = tmp.path().join("rejected");
        assert!(extract_tar_gz(&unsafe_archive, &rejected).unwrap_err().contains("Unsafe Whisper archive link"));
    }

    #[test]
    fn refuse_corrupt_release() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("release.zip");
        fs::write(&file, b"abc").unwrap();
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        verify(&file, expected).unwrap();
        fs::write(&file, b"changed").unwrap();
        assert!(verify(&file, expected).is_err());
    }

    #[test]
    fn reject_unsafe_archives_before_writing() {
        for name in ["../escape", "a/../../escape", "C:/escape", "a:stream", "aux.txt", "a/.. /escape"] {
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("release.zip");
            let mut writer = zip::ZipWriter::new(fs::File::create(&file).unwrap());
            for entry in ["ok", name] {
                writer.start_file(entry, zip::write::SimpleFileOptions::default()).unwrap();
                writer.write_all(b"test").unwrap();
            }
            writer.finish().unwrap();
            let out = tmp.path().join("out");
            assert!(extract(&file, &out).is_err(), "{name}");
            assert!(!tmp.path().join("escape").exists());
            assert!(!out.join("ok").exists());
        }
    }
}
