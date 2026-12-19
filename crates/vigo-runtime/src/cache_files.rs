//! User-local disposable indexes. Never edit a prepared City or a live mapping.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[cfg(test)]
pub(super) static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A write unfinished for this long was interrupted: no write takes minutes.
pub(super) const ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Remove temporary files that an interrupted process left in a cache
/// directory, once per directory and process. Legacy and bicycle writers
/// use unique `.tmp` files. The single `.pending` file for a locked slot is
/// reclaimed under that lock on the next write.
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

// Hash blocks as they reach the file. Buffer the many small serialization
// writes above this layer, so large Cities need no second in-memory image.
struct HashedFile {
    file: File,
    digest: Sha256,
    bytes: u64,
    limit: u64,
}
impl Write for HashedFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.limit - self.bytes {
            return Err(std::io::Error::other(
                "Compiled input exceeds its size bound",
            ));
        }
        let written = self.file.write(bytes)?;
        self.digest.update(&bytes[..written]);
        self.bytes += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Keep one writer and at most one interrupted payload per entry. Readers
/// always open the last complete version. An overlapping writer can skip
/// this optional save without waiting for the first process to finish.
pub(super) fn publish(
    path: &Path,
    value: impl Serialize,
    limit: usize,
    header: usize,
    write_header: impl FnOnce(&mut File, [u8; 32], u64) -> std::io::Result<()>,
) -> Result<()> {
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
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(path.with_added_extension("lock"))?;
    lock.try_lock()?;
    let temporary = path.with_added_extension("pending");
    if let Err(e) = fs::remove_file(&temporary)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    let mut file = options.create_new(true).open(&temporary)?;
    let outcome = (|| -> Result<()> {
        file.seek(SeekFrom::Start(header as u64))?;
        let mut writer = BufWriter::with_capacity(
            1024 * 1024,
            HashedFile {
                file,
                bytes: 0,
                limit: limit.checked_sub(header).ok_or("Invalid cache budget")? as u64,
                digest: Sha256::new(),
            },
        );
        bincode::serde::encode_into_std_write(value, &mut writer, bincode::config::legacy())?;
        let HashedFile {
            mut file,
            bytes,
            digest,
            ..
        } = writer.into_inner().map_err(|e| e.into_error())?;
        file.rewind()?;
        write_header(&mut file, digest.finalize().into(), bytes)?;
        if file.stream_position()? != header as u64 {
            return Err("Invalid compiled input header size".into());
        }
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_and_concurrent_writes_preserve_last_complete_entry() {
        let root = std::env::temp_dir().join(format!("vigo-publish-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("slot");
        let pending = path.with_added_extension("pending");
        fs::write(&path, b"original").unwrap();
        fs::write(&pending, b"interrupted").unwrap();
        let save = |limit| {
            publish(&path, 42u32, limit, 32, |file, digest, _| {
                file.write_all(&digest)
            })
        };
        let active = File::create(path.with_added_extension("lock")).unwrap();
        active.lock().unwrap();
        assert!(save(36).is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"interrupted");
        drop(active);
        assert!(save(35).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(!pending.exists());
        save(36).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[32..], &42u32.to_le_bytes());
        assert_eq!(bytes[..32], Sha256::digest(&bytes[32..])[..]);
        fs::remove_dir_all(root).unwrap();
    }
}
