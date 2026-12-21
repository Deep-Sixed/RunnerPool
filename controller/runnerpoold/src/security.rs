//! Credential-file checks and per-instance process exclusion.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, bail};
use fs2::FileExt;

pub fn read_root_secret(path: &Path) -> Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("open credential file {}", path.display()))?;
    let metadata = file.metadata().context("stat opened credential file")?;
    validate_metadata(&metadata, 0)?;
    let mut value = String::new();
    file.read_to_string(&mut value).context("read credential file")?;
    let value = value.trim().to_string();
    if value.is_empty() {
        bail!("credential file is empty");
    }
    Ok(value)
}

fn validate_metadata(metadata: &std::fs::Metadata, expected_uid: u32) -> Result<()> {
    if !metadata.file_type().is_file() {
        bail!("credential path must be a regular file");
    }
    if metadata.uid() != expected_uid {
        bail!("credential file must be owned by uid {expected_uid}");
    }
    // Owner-readable, nothing for group or others: 0400 (the bash launcher's token) or 0600.
    let mode = metadata.mode() & 0o777;
    if mode & 0o077 != 0 || mode & 0o400 == 0 {
        bail!("credential file must be owner-readable with no group or other access (0400 or 0600), not {mode:o}");
    }
    Ok(())
}

pub fn lock_instance(lock_dir: &Path, instance: &str) -> Result<File> {
    let path = lock_dir.join(format!("runnerpoold-{instance}.lock"));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open instance lock {}", path.display()))?;
    file.try_lock_exclusive().with_context(|| format!("another runnerpoold process holds instance {instance}"))?;
    Ok(file)
}

/// Exclude the legacy shell autoscaler and manual spawn commands while runnerpoold owns the host.
pub fn lock_host_launcher(lock_dir: &Path) -> Result<File> {
    let path = lock_dir.join("runnerpool-spawn.lock");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open shared launcher lock {}", path.display()))?;
    file.try_lock_exclusive().context("legacy runnerpool spawn/autoscale lock is held")?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn lock_excludes_second_process_for_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock_instance(dir.path(), "p70a").unwrap();
        assert!(lock_instance(dir.path(), "p70a").is_err());
        drop(first);
        assert!(lock_instance(dir.path(), "p70a").is_ok());
        assert!(lock_instance(dir.path(), "p70b").is_ok());
    }

    #[test]
    fn host_lock_excludes_legacy_launcher_processes() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock_host_launcher(dir.path()).unwrap();
        assert!(lock_host_launcher(dir.path()).is_err());
        drop(first);
        assert!(lock_host_launcher(dir.path()).is_ok());
    }

    #[test]
    fn credential_rejects_permissive_mode_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "token").unwrap();
        let owner = std::fs::metadata(&file).unwrap().uid();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(validate_metadata(&std::fs::metadata(&file).unwrap(), owner).is_ok());
        assert!(validate_metadata(&std::fs::metadata(&file).unwrap(), owner.wrapping_add(1)).is_err());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(validate_metadata(&std::fs::metadata(&file).unwrap(), owner).is_ok(), "0400 is accepted");
        for bad in [0o644, 0o640, 0o604, 0o200, 0o000] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(bad)).unwrap();
            assert!(validate_metadata(&std::fs::metadata(&file).unwrap(), owner).is_err(), "mode {bad:o}");
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_root_secret(&link).is_err());
    }
}
