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
    #[serde(
        deserialize_with = "shared_transfers",
        serialize_with = "pack_transfers"
    )]
    pub transfers: Vec<(String, Vec<Transfer>)>,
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
pub(crate) struct Transfer<T = Shared> {
    pub to_stop_id: T,
    pub min_transfer_time: Option<f64>,
    pub provenance: Option<T>,
    pub path_distance_m: Option<f64>,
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
fn pack_transfers<S: serde::Serializer>(
    rows: &[(String, Vec<Transfer>)],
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
                    .map(|e| Transfer {
                        to_stop_id: d.id(&e.to_stop_id),
                        min_transfer_time: e.min_transfer_time,
                        provenance: e.provenance.as_ref().map(|p| d.id(p)),
                        path_distance_m: e.path_distance_m,
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    (d.names, packed).serialize(output)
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
fn portable_rows<'de, D, T, U, F>(input: D, expand: F) -> Result<Rows<U>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
    F: Fn(Vec<T>, &mut Names) -> Vec<U>,
{
    struct RowsVisitor<T, F>(F, std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, U, F: Fn(Vec<T>, &mut Names) -> Vec<U>> serde::de::Visitor<'de>
        for RowsVisitor<T, F>
    {
        type Value = Rows<U>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of transfer rows")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut names = Names::default();
            let mut rows = Vec::new();
            while let Some((from, edges)) = seq.next_element()? {
                rows.push((from, (self.0)(edges, &mut names)));
            }
            Ok(rows)
        }
    }
    input.deserialize_seq(RowsVisitor(expand, std::marker::PhantomData))
}

fn intern_transfers(edges: Vec<Transfer<Name<'_>>>, names: &mut Names) -> Vec<Transfer> {
    expand_transfers(edges, |id| Ok::<_, std::convert::Infallible>(names.get(id))).unwrap()
}

fn shared_transfers<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<(String, Vec<Transfer>)>, D::Error> {
    if input.is_human_readable() {
        portable_rows(input, intern_transfers)
    } else {
        let (names, rows) = <(Vec<Shared>, Vec<(String, Vec<Transfer<u32>>)>)>::deserialize(input)?;
        rows.into_iter()
            .map(|(from, edges)| {
                let edges = expand_transfers(edges, |id| {
                    names
                        .get(id as usize)
                        .cloned()
                        .ok_or_else(|| serde::de::Error::custom("Bad transfer name"))
                })?;
                Ok((from, edges))
            })
            .collect()
    }
}
type Rows<T> = Vec<(String, Vec<T>)>;
fn expand_transfers<T, E>(
    edges: Vec<Transfer<T>>,
    mut name: impl FnMut(T) -> Result<Shared, E>,
) -> Result<Vec<Transfer>, E> {
    edges
        .into_iter()
        .map(|e| {
            Ok(Transfer {
                to_stop_id: name(e.to_stop_id)?,
                min_transfer_time: e.min_transfer_time,
                provenance: e.provenance.map(&mut name).transpose()?,
                path_distance_m: e.path_distance_m,
            })
        })
        .collect()
}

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
        portable_rows(input, intern_shortcuts)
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
                    || batches(edges, intern_transfers),
                    || batches(shortcuts, intern_shortcuts),
                )
            },
        );
        let (header, mut access) = directory?;
        access.materialized.transfers = transfers?;
        access.materialized.transfer_shortcuts = paths?;
        Some((header, access))
    }
}

// Parse complete rows in place. Reconstructing a JSON array for each
// batch copies both large columns and holds those buffers during decoding.
fn batches<'a, T: Deserialize<'a>, U: Send>(
    column: &'a str,
    expand: impl Fn(Vec<T>, &mut Names) -> Vec<U> + Sync,
) -> Option<Rows<U>> {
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
    let ordered = crate::map_on_endpoint_pool(&batches, |&batch| {
        let mut names = Names::default();
        let mut rows = Vec::new();
        let mut input = batch;
        loop {
            let mut stream =
                serde_json::Deserializer::from_str(input).into_iter::<(String, Vec<T>)>();
            let (from, edges) = stream.next()?.ok()?;
            rows.push((from, expand(edges, &mut names)));
            let rest = &input[stream.byte_offset()..];
            if rest.is_empty() {
                return Some(rows);
            }
            // Require exactly one comma and a complete following row.
            // Any ambiguous boundary falls back to the full decoder.
            input = rest.strip_prefix(',')?;
        }
    });
    let mut rows = Vec::with_capacity(ordered.iter().flatten().map(Vec::len).sum());
    for batch in ordered {
        rows.extend(batch?);
    }
    Some(rows)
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
