use sha2::{Digest, Sha256};
use std::{fs::{self, File}, io::{self, Read}, path::Path, time::Duration};

fn error(e: impl std::fmt::Display) -> String { e.to_string() }

pub fn get_text(url: &str) -> Result<String, String> {
    let config = ureq::Agent::config_builder().https_only(true)
        .timeout_global(Some(Duration::from_secs(30))).build();
    let mut response = ureq::Agent::new_with_config(config).get(url)
        .header("User-Agent", "video-prompting-installer").header("Accept", "application/vnd.github+json").call().map_err(error)?;
    let mut text = String::new();
    response.body_mut().as_reader().take(512 * 1024 + 1).read_to_string(&mut text).map_err(error)?;
    if text.len() > 512 * 1024 { return Err("Metadata response is too large".into()); }
    Ok(text)
}

pub fn download(url: &str, dest: &Path) -> Result<(), String> {
    let config = ureq::Agent::config_builder().https_only(true)
        .timeout_global(Some(Duration::from_secs(1800))).build();
    let mut response = ureq::Agent::new_with_config(config).get(url)
        .header("User-Agent", "video-prompting-installer").call().map_err(error)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};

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
