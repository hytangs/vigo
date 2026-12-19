//! User-local disposable indexes. Never edit a prepared City or a live mapping.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub(super) static NEXT: AtomicU64 = AtomicU64::new(0);
/// A write unfinished for this long was interrupted: no write takes minutes.
pub(super) const ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Remove temporary files that an interrupted process left in a cache
/// directory, once per directory and process. Completed files are published
/// by rename, so only `.tmp` names can be partial; recent ones may belong to a
/// running writer and are kept.
pub(super) fn sweep_abandoned(directory: &Path) {
    static SWEPT: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let Ok(mut swept) = SWEPT.lock() else {
        return;
    };
    if swept.iter().any(|done| done == directory) {
        return;
    }
    swept.push(directory.to_owned());
    drop(swept);
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "tmp")
            && let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= ABANDONED_AFTER)
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Serialize)]
struct FileStamp {
    bytes: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

pub(super) fn stamp(digest: &mut Sha256, file: &Path) -> Result<()> {
    let stamp = match fs::metadata(file) {
        Ok(m) => Some(FileStamp {
            bytes: m.len(),
            modified: m.modified()?,
            created: m.created().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
            },
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    digest.update(bincode::serde::encode_to_vec(
        stamp,
        bincode::config::legacy(),
    )?);
    Ok(())
}
pub(super) fn root() -> Option<PathBuf> {
    let root = if cfg!(target_os = "windows") {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("VIGO/Cache"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|p| p.join("Library/Caches/VIGO"))
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|p| p.join(".cache"))
            })
            .map(|p| p.join("vigo"))
    }?;
    Some(root)
}

pub(super) fn publish(path: &Path, write: impl FnOnce(File) -> Result<()>) -> Result<()> {
    let parent = path.parent().ok_or("Missing compiled data directory")?;
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directories.mode(0o700);
    }
    directories.create(parent)?;
    sweep_abandoned(parent);
    let temporary = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&temporary)?;
    let outcome = (|| -> Result<()> {
        write(file)?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    outcome
}
