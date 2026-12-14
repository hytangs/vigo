//! Read only the access-context columns used by the standalone runtime.
//! The portable City remains shared with Node; editor-only projections and
//! repeated transfer metadata need not become resident JSON object trees.
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

/// A stop identifier or provenance label that many rows repeat, kept once.
pub(crate) type Shared = Arc<str>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccessContext {
    pub schema_version: String,
    pub source_artifact_identity: String,
    pub access_policy_identity: String,
    pub materialized: Materialized,
    pub station_paths: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Materialized {
    #[serde(deserialize_with = "shared_transfers")]
    pub transfers: Vec<(String, Vec<Transfer>)>,
    #[serde(deserialize_with = "shared_shortcuts")]
    pub transfer_shortcuts: Vec<(String, Vec<TransferShortcut>)>,
    pub declared_pathway_stops: Vec<String>,
    pub station_members: Vec<(String, Vec<String>)>,
    pub stop_records: Vec<(String, StopRecord)>,
    pub forbidden_transfer_pairs: Vec<String>,
    pub stop_access_index: AccessIndex,
}

// The standalone engine consumes only these normalized stop fields. Deserialize
// them directly instead of allocating each record's editor and GTFS metadata.
// Value retains the existing null/type checks for legacy prepared Cities.
#[derive(Deserialize)]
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccessIndex {
    pub ready: bool,
    pub direct_service_stop_ids: Vec<String>,
    pub departure_service_stop_ids: Vec<String>,
    pub arrival_service_stop_ids: Vec<String>,
}

pub(crate) struct Transfer {
    pub to_stop_id: Shared,
    pub min_transfer_time: Option<f64>,
    pub provenance: Option<Shared>,
    pub path_distance_m: Option<f64>,
}

pub(crate) struct TransferShortcut {
    pub to_stop_id: Shared,
    pub min_transfer_time: f64,
    pub steps: Vec<TransferStep>,
}

pub(crate) struct TransferStep {
    pub from_stop_id: Shared,
    pub to_stop_id: Shared,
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

// The rows as stored; each becomes a row of shared names once read.
#[derive(Deserialize)]
struct TransferRow {
    to_stop_id: String,
    min_transfer_time: Option<f64>,
    provenance: Option<String>,
    path_distance_m: Option<f64>,
}

#[derive(Deserialize)]
struct ShortcutRow {
    to_stop_id: String,
    min_transfer_time: f64,
    steps: Vec<StepRow>,
}

#[derive(Deserialize)]
struct StepRow {
    from_stop_id: String,
    to_stop_id: String,
    min_transfer_time: f64,
}

fn shared_transfers<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<(String, Vec<Transfer>)>, D::Error> {
    let rows = Vec::<(String, Vec<TransferRow>)>::deserialize(input)?;
    let mut names = Names::default();
    Ok(rows
        .into_iter()
        .map(|(from, edges)| {
            let edges = edges
                .into_iter()
                .map(|edge| Transfer {
                    to_stop_id: names.get(edge.to_stop_id),
                    min_transfer_time: edge.min_transfer_time,
                    provenance: edge.provenance.map(|p| names.get(p)),
                    path_distance_m: edge.path_distance_m,
                })
                .collect();
            (from, edges)
        })
        .collect())
}

fn shared_shortcuts<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<(String, Vec<TransferShortcut>)>, D::Error> {
    let rows = Vec::<(String, Vec<ShortcutRow>)>::deserialize(input)?;
    let mut names = Names::default();
    Ok(rows
        .into_iter()
        .map(|(from, shortcuts)| {
            let shortcuts = shortcuts
                .into_iter()
                .map(|shortcut| TransferShortcut {
                    to_stop_id: names.get(shortcut.to_stop_id),
                    min_transfer_time: shortcut.min_transfer_time,
                    steps: shortcut
                        .steps
                        .into_iter()
                        .map(|step| TransferStep {
                            from_stop_id: names.get(step.from_stop_id),
                            to_stop_id: names.get(step.to_stop_id),
                            min_transfer_time: step.min_transfer_time,
                        })
                        .collect(),
                })
                .collect();
            (from, shortcuts)
        })
        .collect())
}
