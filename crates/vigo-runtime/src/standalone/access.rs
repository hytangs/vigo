//! Read only the access-context columns used by the standalone runtime.
//! The portable City remains shared with Node; editor-only projections and
//! repeated transfer metadata need not become resident JSON object trees.
use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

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

/// One copy of each distinct name. Transfer rows repeat a few thousand
/// stop identifiers and provenance labels across about a hundred thousand
/// edges.
#[derive(Default)]
struct Names(HashSet<Shared>);
impl Names {
    fn get(&mut self, name: String) -> Shared {
        if let Some(shared) = self.0.get(name.as_str()) {
            return shared.clone();
        }
        let shared: Shared = name.into();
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

// The portable transfer lists dominate the JSON header. Borrow each
// complete row, then parse independent groups with a local name dictionary.
// The ordered collect preserves both outer order and transfer precedence.
fn portable_rows<'de, D, T, U>(
    input: D,
    expand: impl Fn(Rows<T>, &mut Names) -> Rows<U> + Sync,
) -> Result<Rows<U>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + Send,
    U: Send,
{
    let raw = Vec::<&serde_json::value::RawValue>::deserialize(input)?;
    let parse = |part: &[&serde_json::value::RawValue]| {
        let rows = part
            .iter()
            .map(|v| serde_json::from_str(v.get()))
            .collect::<serde_json::Result<_>>()?;
        Ok::<_, serde_json::Error>(expand(rows, &mut Names::default()))
    };
    if raw.len() < 512 {
        return parse(&raw).map_err(serde::de::Error::custom);
    }
    let chunks = raw
        .par_chunks(raw.len().div_ceil(8))
        .map(parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)?;
    Ok(chunks.into_iter().flatten().collect())
}

fn shared_transfers<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<(String, Vec<Transfer>)>, D::Error> {
    if input.is_human_readable() {
        portable_rows(input, |rows: Rows<Transfer<String>>, names| {
            expand_transfers(rows, |id| Ok::<_, std::convert::Infallible>(names.get(id))).unwrap()
        })
    } else {
        let (names, rows) = <(Vec<Shared>, Vec<(String, Vec<Transfer<u32>>)>)>::deserialize(input)?;
        expand_transfers(rows, |id| {
            names
                .get(id as usize)
                .cloned()
                .ok_or_else(|| serde::de::Error::custom("Bad transfer name"))
        })
    }
}
type Rows<T> = Vec<(String, Vec<T>)>;
fn expand_transfers<T, E>(
    rows: Rows<Transfer<T>>,
    mut name: impl FnMut(T) -> Result<Shared, E>,
) -> Result<Rows<Transfer>, E> {
    rows.into_iter()
        .map(|(from, edges)| {
            let edges = edges
                .into_iter()
                .map(|e| {
                    Ok(Transfer {
                        to_stop_id: name(e.to_stop_id)?,
                        min_transfer_time: e.min_transfer_time,
                        provenance: e.provenance.map(&mut name).transpose()?,
                        path_distance_m: e.path_distance_m,
                    })
                })
                .collect::<Result<_, E>>()?;
            Ok((from, edges))
        })
        .collect()
}

fn shared_shortcuts<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Rows<TransferShortcut>, D::Error> {
    if input.is_human_readable() {
        portable_rows(input, |rows: Rows<TransferShortcut<String>>, names| {
            expand_shortcuts(rows, |id| Ok::<_, std::convert::Infallible>(names.get(id))).unwrap()
        })
    } else {
        let (names, rows) = <(Vec<Shared>, Rows<TransferShortcut<u32>>)>::deserialize(input)?;
        expand_shortcuts(rows, |id| {
            names
                .get(id as usize)
                .cloned()
                .ok_or_else(|| serde::de::Error::custom("Bad transfer step"))
        })
    }
}
fn expand_shortcuts<T, E>(
    rows: Rows<TransferShortcut<T>>,
    mut name: impl FnMut(T) -> Result<Shared, E>,
) -> Result<Rows<TransferShortcut>, E> {
    rows.into_iter()
        .map(|(from, edges)| {
            let edges = edges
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
                .collect::<Result<_, E>>()?;
            Ok((from, edges))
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
