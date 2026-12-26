//! Optional, replaceable static inputs for a first transit request. The cache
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

// A store has one replaceable slot per input. Bind the schedule header
// to its service days, so a different date starts reading SQLite immediately
// without first decoding an unrelated timetable.
#[derive(Clone, Copy)]
pub(crate) enum Slot {
    Edges,
    Access,
    Transfers,
    Links,
    Schedule([u8; 32]),
    Prefix([u8; 32]),
}
impl Slot {
    pub(super) fn schedule(key: &str) -> Self {
        Self::Schedule(Sha256::digest(key.as_bytes()).into())
    }
    pub(super) fn prefix(key: &str) -> Self {
        Self::Prefix(Sha256::digest(key.as_bytes()).into())
    }
    fn name(self) -> &'static str {
        match self {
            Self::Edges => "edges",
            Self::Access => "access",
            Self::Transfers => "transfers",
            Self::Links => "links",
            Self::Schedule(_) => "schedule",
            Self::Prefix(_) => "scheduled-prefix",
        }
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
        if (std::env::var_os("VIGO_LIVE_START").is_none()
            && std::env::var_os("VIGO_TRANSIT_START").is_none())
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
    fn binding(&self, slot: Slot) -> [u8; 32] {
        let mut digest = Sha256::new()
            .chain_update(self.generation)
            .chain_update(slot.name());
        if let Slot::Schedule(key) | Slot::Prefix(key) = slot {
            digest.update(b".columns.v2");
            digest.update(key);
        }
        if matches!(slot, Slot::Edges) {
            digest.update(b".nodes.v2");
        }
        digest.finalize().into()
    }
    pub(crate) fn load<T: DeserializeOwned>(&self, slot: Slot) -> Option<T> {
        let path = self.directory.join(slot.name());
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
        let (value, used) = bincode::serde::borrow_decode_from_slice(
            &bytes[64..],
            bincode::config::legacy().with_limit::<LIMIT>(),
        )
        .ok()?;
        (used == bytes.len() - 64 && Self::generation(&self.store) == Some(self.generation))
            .then_some(value)
    }
    pub(super) fn opening<T: DeserializeOwned + Send + 'static>(
        &self,
        slot: Slot,
    ) -> Option<JoinHandle<Option<T>>> {
        self.open_with(slot, std::convert::identity)
    }
    pub(super) fn open_with<T: DeserializeOwned, U: Send + 'static>(
        &self,
        slot: Slot,
        prepare: impl FnOnce(T) -> U + Send + 'static,
    ) -> Option<JoinHandle<Option<U>>> {
        // A stale file must not suppress the normal SQLite prefetch.
        let mut binding = [0u8; 32];
        fs::File::open(self.directory.join(slot.name()))
            .ok()?
            .read_exact(&mut binding)
            .ok()?;
        if binding != self.binding(slot) {
            return None;
        }
        let cache = self.clone();
        std::thread::Builder::new()
            .name(format!("vigo-{}", slot.name()))
            .spawn(move || cache.load(slot).map(prepare))
            .ok()
    }
    /// Writing a snapshot must never delay a route or make a query fail.
    pub(super) fn save_background(&self, slot: Slot, value: impl Serialize + Send + 'static) {
        let cache = self.clone();
        let _ = std::thread::Builder::new()
            .name(format!("vigo-save-{}", slot.name()))
            .spawn(move || {
                #[cfg(target_os = "macos")]
                super::thread_qos(super::ThreadClass::Utility);
                cache.save(slot, value);
            });
    }
    pub(crate) fn save(&self, slot: Slot, value: impl Serialize) {
        if Self::generation(&self.store) != Some(self.generation) {
            return;
        }
        let _ = cache_files::publish(
            &self.directory.join(slot.name()),
            value,
            LIMIT,
            64,
            |file, checksum, _| {
                file.write_all(&self.binding(slot))?;
                file.write_all(&checksum)
            },
        );
    }
    pub(super) fn access(&self, path: &Path) -> Option<(Image, AccessContext, Vec<Stop>)> {
        let (header, context, stops): (Vec<u8>, AccessContext, Vec<Stop>) =
            self.load(Slot::Access)?;
        let image = Image::open_with_directory(path, serde_json::from_slice(&header).ok()?).ok()?;
        Some((image, context, stops))
    }
}

