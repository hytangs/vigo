//! Read only the access-context columns used by the standalone runtime.
//! The portable City remains shared with Node; editor-only projections and
//! repeated transfer metadata need not become resident JSON object trees.
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{borrow::Cow, collections::HashSet, hash::BuildHasherDefault, sync::Arc};

/// A stop identifier or provenance label that many rows repeat, kept once.
pub(crate) type Shared = Arc<str>;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccessContext {
    pub schema_version: String,
    pub source_artifact_identity: String,
    pub access_policy_identity: String,
    pub materialized: Materialized,
    #[serde(with = "paths")]
    pub station_paths: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Materialized {
    pub transfers: Transfers,
    #[serde(
        deserialize_with = "shared_shortcuts",
        serialize_with = "pack_shortcuts"
    )]
    pub transfer_shortcuts: Vec<(String, Vec<TransferShortcut>)>,
    pub declared_pathway_stops: Vec<String>,
    pub station_members: Vec<(String, Vec<String>)>,
    #[serde(deserialize_with = "records")]
    pub stop_records: Vec<(String, StopRecord)>,
    pub forbidden_transfer_pairs: Vec<String>,
    pub stop_access_index: AccessIndex,
}

// The standalone engine consumes only these normalized stop fields. Deserialize
// them directly instead of allocating each record's editor and GTFS metadata.
// Value retains the existing null/type checks for legacy prepared Cities.
#[derive(Serialize, Deserialize)]
pub(crate) struct StopRecord {
    #[serde(default)]
    pub name: Value,
    #[serde(default)]
    pub lon: Value,
    #[serde(default)]
    pub lat: Value,
    #[serde(default)]
    pub parent_station: Value,
    #[serde(default)]
    pub location_type: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccessIndex {
    pub ready: bool,
    pub direct_service_stop_ids: Vec<String>,
    pub departure_service_stop_ids: Vec<String>,
    pub arrival_service_stop_ids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Transfer<T> {
    pub to_stop_id: T,
    pub min_transfer_time: Option<f64>,
    pub provenance: Option<T>,
    pub path_distance_m: Option<f64>,
}

/// Walking transfers grouped by origin stop. A region has hundreds of
/// thousands, so an edge holds indices into one name table, not its own text.
#[derive(Default)]
pub(crate) struct Transfers {
    names: Vec<Shared>,
    /// Each origin stop, with the end of its edges.
    rows: Vec<(String, usize)>,
    edges: Vec<TransferEdge>,
}

/// `u32::MAX` is an absent provenance, and NaN an absent number: neither the
/// portable JSON nor the packed form can hold a NaN.
struct TransferEdge {
    to: u32,
    provenance: u32,
    min_transfer_time: f64,
    path_distance_m: f64,
}

impl Transfers {
    /// The number of transfers from every stop.
    pub(super) fn edge_count(&self) -> usize {
        self.edges.len()
    }
    /// Each origin stop, in row order.
    pub(super) fn origins(&self) -> impl Iterator<Item = &String> {
        self.rows.iter().map(|(from, _)| from)
    }
    /// The transfers of one row.
    pub(super) fn row(&self, index: usize) -> impl Iterator<Item = Transfer<&str>> {
        self.ids(index).map(|e| Transfer {
            to_stop_id: &*self.names[e.to_stop_id as usize],
            min_transfer_time: e.min_transfer_time,
            provenance: e.provenance.map(|p| &*self.names[p as usize]),
            path_distance_m: e.path_distance_m,
        })
    }
    fn ids(&self, index: usize) -> impl ExactSizeIterator<Item = Transfer<u32>> {
        let start = index.checked_sub(1).map_or(0, |i| self.rows[i].1);
        let present = |v: f64| (!v.is_nan()).then_some(v);
        self.edges[start..self.rows[index].1]
            .iter()
            .map(move |e| Transfer {
                to_stop_id: e.to,
                min_transfer_time: present(e.min_transfer_time),
                provenance: (e.provenance != u32::MAX).then_some(e.provenance),
                path_distance_m: present(e.path_distance_m),
            })
    }
    fn push_row<T>(
        &mut self,
        from: String,
        edges: impl IntoIterator<Item = Transfer<T>>,
        mut id: impl FnMut(&mut Vec<Shared>, T) -> u32,
    ) {
        for e in edges {
            let edge = TransferEdge {
                to: id(&mut self.names, e.to_stop_id),
                provenance: e.provenance.map_or(u32::MAX, |p| id(&mut self.names, p)),
                min_transfer_time: e.min_transfer_time.unwrap_or(f64::NAN),
                path_distance_m: e.path_distance_m.unwrap_or(f64::NAN),
            };
            self.edges.push(edge);
        }
        self.rows.push((from, self.edges.len()));
    }
    /// Joins consecutive parts, naming each stop once in order of first use.
    fn join(parts: Vec<Self>) -> Self {
        let mut parts = parts.into_iter();
        let mut all = parts.next().unwrap_or_default();
        let mut names = NameIds::of(&all.names);
        all.rows
            .reserve_exact(parts.as_slice().iter().map(|p| p.rows.len()).sum());
        all.edges
            .reserve_exact(parts.as_slice().iter().map(|p| p.edges.len()).sum());
        for part in parts {
            let ids: Vec<u32> = part
                .names
                .iter()
                .map(|name| names.get(&mut all.names, name))
                .collect();
            let base = all.edges.len();
            all.edges
                .extend(part.edges.into_iter().map(|e| TransferEdge {
                    to: ids[e.to as usize],
                    provenance: ids.get(e.provenance as usize).copied().unwrap_or(u32::MAX),
                    ..e
                }));
            all.rows
                .extend(part.rows.into_iter().map(|(from, end)| (from, base + end)));
        }
        all
    }
    fn shrink(mut self) -> Self {
        self.names.shrink_to_fit();
        self.rows.shrink_to_fit();
        self.edges.shrink_to_fit();
        self
    }
    pub(super) fn heap_bytes(&self) -> usize {
        use super::memory::Heap;
        self.names.heap_bytes()
            + self.rows.heap_bytes()
            + self.edges.capacity() * size_of::<TransferEdge>()
    }
}

/// The index of each name in a table that keeps one copy of it.
#[derive(Default)]
struct NameIds(vigo_format::IdMap<Shared, u32>);
impl NameIds {
    fn of(names: &[Shared]) -> Self {
        Self(names.iter().cloned().zip(0..).collect())
    }
    fn get(&mut self, names: &mut Vec<Shared>, name: &str) -> u32 {
        if let Some(&id) = self.0.get(name) {
            return id;
        }
        let id = names.len() as u32;
        let shared: Shared = name.into();
        names.push(shared.clone());
        self.0.insert(shared, id);
        id
    }
}

// Binary cache rows reference the name table. The portable JSON keeps the
// original inline names.
impl Serialize for Transfers {
    fn serialize<S: serde::Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        let rows: Vec<_> = (0..self.rows.len())
            .map(|i| (&self.rows[i].0, self.ids(i).collect::<Vec<_>>()))
            .collect();
        (&self.names, rows).serialize(output)
    }
}
impl<'de> Deserialize<'de> for Transfers {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let mut transfers = Self::default();
        if input.is_human_readable() {
            let mut names = NameIds::default();
            portable_rows(input, |from, edges: Vec<Transfer<Name<'de>>>| {
                transfers.push_row(from, edges, |table, Name(name)| names.get(table, &name));
            })?;
        } else {
            let (names, rows) =
                <(Vec<Shared>, Vec<(String, Vec<Transfer<u32>>)>)>::deserialize(input)?;
            let known = |id: u32| (id as usize) < names.len();
            if !rows
                .iter()
                .flat_map(|(_, edges)| edges)
                .all(|e| known(e.to_stop_id) && e.provenance.is_none_or(known))
            {
                return Err(serde::de::Error::custom("Bad transfer name"));
            }
            transfers.names = names;
            for (from, edges) in rows {
                transfers.push_row(from, edges, |_, id| id);
            }
        }
        Ok(transfers.shrink())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TransferShortcut<T = Shared> {
    pub to_stop_id: T,
    pub min_transfer_time: f64,
    pub steps: Vec<TransferStep<T>>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TransferStep<T = Shared> {
    pub from_stop_id: T,
    pub to_stop_id: T,
    pub min_transfer_time: f64,
}

// Borrow ordinary identifiers directly from the decompressed JSON. Escaped
// strings still decode to their original text before interning.
#[derive(Deserialize)]
struct Name<'a>(#[serde(borrow)] Cow<'a, str>);

/// One copy of each distinct name. Transfer rows repeat a few thousand
/// stop identifiers and provenance labels across about a hundred thousand
/// edges.
#[derive(Default)]
struct Names(HashSet<Shared, BuildHasherDefault<vigo_format::IdHasher>>);
impl Names {
    fn get(&mut self, Name(name): Name<'_>) -> Shared {
        if let Some(shared) = self.0.get(name.as_ref()) {
            return shared.clone();
        }
        let shared: Shared = name.as_ref().into();
        self.0.insert(shared.clone());
        shared
    }
}

// Binary cache rows reference a shared dictionary. The portable JSON
// projection below still accepts the original inline names.
#[derive(Default)]
struct Dictionary<'a> {
    names: Vec<&'a str>,
    ids: vigo_format::IdMap<&'a str, u32>,
}
impl<'a> Dictionary<'a> {
    fn id(&mut self, name: &'a str) -> u32 {
        *self.ids.entry(name).or_insert_with(|| {
            self.names.push(name);
            (self.names.len() - 1) as u32
        })
    }
}
fn pack_shortcuts<S: serde::Serializer>(
    rows: &[(String, Vec<TransferShortcut>)],
    output: S,
) -> Result<S::Ok, S::Error> {
    let mut d = Dictionary::default();
    let packed: Vec<_> = rows
        .iter()
        .map(|(from, edges)| {
            (
                from,
                edges
                    .iter()
                    .map(|e| TransferShortcut {
                        to_stop_id: d.id(&e.to_stop_id),
                        min_transfer_time: e.min_transfer_time,
                        steps: e
                            .steps
                            .iter()
                            .map(|s| TransferStep {
                                from_stop_id: d.id(&s.from_stop_id),
                                to_stop_id: d.id(&s.to_stop_id),
                                min_transfer_time: s.min_transfer_time,
                            })
                            .collect(),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    (d.names, packed).serialize(output)
}

// Decode each portable row once. Only the current row needs temporary
// storage, and all rows in a column share the same dictionary.
fn portable_rows<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
    push: impl FnMut(String, Vec<T>),
) -> Result<(), D::Error> {
    struct RowsVisitor<T, F>(F, std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, F: FnMut(String, Vec<T>)> serde::de::Visitor<'de>
        for RowsVisitor<T, F>
    {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of transfer rows")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            mut self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while let Some((from, edges)) = seq.next_element()? {
                (self.0)(from, edges);
            }
            Ok(())
        }
    }
    input.deserialize_seq(RowsVisitor(push, std::marker::PhantomData))
}

type Rows<T> = Vec<(String, Vec<T>)>;
fn intern_shortcuts(
    edges: Vec<TransferShortcut<Name<'_>>>,
    names: &mut Names,
) -> Vec<TransferShortcut> {
    expand_shortcuts(edges, |id| Ok::<_, std::convert::Infallible>(names.get(id))).unwrap()
}

fn shared_shortcuts<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Rows<TransferShortcut>, D::Error> {
    if input.is_human_readable() {
        let mut names = Names::default();
        let mut rows = Vec::new();
        portable_rows(input, |from, edges| {
            rows.push((from, intern_shortcuts(edges, &mut names)));
        })?;
        Ok(rows)
    } else {
        let (names, rows) = <(Vec<Shared>, Rows<TransferShortcut<u32>>)>::deserialize(input)?;
        rows.into_iter()
            .map(|(from, edges)| {
                let edges = expand_shortcuts(edges, |id| {
                    names
                        .get(id as usize)
                        .cloned()
                        .ok_or_else(|| serde::de::Error::custom("Bad transfer step"))
                })?;
                Ok((from, edges))
            })
            .collect()
    }
}
fn expand_shortcuts<T, E>(
    edges: Vec<TransferShortcut<T>>,
    mut name: impl FnMut(T) -> Result<Shared, E>,
) -> Result<Vec<TransferShortcut>, E> {
    edges
        .into_iter()
        .map(|e| {
            Ok(TransferShortcut {
                to_stop_id: name(e.to_stop_id)?,
                min_transfer_time: e.min_transfer_time,
                steps: e
                    .steps
                    .into_iter()
                    .map(|s| {
                        Ok(TransferStep {
                            from_stop_id: name(s.from_stop_id)?,
                            to_stop_id: name(s.to_stop_id)?,
                            min_transfer_time: s.min_transfer_time,
                        })
                    })
                    .collect::<Result<_, E>>()?,
            })
        })
        .collect()
}

// The binary projection stores the validated Stop columns separately, so
// its stop_records field is always empty. JSON remains the portable source.
fn records<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<(String, StopRecord)>, D::Error> {
    if input.is_human_readable() {
        return Vec::deserialize(input);
    }
    let rows = Vec::<()>::deserialize(input)?;
    if !rows.is_empty() {
        return Err(serde::de::Error::custom("Unexpected raw stop records"));
    }
    Ok(Vec::new())
}
mod paths {
    use super::*;
    pub(super) fn serialize<S: serde::Serializer>(paths: &Value, s: S) -> Result<S::Ok, S::Error> {
        serde_json::to_vec(paths)
            .map_err(serde::ser::Error::custom)?
            .serialize(s)
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Value, D::Error> {
        if input.is_human_readable() {
            return Value::deserialize(input);
        }
        serde_json::from_slice(&Vec::<u8>::deserialize(input)?).map_err(serde::de::Error::custom)
    }
}

impl AccessContext {
    pub(super) fn decode(text: &str) -> vigo_format::FormatResult<(Value, Self)> {
        if text.len() >= 1024 * 1024
            && let Some(result) = Self::parallel(text)
        {
            return Ok(result);
        }
        vigo_format::Snapshot::metadata(text)
    }

    // The native writer emits consecutive rows grouped by source stop.
    // Only split its two large columns. Other field orders, whitespace,
    // unrecognized rows or invalid boundaries use the ordinary decoder.
    fn parallel(text: &str) -> Option<(Value, Self)> {
        const BEGIN: &str = ",\"materialized\":{\"transfers\":[";
        const MIDDLE: &str = "],\"transferShortcuts\":[";
        const END: &str = "],\"stationMembers\":";
        let (head, rest) = text.split_once(BEGIN)?;
        // Check that the marker is a direct field of the outer metadata.
        // A nested or escaped occurrence cannot finish this JSON object.
        let prefix = head.strip_prefix("{\"metadata\":")?;
        if prefix.len() > 65536
            || !serde_json::from_str::<Value>(&format!("{prefix}}}"))
                .ok()?
                .is_object()
        {
            return None;
        }
        let (edges, rest) = rest.split_once(MIDDLE)?;
        let (shortcuts, tail) = rest.split_once(END)?;
        let (directory, (transfers, paths)) = crate::join_endpoint_access(
            || {
                vigo_format::Snapshot::metadata::<Self>(&[head, BEGIN, MIDDLE, END, tail].concat())
                    .ok()
            },
            || {
                crate::join_endpoint_access(
                    || {
                        let parts = batches(edges, |rows| {
                            let (mut part, mut names) = (Transfers::default(), NameIds::default());
                            rows.each(|from, edges: Vec<Transfer<Name<'_>>>| {
                                part.push_row(from, edges, |table, Name(name)| {
                                    names.get(table, &name)
                                });
                            })?;
                            Some(part)
                        })?;
                        Some(Transfers::join(parts).shrink())
                    },
                    || {
                        let parts = batches(shortcuts, |rows| {
                            let (mut part, mut names) = (Vec::new(), Names::default());
                            rows.each(|from, edges| {
                                part.push((from, intern_shortcuts(edges, &mut names)));
                            })?;
                            Some(part)
                        })?;
                        Some(parts.into_iter().flatten().collect())
                    },
                )
            },
        );
        let (header, mut access) = directory?;
        access.materialized.transfers = transfers?;
        access.materialized.transfer_shortcuts = paths?;
        Some((header, access))
    }
}

/// Complete, comma-separated rows of one portable column.
struct Batch<'a>(&'a str);
impl<'a> Batch<'a> {
    /// Parses the rows in place. Reconstructing a JSON array would copy both
    /// large columns and hold those buffers during decoding.
    fn each<T: Deserialize<'a>>(self, mut row: impl FnMut(String, Vec<T>)) -> Option<()> {
        let mut input = self.0;
        loop {
            let mut stream =
                serde_json::Deserializer::from_str(input).into_iter::<(String, Vec<T>)>();
            let (from, edges) = stream.next()?.ok()?;
            row(from, edges);
            let rest = &input[stream.byte_offset()..];
            if rest.is_empty() {
                return Some(());
            }
            // Require exactly one comma and a complete following row.
            // Any ambiguous boundary falls back to the full decoder.
            input = rest.strip_prefix(',')?;
        }
    }
}

/// Decodes a column in consecutive batches on the endpoint pool, in order.
fn batches<'a, U: Send>(
    column: &'a str,
    decode: impl Fn(Batch<'a>) -> Option<U> + Sync,
) -> Option<Vec<U>> {
    if column.is_empty() {
        return Some(Vec::new());
    }
    let size = column.len().div_ceil(4).max(384 * 1024);
    let mut remaining = column;
    let mut batches = Vec::new();
    while remaining.len() > size {
        let skip = remaining.floor_char_boundary(size);
        let Some(pos) = remaining[skip..].find("]],[\"") else {
            break;
        };
        let end = skip + pos + 2;
        batches.push(&remaining[..end]);
        remaining = &remaining[end + 1..];
    }
    batches.push(remaining);
    crate::map_on_endpoint_pool(&batches, |&batch| decode(Batch(batch)))
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vigo_format::Snapshot;

    // Match the directory order used by the portable writer. A quoted stop
    // ID, non-ASCII text and unknown annotations must survive partitioning.
    fn metadata() -> String {
        let mut edges = Vec::new();
        let mut paths = Vec::new();
        for i in 0..5_000 {
            edges.push(format!(r#"["A{i}",[{{"to_stop_id":"T\"羊","min_transfer_time":{i}.5,"provenance":"GTFS","unknown":[[2]]}}]]"#));
            paths.push(format!(r#"["B{i}",[{{"to_stop_id":"T\"羊","min_transfer_time":{i},"steps":[{{"from_stop_id":"A{i}","to_stop_id":"T\"羊","min_transfer_time":{i}}}]}}]]"#));
        }
        [
            r#"{"metadata":{"schemaVersion":"v","sourceArtifactIdentity":"s","accessPolicyIdentity":"p","materialized":{"transfers":["#,
            &edges.join(","),
            r#"],"transferShortcuts":["#,
            &paths.join(","),
            r#"],"stationMembers":[],"declaredPathwayStops":[],"stopRecords":[],"forbiddenTransferPairs":[],"stopAccessIndex":{"ready":true,"directServiceStopIds":[],"departureServiceStopIds":[],"arrivalServiceStopIds":[]}},"stationPaths":{"names":["T"]}},"arrays":{}}"#,
        ].concat()
    }

    #[test]
    fn partitioned_directory_matches_full_decode_and_legacy_order() {
        let text = metadata();
        assert!(text.len() > 1 << 20);
        let (expected_header, expected) = Snapshot::metadata::<AccessContext>(&text).unwrap();
        let (actual_header, actual) = AccessContext::parallel(&text).unwrap();
        let packed =
            |c: AccessContext| bincode::serde::encode_to_vec(c, bincode::config::legacy()).unwrap();
        let bytes = packed(expected);
        assert_eq!(expected_header, actual_header);
        assert_eq!(packed(actual), bytes);
        let legacy = text.replacen(r#""transfers":["#, r#""transfers": ["#, 1);
        assert!(AccessContext::parallel(&legacy).is_none());
        assert_eq!(packed(AccessContext::decode(&legacy).unwrap().1), bytes);
    }

    #[test]
    fn transfer_table_keeps_the_packed_layout_and_absent_values() {
        type Row<T> = Vec<(String, Vec<Transfer<T>>)>;
        let legacy = bincode::config::legacy();
        let text = r#"[["A",[{"to_stop_id":"B","min_transfer_time":1.5,"provenance":"GTFS"},
            {"to_stop_id":"A","provenance":null,"path_distance_m":0}]],["C",[]],
            ["B",[{"to_stop_id":"C","min_transfer_time":0,"provenance":"B","path_distance_m":7.25}]]]"#;
        let transfers: Transfers = serde_json::from_str(text).unwrap();
        assert_eq!(transfers.edge_count(), 3);
        assert_eq!(transfers.origins().collect::<Vec<_>>(), ["A", "C", "B"]);
        let row = |t: &Transfers, i| {
            t.row(i)
                .map(|e| {
                    let (to, provenance) =
                        (e.to_stop_id.to_owned(), e.provenance.map(String::from));
                    (to, e.min_transfer_time, provenance, e.path_distance_m)
                })
                .collect::<Vec<_>>()
        };
        let label = |v: &str| Some(v.to_owned());
        assert_eq!(
            row(&transfers, 0),
            [
                ("B".into(), Some(1.5), label("GTFS"), None),
                ("A".into(), None, None, Some(0.))
            ]
        );
        assert!(row(&transfers, 1).is_empty());
        assert_eq!(
            row(&transfers, 2),
            [("C".into(), Some(0.), label("B"), Some(7.25))]
        );

        // Earlier runtimes read and write this cache as inline rows.
        let bytes = bincode::serde::encode_to_vec(&transfers, legacy).unwrap();
        let ((names, rows), used): ((Vec<String>, Row<u32>), _) =
            bincode::serde::decode_from_slice(&bytes, legacy).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(names, ["B", "GTFS", "A", "C"]);
        assert_eq!(rows[0].1[1].provenance, None);
        let pack = |rows: &Row<u32>| bincode::serde::encode_to_vec((&names, rows), legacy).unwrap();
        assert_eq!(pack(&rows), bytes);
        let read = |bytes: &[u8]| {
            bincode::serde::decode_from_slice::<Transfers, _>(bytes, legacy).map(|(t, _)| t)
        };
        let restored = read(&bytes).unwrap();
        for i in 0..3 {
            assert_eq!(row(&restored, i), row(&transfers, i));
        }
        let mut broken = rows;
        broken[2].1[0].to_stop_id = 4;
        assert!(read(&pack(&broken)).is_err());
    }

    #[test]
    fn partitioning_rejects_invalid_directories() {
        let text = metadata();
        for broken in [
            text.replacen(r#""A2500""#, r#"42"#, 1),
            text.replacen(r#""B2000""#, r#"null"#, 1),
            text.replacen(r#"]],[""#, r#"]],,[""#, 1),
            text.replacen("]],\"transferShortcuts\":", "]],\"transferShortcuts\":,", 1),
            text.replacen(
                "}]]],\"transferShortcuts\":",
                "}]],],\"transferShortcuts\":",
                1,
            ),
            text.replacen("}]]],\"stationMembers\":", "}]],],\"stationMembers\":", 1),
            text.replacen(r#""materialized":"#, r#""nested":{ "materialized":"#, 1),
            text + "!",
        ] {
            assert!(Snapshot::metadata::<AccessContext>(&broken).is_err());
            assert!(AccessContext::decode(&broken).is_err());
        }
    }
}
