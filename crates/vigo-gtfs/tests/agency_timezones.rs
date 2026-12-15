//! Agency timezones in feed, merged and City stores: links of one zone are
//! one clock, feeds in different zones share a recorded City clock, and only
//! agencies of one feed in different zones still block routing.
mod support;

use rusqlite::Connection;
use std::path::{Path, PathBuf};
use support::{entry, scratch, write_zip};
use vigo_format::js::Js;
use vigo_gtfs::{BuildOptions, Feed, StoreSource, build_city_store, build_store, merge_stores};

/// A feed whose agencies declare `zones`, with `trips` one-hop trips.
fn feed(directory: &Path, name: &str, zones: &[&str], trips: usize) -> PathBuf {
    let agency = zones
        .iter()
        .enumerate()
        .map(|(i, zone)| format!("A{i},Agency {i},https://example.test,{zone}\n"))
        .collect::<String>();
    let routes = (0..zones.len())
        .map(|i| format!("R{i},A{i},R{i},3\n"))
        .collect::<String>();
    let trip_rows = (0..trips)
        .map(|t| format!("R{},S,T{t}\n", t % zones.len()))
        .collect::<String>();
    let stop_times = (0..trips)
        .map(|t| {
            format!(
                "T{t},S1,1,08:{t:02}:00,08:{t:02}:00\nT{t},S2,2,08:{:02}:00,08:{:02}:00\n",
                t + 5,
                t + 5
            )
        })
        .collect::<String>();
    let tables = [
        (
            "agency.txt",
            format!("agency_id,agency_name,agency_url,agency_timezone\n{agency}"),
        ),
        (
            "routes.txt",
            format!("route_id,agency_id,route_short_name,route_type\n{routes}"),
        ),
        (
            "stops.txt",
            "stop_id,stop_name,stop_lat,stop_lon\nS1,One,40.0,-105.0\nS2,Two,40.01,-105.0\n".into(),
        ),
        (
            "trips.txt",
            format!("route_id,service_id,trip_id\n{trip_rows}"),
        ),
        (
            "stop_times.txt",
            format!("trip_id,stop_id,stop_sequence,arrival_time,departure_time\n{stop_times}"),
        ),
        (
            "calendar_dates.txt",
            "service_id,date,exception_type\nS,20260701,1\n".into(),
        ),
    ];
    let entries: Vec<_> = tables
        .iter()
        .map(|(name, content)| entry(name, content.as_bytes()))
        .collect();
    write_zip(directory, &format!("{name}.zip"), &entries)
}

fn codes(metadata: &Js, key: &str) -> Vec<String> {
    match metadata.get(key) {
        Some(Js::Array(features)) => features
            .iter()
            .filter_map(|feature| feature.get("code").and_then(Js::as_str).map(str::to_owned))
            .collect(),
        _ => vec![],
    }
}