// In the disposable schedule alone, store a column as one byte slice.
// A normal Serde sequence dispatches a visitor per segment per field. The
// typed service result and all public prepared City formats stay unchanged.
pub(super) mod columns {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use vigo_format::ServiceTimetableResult;

    struct Bytes<'a, T>(&'a [T]);
    impl Serialize for Bytes<'_, u8> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            s.serialize_bytes(self.0)
        }
    }
    impl Serialize for Bytes<'_, u32> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            // Borrow the whole column where its native layout is already
            // little endian. The cache writer streams it in bounded memory.
            #[cfg(target_endian = "little")]
            let bytes = crate::snapshot_slice_bytes(self.0);
            #[cfg(target_endian = "big")]
            let bytes = &self
                .0
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect::<Vec<_>>();
            s.serialize_bytes(bytes)
        }
    }

    pub(in crate::standalone) fn serialize<S: Serializer>(
        a: &ServiceTimetableResult,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let words = [
            &a.departure_seconds,
            &a.arrival_seconds,
            &a.from_stop,
            &a.to_stop,
            &a.sequence,
            &a.segment_trip,
            &a.segment_run,
            &a.trip_start,
        ]
        .map(|column| Bytes::<u32>(column));
        let flags =
            [&a.continuity_break, &a.can_board, &a.can_alight].map(|column| Bytes::<u8>(column));
        (a.stop_count, a.run_count, words, flags).serialize(s)
    }

    pub(in crate::standalone) fn deserialize<'de, D: Deserializer<'de>>(
        input: D,
    ) -> Result<ServiceTimetableResult, D::Error> {
        let (stop_count, run_count, words, flags) =
            <(u32, u32, [&[u8]; 8], [&[u8]; 3])>::deserialize(input)?;
        let n = flags[0].len();
        if flags.iter().any(|v| v.len() != n)
            || words[..7].iter().any(|v| v.len() != 4 * n)
            || !words[7].len().is_multiple_of(4)
        {
            return Err(serde::de::Error::custom("Invalid schedule column lengths"));
        }
        let [
            departure_seconds,
            arrival_seconds,
            from_stop,
            to_stop,
            sequence,
            segment_trip,
            segment_run,
            trip_start,
        ] = words.map(|v| {
            v.as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect::<Vec<_>>()
                .into()
        });
        let [continuity_break, can_board, can_alight] = flags.map(|v| v.to_vec().into());
        // ScheduleSource::new moves the identifier columns into its shared
        // name table and discards the service selection column.
        Ok(ServiceTimetableResult {
            stop_count,
            run_count,
            departure_seconds,
            arrival_seconds,
            from_stop,
            to_stop,
            sequence,
            segment_trip,
            segment_run,
            trip_start,
            continuity_break,
            can_board,
            can_alight,
            stop_ids: vec![],
            trip_ids: vec![],
            route_ids: vec![],
            service_ids: vec![],
            direction_ids: vec![],
            trip_service_dates: vec![],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::standalone::city::ScheduleSource;

    fn schedule() -> ScheduleSource {
        use vigo_format::ServiceTimetableResult;
        ScheduleSource::new(
            "day".into(),
            ServiceTimetableResult {
                stop_count: 3,
                run_count: 1,
                stop_ids: vec!["a".into(), "b".into(), "c".into()],
                trip_ids: vec!["trip".into()],
                route_ids: vec!["route".into()],
                direction_ids: vec!["0".into()],
                trip_service_dates: vec!["2026-01-01".into()],
                service_ids: vec!["weekday".into()],
                departure_seconds: vec![36000, 36060].into(),
                arrival_seconds: vec![36060, 36300].into(),
                from_stop: vec![0, 1].into(),
                to_stop: vec![1, 2].into(),
                sequence: vec![2, 4].into(),
                segment_trip: vec![0, 0].into(),
                segment_run: vec![0, 0].into(),
                trip_start: vec![0, 2].into(),
                continuity_break: vec![0, 0].into(),
                can_board: vec![1, 0].into(),
                can_alight: vec![0, 1].into(),
            },
        )
    }

    #[test]
    fn shared_columns_match_full_compilation_and_isolate_edits() {
        use crate::realtime::{Clock, Input, resolve_updates};
        use serde_json::json;

        let source = schedule().share_columns();
        let input = Input {
            snapshot: &json!({"feedTimestamp":1000,"tripUpdates":[{"tripId":"trip","delaySeconds":90}]}),
            start_date: None,
            stations: &[],
            routes: &[],
        };
        let clock = Clock {
            date: "2026-01-01".parse().unwrap(),
            zone: None,
        };
        let mut changes = resolve_updates(&source.schedule(), &input, clock, 1000., &[]).unwrap();
        let mut view = source.retimed(&changes).unwrap();
        let general = changes.compile(&source.schedule()).unwrap();
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            serde_json::to_value(general).unwrap()
        );
        assert_eq!(view.departure_seconds[0], 36090);
        assert_eq!(source.arrays.departure_seconds[0], 36000);
        assert_eq!(view.can_board.as_ptr(), source.arrays.can_board.as_ptr());
        view.can_board[0] = 0;
        assert_eq!(source.arrays.can_board[0], 1);
        changes.canceled[0] = 1;
        assert!(source.retimed(&changes).is_none());
        changes.canceled[0] = 0;
        changes.replacements[0].stops[0].can_board = false;
        assert!(source.retimed(&changes).is_none());
    }

    #[test]
    fn schedule_columns_round_trip_and_reject_mismatched_lengths() {
        let mut source = schedule();
        let decode = |value: &ScheduleSource| {
            let config = bincode::config::legacy().with_limit::<LIMIT>();
            let bytes = bincode::serde::encode_to_vec(value, config).unwrap();
            bincode::serde::borrow_decode_from_slice::<ScheduleSource, _>(&bytes, config)
        };
        let (restored, _) = decode(&source).unwrap();
        assert_eq!(restored.key, source.key);
        assert_eq!(restored.names.stop_ids, source.names.stop_ids);
        assert_eq!(restored.names.trip_ids, source.names.trip_ids);
        assert_eq!(
            serde_json::to_value(&restored.arrays).unwrap(),
            serde_json::to_value(&source.arrays).unwrap()
        );
        source.arrays.can_board = vec![1].into();
        assert!(decode(&source).is_err());
        source.arrays.can_board = vec![1, 0].into();
        source.arrays.arrival_seconds = vec![36060].into();
        assert!(decode(&source).is_err());
    }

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
        let day = Slot::schedule("day 1");
        original.save(day, "one");
        let prefix = Slot::prefix("day 1");
        original.save(prefix, "limited");
        assert_eq!(open().load::<String>(prefix).unwrap(), "limited");
        assert!(open().opening::<String>(Slot::prefix("day 2")).is_none());
        assert_eq!(original.load::<String>(day).as_deref(), Some("one"));
        assert!(
            original
                .opening::<String>(Slot::schedule("day 2"))
                .is_none()
        );
        fs::copy(&slot, directory.join("links")).unwrap();
        assert!(original.load::<String>(Slot::Links).is_none());
        let mut bytes = fs::read(&slot).unwrap();
        bytes[64] ^= 1;
        fs::write(&slot, &bytes).unwrap();
        assert!(original.load::<String>(day).is_none());
        original.save(day, "two");
        let temp = directory.join("next");
        // Windows can give two quick writes the same time, and the stamp has no
        // file identity there, so the replacement differs in length.
        let other: &[u8] = if cfg!(unix) { b"other" } else { b"longer" };
        fs::write(&temp, other).unwrap();
        fs::rename(&temp, &context).unwrap();
        assert!(open().load::<String>(day).is_none());
        assert!(original.load::<String>(day).is_none());
        open().save(day, "three");
        fs::write(&store, b"new store").unwrap();
        assert!(open().load::<String>(day).is_none());
        fs::write(store.with_extension("sqlite-wal"), b"wal").unwrap();
        assert!(Cache::generation(&store).is_none());
        fs::remove_dir_all(directory).unwrap();
    }
}
