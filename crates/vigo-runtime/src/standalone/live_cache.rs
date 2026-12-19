//! Optional, replaceable static inputs for the first live worker. The cache
//! never contains a live feed, a route, query endpoints or a repaired view.
use super::{
    access::AccessContext,
    city::{Image, Stop},
};
use crate::cache_files;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    thread::JoinHandle,
};

const LIMIT: usize = 128 * 1024 * 1024;

// Avoid the size pass and bound scratch even for very large national stores.
struct Payload(Vec<u8>);
impl Write for Payload {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > LIMIT - 64 - self.0.len() {
            return Err(std::io::Error::other("Live cache entry exceeds budget"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Cache {
    store: PathBuf,
    directory: PathBuf,
    generation: [u8; 32],
}
impl Cache {
    pub(crate) fn for_store(store: &Path) -> Option<Self> {
        if std::env::var_os("VIGO_LIVE_START").is_none()
            || std::env::var_os("VIGO_DISABLE_LIVE_CACHE").is_some()
            || store.metadata().ok()?.len() < 4 * 1024 * 1024
        {
            return None;
        }
        let store = fs::canonicalize(store).ok()?;
        let directory = cache_files::root()?.join("live-v1").join(format!(
            "{:x}",
            Sha256::digest(store.as_os_str().as_encoded_bytes())
        ));
        let generation = Self::generation(&store)?;
        Some(Self {
            store,
            directory,
            generation,
        })
    }
    fn generation(store: &Path) -> Option<[u8; 32]> {
        let mut digest = Sha256::new();
        digest.update(b"vigo.live.static.v1.1");
        digest.update(store.as_os_str().as_encoded_bytes());
        cache_files::stamp(&mut digest, store).ok()?;
        if store.extension().is_some_and(|ext| ext == "sqlite") {
            for suffix in ["-journal", ".access-context.bin"] {
                cache_files::stamp(
                    &mut digest,
                    Path::new(&format!("{}{suffix}", store.to_str()?)),
                )
                .ok()?;
            }
            if store.with_extension("sqlite-wal").exists() {
                return None;
            }
        }
        Some(digest.finalize().into())
    }
    fn binding(&self, slot: &str) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.generation)
            .chain_update(slot)
            .finalize()
            .into()
    }
    pub(crate) fn load<T: DeserializeOwned>(&self, slot: &str) -> Option<T> {
        let path = self.directory.join(slot);
        let file = fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        if !(64..=LIMIT as u64).contains(&len) {
            return None;
        }
        // Writers only publish complete files by atomic rename.
        let bytes = unsafe { memmap2::Mmap::map(&file).ok()? };
        if bytes.len() != len as usize
            || bytes[..32] != self.binding(slot)
            || bytes[32..64] != Sha256::digest(&bytes[64..])[..]
        {
            return None;
        }
        let (value, used) = bincode::serde::decode_from_slice(
            &bytes[64..],
            bincode::config::legacy().with_limit::<LIMIT>(),
        )
        .ok()?;
        (used == bytes.len() - 64 && Self::generation(&self.store) == Some(self.generation))
            .then_some(value)
    }
    pub(super) fn opening<T: DeserializeOwned + Send + 'static>(
        &self,
        slot: &'static str,
    ) -> Option<JoinHandle<Option<T>>> {
        self.open_with(slot, std::convert::identity)
    }
    pub(super) fn open_with<T: DeserializeOwned, U: Send + 'static>(
        &self,
        slot: &'static str,
        prepare: impl FnOnce(T) -> U + Send + 'static,
    ) -> Option<JoinHandle<Option<U>>> {
        // A stale file must not suppress the normal SQLite prefetch.
        let mut binding = [0u8; 32];
        fs::File::open(self.directory.join(slot))
            .ok()?
            .read_exact(&mut binding)
            .ok()?;
        if binding != self.binding(slot) {
            return None;
        }
        let cache = self.clone();
        std::thread::Builder::new()
            .name(format!("vigo-{slot}"))
            .spawn(move || cache.load(slot).map(prepare))
            .ok()
    }
    pub(crate) fn save(&self, slot: &str, value: impl Serialize) {
        if Self::generation(&self.store) != Some(self.generation) {
            return;
        }
        let _ = cache_files::publish(&self.directory.join(slot), |mut file| {
            let mut payload = Payload(Vec::new());
            bincode::serde::encode_into_std_write(value, &mut payload, bincode::config::legacy())?;
            let bytes = payload.0;
            file.write_all(&self.binding(slot))?;
            file.write_all(&Sha256::digest(&bytes))?;
            file.write_all(&bytes)?;
            Ok(())
        });
    }
    pub(super) fn access(&self, path: &Path) -> Option<(Image, AccessContext, Vec<Stop>)> {
        let (header, context, stops): (Vec<u8>, AccessContext, Vec<Stop>) = self.load("access")?;
        let image = Image::open_with_directory(path, serde_json::from_slice(&header).ok()?).ok()?;
        Some((image, context, stops))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_and_file_replacement_make_static_inputs_miss() {
        let directory = std::env::temp_dir().join(format!("vigo-live-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let store = directory.join("routing.sqlite");
        let context = directory.join("routing.sqlite.access-context.bin");
        fs::write(&store, b"store").unwrap();
        fs::write(&context, b"first").unwrap();
        let open = || Cache {
            directory: directory.clone(),
            store: store.clone(),
            generation: Cache::generation(&store).unwrap(),
        };
        let original = open();
        let slot = directory.join("schedule");
        original.save("schedule", "one");
        assert_eq!(original.load::<String>("schedule").as_deref(), Some("one"));
        fs::copy(&slot, directory.join("links")).unwrap();
        assert!(original.load::<String>("links").is_none());
        let mut bytes = fs::read(&slot).unwrap();
        bytes[64] ^= 1;
        fs::write(&slot, &bytes).unwrap();
        assert!(original.load::<String>("schedule").is_none());
        original.save("schedule", "two");
        let temp = directory.join("next");
        fs::write(&temp, b"other").unwrap();
        fs::rename(&temp, &context).unwrap();
        assert!(open().load::<String>("schedule").is_none());
        assert!(original.load::<String>("schedule").is_none());
        open().save("schedule", "three");
        fs::write(&store, b"new store").unwrap();
        assert!(open().load::<String>("schedule").is_none());
        fs::write(store.with_extension("sqlite-wal"), b"wal").unwrap();
        assert!(Cache::generation(&store).is_none());
        fs::remove_dir_all(directory).unwrap();
    }
}