fn strings(metadata: &Js, key: &str) -> Vec<String> {
    match metadata.get(key) {
        Some(Js::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => vec![],
    }
}

fn source_zones(metadata: &Js) -> Vec<(String, Option<String>)> {
    match metadata.get("sourceStores") {
        Some(Js::Array(stores)) => stores
            .iter()
            .map(|store| {
                (
                    store.get("scope").and_then(Js::as_str).unwrap().to_owned(),
                    store
                        .get("timezone")
                        .and_then(Js::as_str)
                        .map(str::to_owned),
                )
            })
            .collect(),
        _ => vec![],
    }
}

fn city(directory: &Path, feeds: &[(&str, &PathBuf)]) -> Js {
    let feeds: Vec<Feed> = feeds
        .iter()
        .map(|(scope, path)| Feed {
            scope: (*scope).into(),
            path: (*path).clone(),
        })
        .collect();
    let output = directory.join(format!("{}.sqlite", feeds.len()));
    let _ = std::fs::remove_file(&output);
    build_city_store(&feeds, &output, &BuildOptions::default(), &mut |_| {}).unwrap()
}

#[test]
fn a_link_and_its_zone_are_one_timezone() {
    let directory = scratch("timezone-aliases");
    let metro = feed(&directory, "metro", &["America/New_York"], 2);
    let connector = feed(&directory, "connector", &["US/Eastern"], 1);
    for metadata in [
        city(&directory, &[("metro", &metro), ("connector", &connector)]),
        build_store(
            &connector,
            &directory.join("connector.sqlite"),
            &BuildOptions::default(),
            false,
            &mut |_| {},
        )
        .unwrap(),
    ] {
        assert!(codes(&metadata, "blockingRoutingFeatures").is_empty());
        assert!(
            !codes(&metadata, "routingLimitations").contains(&"multiple_agency_timezones".into())
        );
        assert_eq!(strings(&metadata, "agencyTimezones"), ["America/New_York"]);
        assert_eq!(
            metadata.get("timezone").and_then(Js::as_str),
            Some("America/New_York")
        );
    }
    // Agencies of one feed may spell their shared zone differently.
    let mixed = feed(&directory, "mixed", &["America/New_York", "US/Eastern"], 2);
    let metadata = build_store(
        &mixed,
        &directory.join("mixed.sqlite"),
        &BuildOptions::default(),
        false,
        &mut |_| {},
    )
    .unwrap();
    assert!(codes(&metadata, "blockingRoutingFeatures").is_empty());
    assert_eq!(strings(&metadata, "agencyTimezones"), ["America/New_York"]);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn feeds_in_different_zones_share_a_recorded_city_clock() {
    let directory = scratch("timezone-feeds");
    let phoenix = feed(&directory, "phoenix", &["US/Arizona"], 1);
    let denver = feed(&directory, "denver", &["America/Denver"], 3);
    let metadata = city(&directory, &[("phx", &phoenix), ("den", &denver)]);
    assert!(codes(&metadata, "blockingRoutingFeatures").is_empty());
    assert!(codes(&metadata, "routingLimitations").contains(&"multiple_agency_timezones".into()));
    // Denver holds more connections, so it is the clock and listed first.
    assert_eq!(
        metadata.get("timezone").and_then(Js::as_str),
        Some("America/Denver")
    );
    assert_eq!(
        strings(&metadata, "agencyTimezones"),
        ["America/Denver", "America/Phoenix"]
    );
    assert_eq!(
        source_zones(&metadata),
        [
            ("den".into(), Some("America/Denver".into())),
            ("phx".into(), Some("America/Phoenix".into()))
        ]
    );
    // Equal service ties to the first zone name, whatever the scopes.
    let busier = feed(&directory, "busier", &["America/Phoenix"], 3);
    let metadata = city(&directory, &[("a", &denver), ("b", &busier)]);
    assert_eq!(
        metadata.get("timezone").and_then(Js::as_str),
        Some("America/Denver")
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn one_feed_with_agencies_in_two_zones_stays_blocked() {
    let directory = scratch("timezone-blocked");
    let split = feed(
        &directory,
        "split",
        &["America/Denver", "America/Phoenix"],
        2,
    );
    let metadata = build_store(
        &split,
        &directory.join("split.sqlite"),
        &BuildOptions::default(),
        false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        codes(&metadata, "blockingRoutingFeatures"),
        ["multiple_agency_timezones"]
    );
    assert_eq!(metadata.get("timezone"), None);
    let other = feed(&directory, "other", &["America/Denver"], 1);
    let metadata = city(&directory, &[("split", &split), ("other", &other)]);
    assert_eq!(
        codes(&metadata, "blockingRoutingFeatures"),
        ["multiple_agency_timezones"]
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn merging_older_stores_resolves_links_they_blocked() {
    let directory = scratch("timezone-merge");
    let metro = feed(&directory, "metro", &["America/New_York"], 1);
    let connector = feed(&directory, "connector", &["America/New_York"], 1);
    let stores: Vec<StoreSource> = [("metro", &metro), ("connector", &connector)]
        .iter()
        .map(|(scope, zip)| {
            let store = directory.join(format!("{scope}.sqlite"));
            build_store(zip, &store, &BuildOptions::default(), false, &mut |_| {}).unwrap();
            StoreSource {
                scope: (*scope).into(),
                store_path: store,
            }
        })
        .collect();
    // An earlier writer kept the declared spellings and blocked them.
    let older = Connection::open(&stores[1].store_path).unwrap();
    older
        .execute_batch(
            "UPDATE metadata SET value='[\"America/New_York\",\"US/Eastern\"]' WHERE key='agencyTimezones';
             UPDATE metadata SET value='[{\"code\":\"multiple_agency_timezones\",\"count\":1}]' WHERE key='blockingRoutingFeatures';
             DELETE FROM metadata WHERE key='timezone';",
        )
        .unwrap();
    drop(older);
    let merged = directory.join("merged.sqlite");
    let metadata = merge_stores(&stores, &merged, false, false, &mut |_| {}).unwrap();
    assert!(codes(&metadata, "blockingRoutingFeatures").is_empty());
    assert_eq!(strings(&metadata, "agencyTimezones"), ["America/New_York"]);
    assert_eq!(
        metadata.get("timezone").and_then(Js::as_str),
        Some("America/New_York")
    );
    let _ = std::fs::remove_dir_all(&directory);
}
