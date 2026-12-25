use super::*;

fn ids(values: &[&str]) -> Arc<[String]> {
    values.iter().map(|s| s.to_string()).collect()
}
fn names(stops: &[&str], trips: usize) -> TimetableNames {
    let trip_ids: Vec<_> = (0..trips).map(|i| format!("T{i}")).collect();
    TimetableNames::new(
        ids(stops),
        trip_ids.into(),
        vec!["R".to_string(); trips].into(),
        vec!["0".to_string(); trips].into(),
        vec![String::new(); trips].into(),
    )
}

#[test]
fn scoped_trip_matches_preserve_source_order_between_dates() {
    let trips = ids(&["b\u{1f}T", "a\u{1f}T", "a\u{1f}X", "b\u{1f}T", "a\u{1f}T"]);
    let dates = ids(&["2026-04-01", "2026-04-01", "", "2026-04-02", "invalid"]);
    let index = TripIndex::new(&trips, &dates);
    let matches = |id| index.matches(&trips, id).collect::<Vec<_>>();
    assert_eq!(matches("T"), [1, 4, 0, 3]);
    assert_eq!(matches("b\u{1f}T"), [0, 3]);
    assert_eq!(index.instance_dates.len(), 2);
    assert_eq!(
        index.instance_dates["2026-04-02"],
        NaiveDate::from_ymd_opt(2026, 4, 2).unwrap()
    );
    assert!(!index.instance_dates.contains_key("invalid"));
    assert!(!index.instance_dates.contains_key(""));
}

// A four-call trip in whole minutes: stops A..D at sequences 10..40, with a
// five-minute dwell at B.
const ROWS: [(u32, f64, f64); 4] = [
    (0, 600., 600.),
    (1, 610., 615.),
    (2, 625., 625.),
    (3, 635., 635.),
];
fn calls(rows: &[(u32, f64, f64)], sequences: &[f64]) -> Vec<RealtimeCallInput> {
    rows.iter()
        .zip(sequences)
        .map(
            |(&(stop, arrival, departure), &sequence)| RealtimeCallInput {
                stop,
                arrival: arrival * 60.,
                departure: departure * 60.,
                sequence,
                can_board: true,
                can_alight: true,
            },
        )
        .collect()
}
// Predicted calls in a comparable form.
#[derive(Debug, PartialEq)]
struct Call {
    stop: u32,
    arrival: f64,
    departure: f64,
    sequence: f64,
}
type Resolved = std::result::Result<(Vec<Call>, usize), Rejection>;
fn resolved(result: std::result::Result<(Vec<RealtimeCallInput>, usize), Rejection>) -> Resolved {
    result.map(|(calls, omitted)| {
        let calls = calls
            .into_iter()
            .map(|c| Call {
                stop: c.stop,
                arrival: c.arrival,
                departure: c.departure,
                sequence: c.sequence,
            })
            .collect();
        (calls, omitted)
    })
}
const ABCD: [&str; 4] = ["A", "B", "C", "D"];
const SEQUENCES: [f64; 4] = [10., 20., 30., 40.];
fn resolve_with(
    rows: &[(u32, f64, f64)],
    sequences: &[f64],
    stops: &[&str],
    update: Value,
) -> Resolved {
    resolve_in(rows, sequences, stops, &[], update)
}
// As `resolve_with`, with each stop's parent station or `u32::MAX`.
fn resolve_in(
    rows: &[(u32, f64, f64)],
    sequences: &[f64],
    stops: &[&str],
    parents: &[u32],
    update: Value,
) -> Resolved {
    let stops: Vec<_> = stops.iter().map(|s| s.to_string()).collect();
    // Service seconds here equal epoch seconds, so expected values are explicit.
    let clock = |epoch: i64| Some(epoch as f64);
    resolved(predict(
        calls(rows, sequences),
        &stops,
        &Stations::new(parents, &stops),
        &update,
        &clock,
        &mut 0,
    ))
}
fn resolve(stop_time_updates: Value, delay: Option<Value>) -> Resolved {
    let mut update = json!({"stopTimeUpdates":stop_time_updates});
    if let Some(delay) = delay {
        update["delaySeconds"] = delay;
    }
    resolve_with(&ROWS, &SEQUENCES, &ABCD, update)
}
/// The realtime input of `snapshot` with no start date, stations or routes.
fn input_of(snapshot: &Value) -> Input<'_> {
    Input {
        snapshot,
        start_date: None,
        stations: &[],
        routes: &[],
    }
}
fn minutes(result: Resolved) -> Vec<[f64; 2]> {
    let (calls, _) = result.expect("ready");
    calls
        .iter()
        .map(|c| [c.arrival / 60., c.departure / 60.])
        .collect()
}
fn stops(result: &Resolved) -> Vec<u32> {
    result
        .as_ref()
        .expect("ready")
        .0
        .iter()
        .map(|c| c.stop)
        .collect()
}

#[test]
fn delays_propagate_through_dwell_until_new_predictions() {
    assert_eq!(
        minutes(resolve(json!([]), Some(json!(300)))),
        [[605., 605.], [615., 620.], [630., 630.], [640., 640.]]
    );
    for delay in [120., -60.] {
        let d = delay / 60.;
        assert_eq!(
            minutes(resolve(
                json!([{"stopSequence":20,"arrival":{"delay":delay as i64},"departure":{"delay":delay as i64}}]),
                None
            )),
            [
                [600., 600.],
                [610. + d, 615. + d],
                [625. + d, 625. + d],
                [635. + d, 635. + d]
            ]
        );
    }
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":20,"arrival":{"delay":120},"departure":{"delay":60}},{"stopSequence":40,"arrival":{"delay":0},"departure":{"delay":0}}]),
            Some(json!(300))
        )),
        [[605., 605.], [612., 616.], [626., 626.], [635., 635.]]
    );
    // Epoch times take precedence over conflicting delay fields.
    assert_eq!(
        minutes(resolve(
            json!([{"stopId":"B","arrival":{"time":612 * 60,"delay":900},"departure":{"time":616 * 60}}]),
            None
        )),
        [[600., 600.], [612., 616.], [626., 626.], [636., 636.]]
    );
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":20,"arrival":{"delay":120}}]),
            None
        )),
        [[600., 600.], [612., 617.], [627., 627.], [637., 637.]]
    );
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":20,"departure":{"delay":120}}]),
            None
        )),
        [[600., 600.], [610., 617.], [627., 627.], [637., 637.]]
    );
    assert_eq!(
        minutes(resolve_with(&ROWS, &SEQUENCES, &ABCD, json!({}))),
        [[600., 600.], [610., 615.], [625., 625.], [635., 635.]],
        "absent predictions keep the schedule"
    );
    // An early first departure needs no invented earlier arrival.
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":10,"departure":{"delay":-60}}]),
            None
        )),
        [[599., 599.], [609., 614.], [624., 624.], [634., 634.]]
    );
    assert_eq!(
        resolve(
            json!([{"stopSequence":10,"arrival":{"delay":0},"departure":{"delay":-60}}]),
            None
        ),
        Err(Invalid),
        "explicit contradictory predictions remain invalid"
    );
}

#[test]
fn no_data_and_skipped_calls() {
    for relationship in [json!("NO_DATA"), json!(2)] {
        assert_eq!(
            minutes(resolve(
                json!([{"stopSequence":20,"scheduleRelationship":relationship}]),
                Some(json!(300))
            )),
            [[605., 605.], [610., 615.], [625., 625.], [635., 635.]]
        );
    }
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":20,"arrival":{"delay":120},"departure":{"delay":120}},{"stopSequence":30,"scheduleRelationship":"NO_DATA"}]),
            None
        )),
        [[600., 600.], [612., 617.], [625., 625.], [635., 635.]]
    );
    let skipped = || {
        resolve(
            json!([{"stopSequence":20,"scheduleRelationship":"SKIPPED"}]),
            Some(json!(120)),
        )
    };
    assert_eq!(
        minutes(skipped()),
        [[602., 602.], [627., 627.], [637., 637.]]
    );
    assert_eq!(stops(&skipped()), [0, 2, 3]);
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":20,"scheduleRelationship":"SKIPPED"},{"stopSequence":30,"arrival":{"time":605 * 60},"departure":{"time":605 * 60}}]),
            None
        )),
        [[600., 600.], [605., 605.], [615., 615.]],
        "a skipped call must not inject its scheduled time between actual predictions"
    );
    assert_eq!(
        minutes(resolve(
            json!([{"stopSequence":20,"scheduleRelationship":"SKIPPED","departure":{"delay":120}}]),
            None
        )),
        [[600., 600.], [627., 627.], [637., 637.]],
        "a provided skipped-call delay still propagates"
    );
    assert_eq!(
        resolve(
            json!([{"stopSequence":20,"scheduleRelationship":"SKIPPED","departure":{"time":0.5}}]),
            None
        ),
        Err(Invalid)
    );
    let skip = |sequences: &[f64]| {
        Value::Array(
            sequences
                .iter()
                .map(|s| json!({"stopSequence":*s as u64,"scheduleRelationship":"SKIPPED"}))
                .collect(),
        )
    };
    assert_eq!(stops(&resolve(skip(&SEQUENCES), None)), [] as [u32; 0]);
    assert_eq!(stops(&resolve(skip(&SEQUENCES[1..]), None)), [0]);
}

#[test]
fn predictions_bind_to_exactly_one_actual_call() {
    // A stop sequence identifies one call on a loop; a stop alone cannot.
    let looped = [ROWS[0], ROWS[1], (0, 625., 625.), ROWS[3]];
    assert_eq!(
        minutes(resolve_with(
            &looped,
            &SEQUENCES,
            &ABCD,
            json!({"stopTimeUpdates":[{"stopSequence":30,"stopId":"A","arrival":{"delay":60},"departure":{"delay":60}}]})
        )),
        [[600., 600.], [610., 615.], [626., 626.], [636., 636.]]
    );
    assert_eq!(
        resolve_with(
            &looped,
            &SEQUENCES,
            &ABCD,
            json!({"stopTimeUpdates":[{"stopId":"A","departure":{"delay":60}}]})
        ),
        Err(Invalid)
    );
    for updates in [
        json!([{"stopSequence":20,"stopId":"C","departure":{"delay":60}}]),
        json!([{"stopSequence":20},{"stopSequence":20}]),
        json!([{"stopSequence":20,"arrival":{"delay":600},"departure":{"delay":0}}]),
        json!([{"stopSequence":999,"departure":{"delay":60}}]),
        json!([{"stopId":"unknown","departure":{"delay":60}}]),
        // Two forms of the same call must not silently override one another.
        json!([{"stopSequence":20},{"stopId":"B"}]),
    ] {
        assert_eq!(resolve(updates.clone(), None), Err(Invalid), "{updates}");
    }
    assert_eq!(
        resolve(
            json!([{"stopSequence":20,"scheduleRelationship":"UNSCHEDULED"}]),
            None
        ),
        Err(Unsupported)
    );
    // Scoped identifiers must match exactly; local ones match any feed.
    let scoped = [
        "feedA\u{1f}A",
        "feedA\u{1f}B",
        "feedA\u{1f}C",
        "feedA\u{1f}D",
    ];
    let scoped_update =
        |u: Value| resolve_with(&ROWS, &SEQUENCES, &scoped, json!({"stopTimeUpdates":[u]}));
    assert_eq!(
        scoped_update(json!({"stopSequence":20,"stopId":"feedB\u{1f}B","arrival":{"delay":60}})),
        Err(Invalid)
    );
    assert_eq!(
        scoped_update(json!({"stopId":"feedB\u{1f}B","arrival":{"delay":60}})),
        Err(Invalid)
    );
    assert!(scoped_update(json!({"stopId":"feedA\u{1f}B","arrival":{"delay":60}})).is_ok());
    assert!(scoped_update(json!({"stopId":"B","arrival":{"delay":60}})).is_ok());
}

#[test]
fn unnumbered_updates_match_numbered_calls_without_hiding_loops_or_reordering() {
    let mut rows: Vec<_> = (0..128)
        .map(|i| (i, 600. + i as f64, 600. + i as f64))
        .collect();
    let numbers: Vec<_> = (1..=128).map(f64::from).collect();
    let names: Vec<_> = (0..128).map(|i| format!("feed\u{1f}S{i}")).collect();
    let stops: Vec<_> = names.iter().map(String::as_str).collect();
    let updates: Vec<_> = (0..128).map(|i| json!({"stopId": if i%2==0 {format!("S{i}")} else {names[i].clone()}, "arrival":{"delay":120}})).collect();
    let numbered: Vec<_> = (1..=128)
        .map(|i| json!({"stopSequence":i, "arrival":{"delay":120}}))
        .collect();
    let apply = |rows: &[_], updates: &[Value]| {
        resolve_with(rows, &numbers, &stops, json!({"stopTimeUpdates":updates}))
    };
    let expected = apply(&rows, &numbered);
    assert!(expected.is_ok());
    assert_eq!(apply(&rows, &updates), expected);
    let mut reversed = updates.clone();
    reversed.swap(10, 11);
    assert_eq!(apply(&rows, &reversed), Err(Invalid));
    rows[120].0 = 0;
    assert_eq!(apply(&rows, &updates[..8]), Err(Invalid));
    assert!(apply(&rows, &numbered).is_ok());
    assert_eq!(
        resolve(json!([{"stopId":"C"},{"stopId":"B"}]), None),
        Err(Invalid)
    );
    assert_eq!(
        resolve(json!([{"stopId":"C"},{"stopSequence":20}]), None),
        Err(Invalid)
    );
}

#[test]
fn the_inferred_terminal_sequence_yields_to_a_reported_one() {
    // Connections record each boarding sequence, so the terminal's follows the last.
    let inferred = [10., 20., 30., 31.];
    let terminal = || json!({"stopSequence":40,"stopId":"D","arrival":{"delay":60}});
    let at =
        |updates: Value| resolve_with(&ROWS, &inferred, &ABCD, json!({"stopTimeUpdates":updates}));
    let restored = at(json!([terminal()]));
    assert_eq!(restored.as_ref().unwrap().0.last().unwrap().sequence, 40.);
    assert_eq!(
        minutes(restored),
        [[600., 600.], [610., 615.], [625., 625.], [636., 636.]]
    );
    for updates in [
        json!([{"stopSequence":20,"stopId":"D","arrival":{"delay":60}}]),
        json!([{"stopSequence":31,"stopId":"D"}, terminal()]),
        json!([terminal(), {"stopSequence":50,"stopId":"D"}]),
    ] {
        assert_eq!(at(updates.clone()), Err(Invalid), "{updates}");
    }
}

#[test]
fn malformed_records_and_native_bounds_reject_the_trip() {
    // Feed numbers are JSON numbers; numeric strings are not coerced.
    assert_eq!(
        resolve(
            json!([{"stopSequence":"20","departure":{"delay":"120"}}]),
            None
        ),
        Err(Invalid)
    );
    for sequence in [
        json!(20.5),
        json!(-1),
        json!(0x1_0000_0000_u64),
        json!("bad"),
        json!(true),
        json!(""),
    ] {
        assert_eq!(
            resolve(
                json!([{"stopSequence":sequence,"stopId":"B","departure":{"delay":60}}]),
                None
            ),
            Err(Invalid)
        );
    }
    for value in [
        json!(0.5),
        json!(f64::MAX),
        json!("bad"),
        json!(true),
        json!(""),
    ] {
        assert_eq!(resolve(json!([]), Some(value.clone())), Err(Invalid));
        assert_eq!(
            resolve(
                json!([{"stopSequence":20,"departure":{"delay":value}}]),
                None
            ),
            Err(Invalid)
        );
        // A malformed time must not silently fall back to the delay.
        assert_eq!(
            resolve(
                json!([{"stopSequence":20,"departure":{"time":value,"delay":0}}]),
                None
            ),
            Err(Invalid)
        );
    }
    assert_eq!(resolve(json!({}), None), Err(Invalid));
    // Times outside the packed native domain are rejected before compilation.
    assert_eq!(resolve(json!([]), Some(json!(1 << 20))), Err(Invalid));
    assert_eq!(
        resolve(
            json!([{"stopSequence":20,"departure":{"time":1 << 20}}]),
            None
        ),
        Err(Invalid)
    );
    assert_eq!(
        resolve(json!([{"stopSequence":20,"departure":{"time":-1}}]), None),
        Err(Invalid)
    );
    assert_eq!(
        resolve(json!([{"stopSequence":20,"departure":"bad"}]), None),
        Err(Invalid)
    );
    let stops: Vec<_> = ABCD.iter().map(|s| s.to_string()).collect();
    let update = json!({"stopTimeUpdates":[{"stopSequence":20,"departure":{"time":1}}]});
    for converted in [
        Some(f64::INFINITY),
        Some(123.5),
        Some(f64::from(1 << 20)),
        None,
    ] {
        let clock = move |_: i64| converted;
        assert_eq!(
            resolved(predict(
                calls(&ROWS, &SEQUENCES),
                &stops,
                &Stations::new(&[], &stops),
                &update,
                &clock,
                &mut 0
            )),
            Err(Invalid)
        );
    }
    // The schedule itself must be a valid call sequence.
    assert_eq!(
        resolve_with(&ROWS, &[10., 10., 30., 40.], &ABCD, json!({})),
        Err(Invalid)
    );
    let half_second = [ROWS[0], (1, 610. + 0.5 / 60., 615.), ROWS[2], ROWS[3]];
    assert_eq!(
        resolve_with(&half_second, &SEQUENCES, &ABCD, json!({})),
        Err(Invalid)
    );
    // Past the 500,000 prediction limit every further trip is rejected.
    let clock = |epoch: i64| Some(epoch as f64);
    let mut total = 499_999;
    let two = json!({"stopTimeUpdates":[{"stopSequence":10},{"stopSequence":20}]});
    assert_eq!(
        resolved(predict(
            calls(&ROWS, &SEQUENCES),
            &stops,
            &Stations::new(&[], &stops),
            &two,
            &clock,
            &mut total
        )),
        Err(Invalid)
    );
}

// An early first prediction can follow omitted scheduled calls. The vehicle
// has passed them, or will, at unknown times; they get no invented times.
const SERVICE_EPOCH: i64 = 1_789_444_800; // 2026-09-15T04:00:00Z
fn epoch_at(minutes: i64) -> i64 {
    SERVICE_EPOCH + minutes * 60
}
fn suffix(update: Value) -> Resolved {
    let clock = |epoch: i64| Some((epoch - SERVICE_EPOCH) as f64);
    let stops: Vec<_> = ABCD.iter().map(|s| s.to_string()).collect();
    resolved(predict(
        calls(&ROWS, &SEQUENCES),
        &stops,
        &Stations::new(&[], &stops),
        &update,
        &clock,
        &mut 0,
    ))
}
fn early() -> Value {
    json!({"timestamp":epoch_at(619),"stopTimeUpdates":[
        {"stopSequence":30,"arrival":{"time":epoch_at(605)},"departure":{"time":epoch_at(607)}},
        {"stopSequence":40,"arrival":{"time":epoch_at(620)},"departure":{"time":epoch_at(620)}}]})
}

#[test]
fn an_early_first_prediction_omits_the_unreported_prefix() {
    let trimmed = suffix(early());
    assert_eq!(trimmed.as_ref().unwrap().1, 2);
    assert_eq!(stops(&suffix(early())), [2, 3]);
    assert_eq!(minutes(trimmed), [[605., 607.], [620., 620.]]);
    let with = |change: Value| {
        let mut update = early();
        for (key, value) in change.as_object().unwrap() {
            update[key] = value.clone();
        }
        update
    };
    // Omission depends on the predictions, not on any clock: a vehicle that
    // will reach its first prediction before the prefix was scheduled has
    // left that prefix behind, even while the schedule still lies ahead.
    for change in [
        json!({"timestamp":Value::Null}),
        json!({"timestamp":epoch_at(590)}),
    ] {
        assert_eq!(suffix(with(change)), suffix(early()));
    }
    let delay_only = suffix(with(
        json!({"stopTimeUpdates":[{"stopSequence":30,"arrival":{"delay":-1200},"departure":{"delay":-1080}}]}),
    ));
    assert_eq!(delay_only.as_ref().unwrap().1, 2);
    assert_eq!(minutes(delay_only), [[605., 607.], [617., 617.]]);
    // A first prediction that does not precede the prefix omits nothing.
    let late = suffix(with(
        json!({"stopTimeUpdates":[{"stopSequence":30,"arrival":{"time":epoch_at(615)}}]}),
    ));
    assert_eq!(late.as_ref().unwrap().1, 0);
    assert_eq!(stops(&late), [0, 1, 2, 3]);
    for (update, reason) in [
        (
            with(json!({"delaySeconds":0})),
            "a trip delay describes the prefix",
        ),
        (
            with(
                json!({"stopTimeUpdates":[early()["stopTimeUpdates"][0], {"stopSequence":40,"arrival":{"time":epoch_at(604)},"departure":{"time":epoch_at(604)}}]}),
            ),
            "a second contradiction remains invalid",
        ),
        (
            with(
                json!({"stopTimeUpdates":[{"stopSequence":30,"arrival":{"time":epoch_at(607)},"departure":{"time":epoch_at(605)}}]}),
            ),
            "contradictory arrival and departure stay invalid after trimming",
        ),
    ] {
        assert_eq!(suffix(update), Err(Invalid), "{reason}");
    }
    // Never discard an earlier explicit stop update to repair a conflict.
    // After a NO_DATA or skipped call, only the calls left out since then are.
    let after = |previous: Value| {
        let mut updates = vec![previous];
        updates.extend(
            early()["stopTimeUpdates"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
        suffix(with(json!({"stopTimeUpdates":updates})))
    };
    assert_eq!(
        after(
            json!({"stopSequence":20,"arrival":{"time":epoch_at(610)},"departure":{"time":epoch_at(615)}})
        ),
        Err(Invalid)
    );
    let no_data = after(json!({"stopSequence":10,"scheduleRelationship":"NO_DATA"}));
    assert_eq!(no_data.as_ref().unwrap().1, 0);
    assert_eq!(stops(&no_data), [0, 2, 3]);
    assert_eq!(minutes(no_data), [[600., 600.], [605., 607.], [620., 620.]]);
    let skipped = after(json!({"stopSequence":10,"scheduleRelationship":"SKIPPED"}));
    assert_eq!(skipped.as_ref().unwrap().1, 0);
    assert_eq!(minutes(skipped), [[605., 607.], [620., 620.]]);
    let departure_only = suffix(with(
        json!({"stopTimeUpdates":[{"stopSequence":30,"departure":{"time":epoch_at(607)}}]}),
    ));
    assert_eq!(departure_only.as_ref().unwrap().1, 2);
    assert_eq!(minutes(departure_only), [[607., 607.], [617., 617.]]);
}

#[test]
fn an_observed_departure_bounds_an_inferred_arrival() {
    // A vehicle ten minutes late at A recovers its dwell at B: the arrival
    // propagated from A cannot follow the departure the feed reports at B.
    let recovered = resolve(
        json!([{"stopSequence":10,"departure":{"delay":600}},{"stopSequence":20,"departure":{"delay":0}}]),
        None,
    );
    assert_eq!(
        minutes(recovered),
        [[600., 610.], [615., 615.], [625., 625.], [635., 635.]]
    );
    // An arrival the feed reports is never moved.
    assert_eq!(
        resolve(
            json!([{"stopSequence":20,"arrival":{"delay":600},"departure":{"delay":0}}]),
            None
        ),
        Err(Invalid)
    );
    // Nor does the bound repair a departure before the previous call's.
    assert_eq!(
        resolve(
            json!([{"stopSequence":10,"departure":{"delay":600}},{"stopSequence":20,"departure":{"delay":-1200}}]),
            None
        ),
        Err(Invalid)
    );
}

#[test]
fn a_prediction_that_overtakes_left_out_calls_omits_them() {
    // Ten minutes late at A, the vehicle reaches C before the time the delay
    // gives B, a call the feed leaves out: B's time is unknown.
    let late = json!({"stopSequence":10,"departure":{"delay":600}});
    let overtaken = resolve(
        json!([late, {"stopSequence":30,"arrival":{"delay":-180}}]),
        None,
    );
    assert_eq!(overtaken.as_ref().unwrap().1, 0);
    assert_eq!(stops(&overtaken), [0, 2, 3]);
    assert_eq!(
        minutes(overtaken),
        [[600., 610.], [622., 622.], [632., 632.]]
    );
    // A prediction after B's carried time keeps B.
    assert_eq!(
        stops(&resolve(
            json!([late, {"stopSequence":30,"arrival":{"delay":60}}]),
            None
        )),
        [0, 1, 2, 3]
    );
    // A call with its own prediction is never removed.
    assert_eq!(
        resolve(
            json!([late, {"stopSequence":20,"arrival":{"delay":600}}, {"stopSequence":30,"arrival":{"delay":-180}}]),
            None
        ),
        Err(Invalid)
    );
}

#[test]
fn a_reported_platform_names_the_call_of_its_station() {
    // Stops A..D, station "place-c" of C, and its platforms "C-01" and
    // "C-02". "X-01" is another station's platform.
    const STOPS: [&str; 8] = ["A", "B", "C", "D", "place-c", "C-01", "C-02", "X-01"];
    const NONE: u32 = u32::MAX;
    const PARENTS: [u32; 8] = [NONE, NONE, 4, NONE, NONE, 4, 4, NONE];
    let at = |sequence: u32, stop: &str| {
        resolve_in(
            &ROWS,
            &SEQUENCES,
            &STOPS,
            &PARENTS,
            json!({"stopTimeUpdates":[{"stopSequence":sequence,"stopId":stop,"arrival":{"delay":60}}]}),
        )
    };
    for stop in ["C", "C-01", "C-02", "place-c"] {
        assert_eq!(
            minutes(at(30, stop)),
            [[600., 600.], [610., 615.], [626., 626.], [636., 636.]],
            "{stop}"
        );
    }
    for (sequence, stop) in [(30, "X-01"), (20, "C-01"), (30, "D"), (30, "E")] {
        assert_eq!(at(sequence, stop), Err(Invalid), "{sequence} {stop}");
    }
    // The terminal's inferred sequence also yields to another platform.
    assert_eq!(
        resolve_in(
            &[ROWS[0], ROWS[1], (2, 625., 625.)],
            &[10., 20., 21.],
            &STOPS,
            &PARENTS,
            json!({"stopTimeUpdates":[{"stopSequence":30,"stopId":"C-02","arrival":{"delay":60}}]}),
        )
        .unwrap()
        .0
        .last()
        .map(|c| (c.stop, c.sequence, c.arrival)),
        Some((2, 30., 626. * 60.))
    );
    // Without station data a disagreeing platform stays unmatched.
    assert_eq!(
        resolve_with(
            &ROWS,
            &SEQUENCES,
            &STOPS,
            json!({"stopTimeUpdates":[{"stopSequence":30,"stopId":"C-01"}]})
        ),
        Err(Invalid)
    );
}

#[test]
fn a_sequence_the_trip_lacks_binds_its_one_stop() {
    // A feed numbers a trip's first call from 1 while the schedule starts
    // at 440, then reports the schedule's own sequences.
    let sequences = [440., 450., 460., 470.];
    let update = json!({"stopTimeUpdates":[
        {"stopSequence":1,"stopId":"A","departure":{"delay":120}},
        {"stopSequence":450,"stopId":"B","arrival":{"delay":120}}]});
    assert_eq!(
        minutes(resolve_with(&ROWS, &sequences, &ABCD, update)),
        [[600., 602.], [612., 617.], [627., 627.], [637., 637.]]
    );
    // A stop that occurs twice, or not at all, names no call.
    let looped = [ROWS[0], ROWS[1], ROWS[2], (0, 635., 635.)];
    for (rows, stop) in [(&looped, "A"), (&ROWS, "E")] {
        assert_eq!(
            resolve_with(
                rows,
                &sequences,
                &ABCD,
                json!({"stopTimeUpdates":[{"stopSequence":1,"stopId":stop}]})
            ),
            Err(Invalid),
            "{stop}"
        );
    }
    // A call bound this way must still follow the feed's order.
    assert_eq!(
        resolve_with(
            &ROWS,
            &SEQUENCES,
            &ABCD,
            json!({"stopTimeUpdates":[{"stopSequence":1,"stopId":"C"},{"stopSequence":20,"stopId":"B"}]})
        ),
        Err(Invalid)
    );
}

#[test]
fn retained_boston_predictions_keep_their_past_uncertainty() {
    // Minimal excerpts from a retained Boston snapshot: Route 70 trip 78477452
    // and Green-D trip 77744710. A past prediction can still carry
    // uncertainty; keeping it does not make that prediction an observation.
    for (timestamp, uncertainty, rows, predictions) in [
        (
            1_789_518_962_i64,
            Value::Null,
            [
                (41., "883321", 74160.),
                (42., "88334", 74280.),
                (43., "88335", 74280.),
            ],
            [
                (42, "88334", 1_789_518_750_i64, 1_789_518_750_i64),
                (43, "88335", 1_789_518_759, 1_789_518_759),
            ],
        ),
        (
            1_789_518_954,
            json!(60),
            [
                (480., "70179", 74040.),
                (490., "70177", 74220.),
                (500., "70175", 74400.),
            ],
            [
                (490, "70177", 1_789_518_803, 1_789_518_842),
                (500, "70175", 1_789_518_989, 1_789_519_033),
            ],
        ),
    ] {
        let stop_ids: Vec<_> = rows.iter().map(|r| r.1.to_string()).collect();
        let calls: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, &(sequence, _, time))| RealtimeCallInput {
                stop: i as u32,
                arrival: time,
                departure: time,
                sequence,
                can_board: true,
                can_alight: true,
            })
            .collect();
        let update = json!({"timestamp":timestamp,"sourceFeedTimestamp":1_789_518_986,
            "stopTimeUpdates":predictions.iter().map(|&(sequence, stop, arrival, departure)| json!({
                "stopSequence":sequence,"stopId":stop,
                "arrival":{"time":arrival,"uncertainty":uncertainty},"departure":{"time":departure,"uncertainty":uncertainty}})).collect::<Vec<_>>()});
        let clock = |epoch: i64| Some((epoch - SERVICE_EPOCH) as f64);
        let stations = Stations::new(&[], &stop_ids);
        let (calls, omitted) =
            predict(calls, &stop_ids, &stations, &update, &clock, &mut 0).unwrap();
        assert_eq!(omitted, 1);
        assert_eq!(
            calls
                .iter()
                .map(|c| [c.arrival, c.departure])
                .collect::<Vec<_>>(),
            predictions
                .iter()
                .map(|&(_, _, a, d)| [(a - SERVICE_EPOCH) as f64, (d - SERVICE_EPOCH) as f64])
                .collect::<Vec<_>>()
        );
    }
}

// Segment columns of a test schedule; every call may board and alight.
struct Columns {
    departure: Vec<u32>,
    arrival: Vec<u32>,
    from: Vec<u32>,
    to: Vec<u32>,
    sequence: Vec<u32>,
    run: Vec<u32>,
    trip_start: Vec<u32>,
    open: Vec<u8>,
    breaks: Vec<u8>,
}
impl Columns {
    fn new(columns: [Vec<u32>; 7]) -> Self {
        let [departure, arrival, from, to, sequence, run, trip_start] = columns;
        let segments = departure.len();
        Self {
            departure,
            arrival,
            from,
            to,
            sequence,
            run,
            trip_start,
            open: vec![1; segments],
            breaks: vec![0; segments],
        }
    }
    fn schedule<'a>(&'a self, names: &'a TimetableNames) -> Schedule<'a> {
        Schedule {
            stop_count: names.stop_ids.len() as u32,
            departure_seconds: &self.departure,
            arrival_seconds: &self.arrival,
            from_stop: &self.from,
            to_stop: &self.to,
            sequence: &self.sequence,
            segment_run: &self.run,
            continuity_break: &self.breaks,
            can_board: &self.open,
            can_alight: &self.open,
            trip_start: &self.trip_start,
            names,
        }
    }
}

#[test]
fn omitted_calls_remove_prefix_boarding() {
    let names = names(&["A", "B", "C", "D", "E"], 1);
    let columns = Columns::new([
        vec![34800, 35400, 36000, 36600],
        vec![35400, 36000, 36600, 37200],
        vec![0, 1, 2, 3],
        vec![1, 2, 3, 4],
        vec![1, 2, 3, 4],
        vec![0; 4],
        vec![0, 4],
    ]);
    let schedule = columns.schedule(&names);
    let midnight = NaiveDate::from_ymd_opt(2026, 9, 15)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let feed = midnight + 36000;
    let updates: Vec<_> = [(3, 589), (4, 602), (5, 610)].iter().map(|(seq, minute)| json!({"stopSequence":seq,"arrival":{"time":midnight+minute*60},"departure":{"time":midnight+minute*60}})).collect();
    let snapshot =
        json!({"feedTimestamp":feed,"tripUpdates":[{"tripId":"T0","stopTimeUpdates":updates}]});
    let input = input_of(&snapshot);
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: Some(chrono_tz::UTC),
    };
    // The prefix is omitted before and after its scheduled departures pass.
    let before = apply(&schedule, &input, clock, (feed - 1) as f64).unwrap();
    let after = apply(&schedule, &input, clock, (feed + 1) as f64).unwrap();
    assert_eq!(before.outcomes, after.outcomes);
    assert_eq!(
        after.outcomes,
        [Outcome::Applied {
            trip: 0,
            omitted: 2
        }]
    );
    assert_eq!(Counts::of(&after.outcomes).omitted_past_prefix_stops, 2);
    assert_eq!(after.view.from_stop.as_ref(), &[2, 3]);
    assert_eq!(after.view.departure_seconds.as_ref(), &[35340, 36120]);
    assert_eq!(after.view.arrival_seconds.as_ref(), &[36120, 36600]);
    assert!(
        after.view.departure_offset.is_empty(),
        "callers index the final view"
    );
    // Views never edit the resident schedule they were derived from.
    assert_eq!(columns.from, [0, 1, 2, 3]);
    assert_eq!(columns.departure, [34800, 35400, 36000, 36600]);
    assert_eq!(
        validity(&snapshot, (feed - 1) as f64),
        validity(&snapshot, (feed + 30) as f64)
    );
}

#[test]
fn outcomes_classify_every_update_in_feed_order() {
    let names = names(&["A", "B", "C"], 3);
    // Trips 0 and 1 run A-B-C; trip 2 runs A-C.
    let columns = Columns::new([
        vec![100, 160, 110, 170, 120],
        vec![150, 200, 160, 210, 220],
        vec![0, 1, 0, 1, 0],
        vec![1, 2, 1, 2, 2],
        vec![1, 2, 1, 2, 1],
        vec![0, 0, 1, 1, 2],
        vec![0, 2, 4, 5],
    ]);
    let schedule = columns.schedule(&names);
    let feed = SERVICE_EPOCH;
    let now = feed as f64;
    let snapshot = json!({"feedTimestamp":feed,"tripUpdates":[
        {"tripId":"T0","delaySeconds":60},
        {"tripId":"T1","scheduleRelationship":"CANCELED"},
        {"tripId":"T2","scheduleRelationship":"ADDED"},
        {"tripId":"T2","routeId":"other","sourceFeedTimestamp":feed - 600},
        {"tripId":"missing"},
        {"tripId":"T0","startDate":"20260916"},
        {"tripId":"T2","directionId":1},
    ]});
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: None,
    };
    let input = input_of(&snapshot);
    let overlay = apply(&schedule, &input, clock, now).unwrap();
    assert_eq!(
        overlay.outcomes,
        [
            Outcome::Applied {
                trip: 0,
                omitted: 0
            },
            Outcome::Canceled { trip: 1 },
            // Two fresh updates name T2.
            Outcome::Duplicate,
            Outcome::Stale,
            Outcome::Unmatched,
            Outcome::DateMismatch,
            Outcome::Duplicate,
        ]
    );
    let counts = Counts::of(&overlay.outcomes);
    assert_eq!(
        (
            counts.feed_updates,
            counts.applied,
            counts.canceled,
            counts.duplicate
        ),
        (7, 1, 1, 2)
    );
    assert_eq!(
        overlay.view.trip_start.as_ref(),
        &[0, 2, 2, 3],
        "cancellation keeps trip indices"
    );
    assert_eq!(overlay.view.departure_seconds.as_ref(), &[160, 220, 120]);
    assert_eq!(overlay.view.realtime_trip_indices.as_ref(), &[0]);
    let unique = json!({"feedTimestamp":feed,"tripUpdates":[{"tripId":"T2","scheduleRelationship":"ADDED"},{"tripId":"T1","directionId":1}]});
    let input = input_of(&unique);
    assert_eq!(
        apply(&schedule, &input, clock, now).unwrap().outcomes,
        [Outcome::Unsupported, Outcome::Invalid]
    );
}

#[test]
fn retained_clocks_revalidate_like_the_snapshot() {
    let snapshot = json!({"feedTimestamp":1000,"tripUpdates":[
        {"tripId":"a","timestamp":990,"stopTimeUpdates":[{"stopSequence":1}]},
        {"tripId":"b","sourceFeedTimestamp":1100},
    ],"alerts":[{"id":"x","sourceFeedTimestamp":900},{"id":"y"}]});
    let retained = clocks(&snapshot);
    assert!(retained["tripUpdates"][0].get("stopTimeUpdates").is_none());
    for now in [900., 995., 1000., 1050., 1100., 1200., 1400.] {
        assert_eq!(validity(&retained, now), validity(&snapshot, now), "{now}");
    }
}

#[test]
fn replacement_uses_new_sequence_and_requires_complete_absolute_clocks() {
    let names = vec!["A".into(), "B".into(), "C".into()];
    let update = json!({"stopTimeUpdates":[
      {"stopId":"C","stopSequence":2,"arrival":{"time":100},"departure":{"time":100}},
      {"stopId":"B","stopSequence":5,"arrival":{"time":200},"departure":{"time":210}},
      {"stopId":"A","stopSequence":8,"arrival":{"time":300},"departure":{"time":300}}
    ]});
    fn replace(
        stop_ids: &[String],
        update: &Value,
        scope: Option<&str>,
    ) -> std::result::Result<(Vec<RealtimeCallInput>, usize), Rejection> {
        replacement_calls(
            &Stations::new(&[], stop_ids),
            update,
            &|n| Some(n as f64),
            &mut 0,
            scope,
        )
    }
    let (calls, _) = replace(&names, &update, None).unwrap();
    assert_eq!(
        calls.iter().map(|c| c.stop).collect::<Vec<_>>(),
        vec![2, 1, 0]
    );
    assert_eq!(calls[1].departure, 210.);
    for field in ["stopId", "stopSequence", "arrival", "departure"] {
        let mut broken = update.clone();
        broken["stopTimeUpdates"][1]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(replace(&names, &broken, None).is_err());
    }
    let mut restricted = update.clone();
    restricted["stopTimeUpdates"][1]["stopTimeProperties"] =
        json!({"pickupType":1,"dropOffType":2});
    let (restricted, _) = replace(&names, &restricted, None).unwrap();
    assert!(!restricted[1].can_board && !restricted[1].can_alight);
    let mut flag_stop = update.clone();
    flag_stop["stopTimeUpdates"][1]["stopTimeProperties"] = json!({"pickupType":3,"dropOffType":3});
    let (flag_stop, _) = replace(&names, &flag_stop, None).unwrap();
    assert!(flag_stop[1].can_board && flag_stop[1].can_alight);
    let mut backwards = update.clone();
    backwards["stopTimeUpdates"][1]["arrival"]["time"] = json!(99);
    assert!(replace(&names, &backwards, None).is_err());
    let ambiguous = vec![
        "feed1\u{1f}A".into(),
        "feed2\u{1f}A".into(),
        "B".into(),
        "C".into(),
    ];
    assert!(replace(&ambiguous, &update, None).is_err());
    let scoped = vec![
        "feed1\u{1f}A".into(),
        "feed2\u{1f}A".into(),
        "feed1\u{1f}B".into(),
        "feed1\u{1f}C".into(),
    ];
    let (calls, _) = replace(&scoped, &update, Some("feed1")).unwrap();
    assert_eq!(
        calls.iter().map(|c| c.stop).collect::<Vec<_>>(),
        vec![3, 2, 0]
    );
    assert!(replace(&scoped, &update, Some("feed2")).is_err());
}

#[test]
fn replacement_overlay_does_not_retain_the_original_stop_sequence() {
    let names = names(&["A", "B", "C"], 1);
    let columns = Columns::new([
        vec![100, 200],
        vec![200, 300],
        vec![0, 1],
        vec![1, 2],
        vec![1, 2],
        vec![0, 0],
        vec![0, 2],
    ]);
    let date = NaiveDate::from_ymd_opt(2026, 9, 15).unwrap();
    let epoch = date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
    for relationship in [json!("REPLACEMENT"), json!(5)] {
        let snapshot = json!({"feedTimestamp":epoch,"tripUpdates":[{
            "tripId":"T0","scheduleRelationship":relationship,"stopTimeUpdates":[
                {"stopId":"C","stopSequence":1,"arrival":{"time":epoch+120},"departure":{"time":epoch+120}},
                {"stopId":"A","stopSequence":2,"arrival":{"time":epoch+240},"departure":{"time":epoch+240}}
            ]
        }]});
        let overlay = apply(
            &columns.schedule(&names),
            &input_of(&snapshot),
            Clock {
                date,
                zone: Some(chrono_tz::UTC),
            },
            epoch as f64,
        )
        .unwrap();
        assert_eq!(
            overlay.outcomes,
            vec![Outcome::Applied {
                trip: 0,
                omitted: 0
            }]
        );
        assert_eq!(overlay.view.from_stop.as_ref(), &[2]);
        assert_eq!(overlay.view.to_stop.as_ref(), &[0]);
        assert_eq!(overlay.view.departure_seconds.as_ref(), &[120]);
        assert_eq!(overlay.view.arrival_seconds.as_ref(), &[240]);
    }
}

#[test]
fn vehicle_prediction_does_not_retime_an_entire_headway_template() {
    let names = names(&["A", "B"], 1);
    let columns = Columns::new([
        vec![100],
        vec![200],
        vec![0],
        vec![1],
        vec![1],
        vec![0],
        vec![0, 1],
    ]);
    let schedule = columns.schedule(&names);
    let feed = SERVICE_EPOCH;
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: None,
    };
    for update in [
        json!({"tripId":"T0","delaySeconds":60}),
        json!({"tripId":"T0","scheduleRelationship":"CANCELED"}),
    ] {
        let snapshot = json!({"feedTimestamp":feed,"tripUpdates":[update]});
        let input = input_of(&snapshot);
        let overlay =
            apply_with_headways(&schedule, &input, clock, feed as f64, &["T0".into()]).unwrap();
        assert_eq!(overlay.outcomes, vec![Outcome::Unsupported]);
        assert_eq!(overlay.view.departure_seconds.to_vec(), vec![100]);
        assert_eq!(overlay.view.arrival_seconds.to_vec(), vec![200]);
    }
}

#[cfg(feature = "standalone")]
#[test]
fn routing_identity_ignores_display_data_but_tracks_routing_inputs() {
    let snapshot = json!({"tripUpdates":[],"alerts":[],"feedTimestamp":1000,
        "incrementality":"FULL_DATASET","timezone":"America/New_York","failedFeeds":0});
    let identity = |s: &Value| serde_json::to_vec(&super::routing_identity(s)).unwrap();
    let expected = identity(&snapshot);
    let mut display = snapshot.clone();
    display["fetchedAt"] = json!("2026-11-06T00:00:00Z");
    display["vehicles"] = json!([{"id":"bus","latitude":42.3}]);
    display["freshness"] = json!({"ageSeconds":10});
    display["feeds"] = json!([{"fetchedAt":"2026-11-06T00:00:00Z"}]);
    assert_eq!(expected, identity(&display));
    for (field, value) in [
        ("tripUpdates", json!([{"tripId":"t","timestamp":1001}])),
        ("alerts", json!([{"effect":"NO_SERVICE"}])),
        ("feedTimestamp", json!(1001)),
        ("incrementality", json!("DIFFERENTIAL")),
        ("timezone", json!("UTC")),
        ("failedFeeds", json!(1)),
    ] {
        let mut changed = snapshot.clone();
        changed[field] = value;
        assert_ne!(expected, identity(&changed), "{field}");
    }
    for invalid in [Value::Null, json!([]), json!(42), json!("invalid")] {
        assert_ne!(expected, identity(&invalid));
    }
}

#[cfg(feature = "standalone")]
#[test]
fn routing_identity_keeps_absent_and_invalid_null_fields_distinct() {
    let snapshot = json!({"tripUpdates":[]});
    let expected = serde_json::to_vec(&super::routing_identity(&snapshot)).unwrap();
    for field in ["alerts", "incrementality"] {
        let mut invalid = snapshot.clone();
        invalid[field] = Value::Null;
        assert_ne!(
            expected,
            serde_json::to_vec(&super::routing_identity(&invalid)).unwrap()
        );
    }
}

#[test]
fn a_supplied_direction_is_ignored_when_the_timetable_has_none() {
    let mut names = names(&["A", "B", "C"], 1);
    names.direction_ids = vec![String::new()].into();
    let columns = Columns::new([
        vec![100, 160],
        vec![150, 200],
        vec![0, 1],
        vec![1, 2],
        vec![1, 2],
        vec![0, 0],
        vec![0, 2],
    ]);
    let schedule = columns.schedule(&names);
    let feed = SERVICE_EPOCH;
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: None,
    };
    let snapshot = json!({"feedTimestamp":feed,"tripUpdates":[
        {"tripId":"T0","directionId":1,"delaySeconds":60}]});
    let input = input_of(&snapshot);
    assert_eq!(
        apply(&schedule, &input, clock, feed as f64)
            .unwrap()
            .outcomes,
        [Outcome::Applied {
            trip: 0,
            omitted: 0
        }]
    );
}

#[test]
fn inert_snapshots_have_no_fresh_update_and_no_alerts() {
    let feed = 1_000_000_i64;
    let now = feed as f64;
    assert_eq!(inert(&json!({"tripUpdates":[]}), now), Some(0));
    let stale = json!({"feedTimestamp":feed - 600,"tripUpdates":[{"tripId":"a"},{"tripId":"b"}]});
    assert_eq!(inert(&stale, now), Some(2));
    let one_fresh = json!({"feedTimestamp":feed - 600,"tripUpdates":[
        {"tripId":"a"},{"tripId":"b","sourceFeedTimestamp":feed}]});
    assert_eq!(inert(&one_fresh, now), None);
    let alerts = json!({"feedTimestamp":feed,"tripUpdates":[],"alerts":[{"id":"x"}]});
    assert_eq!(inert(&alerts, now), None);
    let no_alerts = json!({"feedTimestamp":feed,"tripUpdates":[],"alerts":[]});
    assert_eq!(inert(&no_alerts, now), Some(0));
    assert_eq!(inert_diagnostics(2, &stale)["status"], "stale_fallback");
    assert_eq!(inert_diagnostics(0, &no_alerts)["status"], "no_matches");
}

#[test]
fn validity_holds_until_its_next_change() {
    let snapshot = json!({"feedTimestamp":1000,"tripUpdates":[
        {"tripId":"a","timestamp":990},
        {"tripId":"b","sourceFeedTimestamp":1100},
        {"tripId":"c","timestamp":1300},
    ],"alerts":[{"id":"x","sourceFeedTimestamp":900}]});
    let mut now = 800.;
    let mut changes = 0;
    while let Some(next) = next_validity_change(&snapshot, now) {
        assert!(next > now);
        let held = validity(&snapshot, now);
        let mut t = now;
        while t < next {
            assert_eq!(validity(&snapshot, t), held, "{t} before {next}");
            t += 0.25;
        }
        now = next;
        changes += 1;
    }
    // Every record is stale for good after its last change.
    assert_eq!(validity(&snapshot, now), validity(&snapshot, now + 10_000.));
    assert!(changes > 3);
}

#[test]
fn added_trips_follow_the_schedule_with_names_of_their_own() {
    let names = names(&["A", "B", "C"], 1);
    let columns = Columns::new([
        vec![36000, 36600],
        vec![36300, 36900],
        vec![0, 1],
        vec![1, 2],
        vec![1, 2],
        vec![0, 0],
        vec![0, 2],
    ]);
    let schedule = columns.schedule(&names);
    let date = NaiveDate::from_ymd_opt(2026, 9, 15).unwrap();
    let midnight = date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
    let feed = midnight + 36000;
    let at = |minute: i64| json!({"time": midnight + minute * 60});
    // A feed's first call often reports only its departure, its last only
    // its arrival; a NEW trip without sequences is numbered in feed order.
    let x1 = json!({"tripId":"X1","scheduleRelationship":"ADDED","routeId":"R","directionId":1,
        "startDate":"20260915","stopTimeUpdates":[
        {"stopId":"A","stopSequence":1,"departure":at(610)},
        {"stopId":"B","stopSequence":10,"arrival":at(615),"departure":at(616)},
        {"stopId":"C","stopSequence":20,"arrival":at(621)}]});
    let x2 = json!({"trip":{"tripId":"X2","scheduleRelationship":"NEW"},"routeId":"S","stopTimeUpdates":[
        {"stopId":"C","departure":at(620)},
        {"stopId":"B","scheduleRelationship":"SKIPPED"},
        {"stopId":"A","arrival":at(630),"stopTimeProperties":{"dropOffType":1}}]});
    let added = |id: &str, route: &str, stops: [&str; 2]| {
        json!({"tripId":id,"scheduleRelationship":"ADDED","routeId":route,"stopTimeUpdates":[
            {"stopId":stops[0],"departure":at(640)},{"stopId":stops[1],"arrival":at(650)}]})
    };
    let snapshot = json!({"feedTimestamp":feed,"tripUpdates":[
        x1,
        x2,
        // A scheduled trip's identity cannot be added again.
        added("T0", "R", ["A", "C"]),
        added("X3", "elsewhere", ["A", "C"]),
        added("X4", "R", ["A", "Z"]),
        added("X5", "R", ["A", "C"]),
        added("X5", "R", ["B", "C"]),
        // A trip at its last stop has nothing to ride; one without calls is
        // not described at all.
        json!({"tripId":"X6","scheduleRelationship":"ADDED","routeId":"R",
            "stopTimeUpdates":[{"stopId":"C","arrival":at(640)}]}),
        json!({"tripId":"X7","scheduleRelationship":"ADDED","routeId":"R",
            "stopTimeUpdates":[{"stopId":"A","scheduleRelationship":"SKIPPED"}]}),
    ]});
    let input = Input {
        routes: &["R", "S"],
        ..input_of(&snapshot)
    };
    let clock = Clock {
        date,
        zone: Some(chrono_tz::UTC),
    };
    let changes = resolve_updates(&schedule, &input, clock, feed as f64, &[]).unwrap();
    assert_eq!(
        changes.outcomes,
        [
            Outcome::Added { trip: 1 },
            Outcome::Added { trip: 2 },
            Outcome::Unsupported,
            Outcome::Invalid,
            Outcome::Invalid,
            Outcome::Duplicate,
            Outcome::Duplicate,
            Outcome::Added { trip: 3 },
            Outcome::Invalid,
        ]
    );
    assert_eq!(Counts::of(&changes.outcomes).added, 3);
    let view = changes.compile(&schedule).unwrap();
    assert_eq!(view.trip_start.as_ref(), &[0, 2, 4, 5, 5]);
    assert_eq!(view.realtime_trip_indices.as_ref(), &[1, 2, 3]);
    assert_eq!(&view.from_stop.as_ref()[2..], &[0, 1, 2]);
    assert_eq!(
        &view.departure_seconds.as_ref()[2..],
        &[36600, 36960, 37200]
    );
    assert_eq!(&view.arrival_seconds.as_ref()[2..], &[36900, 37260, 37800]);
    assert_eq!(&view.sequence.as_ref()[2..], &[1, 10, 1]);
    assert_eq!(&view.can_alight.as_ref()[2..], &[1, 1, 0]);
    let named = changes.names(&names);
    let column = |c: &Arc<[String]>| c.to_vec();
    assert_eq!(column(&named.trip_ids), ["T0", "X1", "X2", "X6"]);
    assert_eq!(column(&named.route_ids), ["R", "R", "S", "R"]);
    assert_eq!(column(&named.direction_ids), ["0", "1", "", ""]);
    assert_eq!(
        column(&named.trip_service_dates),
        ["", "2026-09-15", "2026-09-15", "2026-09-15"]
    );
    // The scheduled tables are untouched.
    assert_eq!(names.trip_ids.len(), 1);
}

#[test]
fn added_trips_need_one_route_of_their_feed() {
    let names = names(&["a\u{1f}A", "a\u{1f}B", "b\u{1f}A"], 1);
    let columns = Columns::new([
        vec![36000],
        vec![36300],
        vec![0],
        vec![1],
        vec![1],
        vec![0],
        vec![0, 1],
    ]);
    let schedule = columns.schedule(&names);
    let date = NaiveDate::from_ymd_opt(2026, 9, 15).unwrap();
    let midnight = date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
    let feed = midnight + 36000;
    let trip = |scope: Option<&str>, route: &str| {
        let mut update = json!({"tripId":"X","scheduleRelationship":1,"routeId":route,"stopTimeUpdates":[
            {"stopId":"A","departure":{"time":midnight + 36600}},
            {"stopId":"B","arrival":{"time":midnight + 36900}}]});
        if let Some(scope) = scope {
            update["sourceScope"] = json!(scope);
        }
        update
    };
    let routes = ["a\u{1f}R", "b\u{1f}R"];
    let outcome = |update: Value| {
        let snapshot = json!({"feedTimestamp":feed,"tripUpdates":[update]});
        let input = Input {
            routes: &routes,
            ..input_of(&snapshot)
        };
        let clock = Clock {
            date,
            zone: Some(chrono_tz::UTC),
        };
        let changes = resolve_updates(&schedule, &input, clock, feed as f64, &[]).unwrap();
        let names = changes.names(&names);
        (
            changes.outcomes[0],
            names.trip_ids.get(1).cloned(),
            names.route_ids.get(1).cloned(),
        )
    };
    // Unscoped, the route is ambiguous between the two feeds.
    assert_eq!(outcome(trip(None, "R")).0, Outcome::Invalid);
    assert_eq!(
        outcome(trip(Some("a"), "R")),
        (
            Outcome::Added { trip: 1 },
            Some("a\u{1f}X".into()),
            Some("a\u{1f}R".into())
        )
    );
    // A scoped route selects its feed; feed b has no stop B.
    assert_eq!(
        outcome(trip(None, "a\u{1f}R")).0,
        Outcome::Added { trip: 1 }
    );
    assert_eq!(outcome(trip(Some("b"), "R")).0, Outcome::Invalid);
}

#[test]
fn non_revenue_records_are_left_out() {
    let names = names(&["A", "B"], 1);
    let columns = Columns::new([
        vec![100],
        vec![150],
        vec![0],
        vec![1],
        vec![1],
        vec![0],
        vec![0, 1],
    ]);
    let schedule = columns.schedule(&names);
    let feed = 1_789_444_800_i64;
    let snapshot = json!({"feedTimestamp":feed,"tripUpdates":[
        {"tripId":"T0","delaySeconds":60,"nonRevenue":true},
        {"tripId":"Y","scheduleRelationship":"ADDED","routeId":"R","nonRevenue":true},
        {"tripId":"T0","delaySeconds":60,"nonRevenue":false},
    ]});
    let input = Input {
        routes: &["R"],
        ..input_of(&snapshot)
    };
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: None,
    };
    let overlay = apply(&schedule, &input, clock, feed as f64).unwrap();
    assert_eq!(
        overlay.outcomes,
        [
            Outcome::NonRevenue,
            Outcome::NonRevenue,
            Outcome::Applied {
                trip: 0,
                omitted: 0
            }
        ]
    );
    assert_eq!(Counts::of(&overlay.outcomes).non_revenue, 2);
}

#[cfg(feature = "standalone")]
#[test]
fn correction_reuses_the_matched_trip_and_rechecks_each_changed_call() {
    let names = names(&["A", "B", "C"], 2);
    let columns = Columns::new([
        vec![100, 200, 500, 600],
        vec![200, 300, 600, 700],
        vec![0, 1, 0, 1],
        vec![1, 2, 1, 2],
        vec![1, 2, 1, 2],
        vec![0, 0, 1, 1],
        vec![0, 2, 4],
    ]);
    let schedule = columns.schedule(&names);
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: None,
    };
    let mut snapshot = json!({"feedTimestamp":1000,"tripUpdates":[
        {"tripId":"missing"}, {"tripId":"T1","stopTimeUpdates":[{"stopSequence":1, "departure":{"delay":20}}]}, {"tripId":"T0","delaySeconds":20}
    ]});
    let resolve = |s: &Value| resolve_updates(&schedule, &input_of(s), clock, 1000., &[]).unwrap();
    let base = resolve(&snapshot);
    snapshot["tripUpdates"][1]["stopTimeUpdates"][0]["departure"]["delay"] = json!(30);
    let changed =
        corrected_calls(&base.outcomes, &schedule, &input_of(&snapshot), clock, &[1]).unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].trip, 1);
    assert_eq!(changed[0].stops[0].departure, 530.);
    let rebuilt = resolve(&snapshot);
    let full = rebuilt.replacements.iter().find(|r| r.trip == 1).unwrap();
    assert_eq!(full.stops.len(), changed[0].stops.len());
    for (left, right) in full.stops.iter().zip(&changed[0].stops) {
        assert_eq!(
            (left.stop, left.arrival, left.departure),
            (right.stop, right.arrival, right.departure)
        );
    }
    assert!(
        corrected_calls(&base.outcomes, &schedule, &input_of(&snapshot), clock, &[0]).is_none()
    );
    snapshot["tripUpdates"][1]["stopTimeUpdates"][0]["stopSequence"] = json!(999);
    assert!(
        corrected_calls(&base.outcomes, &schedule, &input_of(&snapshot), clock, &[1]).is_none()
    );
}

#[test]
fn large_snapshot_preserves_feed_order_and_global_duplicate_checks() {
    let n = 512;
    let names = names(&["A", "B"], n);
    let columns = Columns::new([
        vec![100; n],
        vec![150; n],
        vec![0; n],
        vec![1; n],
        vec![1; n],
        (0..n as u32).collect(),
        (0..=n as u32).collect(),
    ]);
    let schedule = columns.schedule(&names);
    let clock = Clock {
        date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(),
        zone: None,
    };
    let mut rows: Vec<Value> = (0..n)
        .map(|i| {
            json!({
                "tripId":format!("T{i}"), "delaySeconds":i, "startDate":"20260915",
            })
        })
        .collect();
    rows[n - 1] = rows[0].clone();
    rows[127]["startDate"] = json!("2026-09-14");
    rows[128]["scheduleRelationship"] = json!("CANCELED");
    rows[257]["startDate"] = json!("2026-09-15");
    let snapshot = json!({"feedTimestamp":1000, "tripUpdates":rows});
    let result = resolve_updates(&schedule, &input_of(&snapshot), clock, 1000., &[]).unwrap();
    let mut applied = result.replacements.iter();
    assert_eq!(result.outcomes.len(), n);
    for (i, outcome) in result.outcomes.iter().enumerate() {
        match i {
            0 | 511 => assert_eq!(*outcome, Outcome::Duplicate),
            127 => assert_eq!(*outcome, Outcome::DateMismatch),
            128 => assert_eq!(*outcome, Outcome::Canceled { trip: 128 }),
            _ => {
                assert_eq!(
                    *outcome,
                    Outcome::Applied {
                        trip: i as u32,
                        omitted: 0
                    }
                );
                let replacement = applied.next().unwrap();
                assert_eq!(replacement.trip, i as u32);
                assert_eq!(replacement.stops[0].departure, 100. + i as f64);
            }
        }
        assert_eq!(result.canceled[i], u8::from(i == 128));
    }
    assert!(applied.next().is_none());

    // One malformed trip consumes the call budget. Even a later batch
    // cannot apply another prediction after the shared budget is exceeded.
    let mut excessive = snapshot;
    excessive["tripUpdates"][1]["stopTimeUpdates"] =
        Value::Array(vec![Value::Null; MAX_STOP_UPDATES + 1]);
    let result = resolve_updates(&schedule, &input_of(&excessive), clock, 1000., &[]).unwrap();
    assert_eq!(result.outcomes[510], Outcome::Invalid);
    assert_eq!(result.canceled[128], 1);
}

#[test]
fn identifiers_match_exactly_or_without_their_scope() {
    let ids = [
        "",
        "7",
        "17",
        "a\u{1f}7",
        "b\u{1f}7",
        "a\u{1f}17",
        "a\u{1f}",
        "a\u{1f}b\u{1f}7",
        "b",
        "\u{1f}7",
        "\u{e9}7",
    ];
    for supplied in ids {
        for actual in ids {
            let expected = if supplied.contains('\u{1f}') {
                supplied == actual
            } else {
                local_id(actual) == supplied
            };
            assert_eq!(
                same_id(supplied, actual),
                expected,
                "{supplied:?} {actual:?}"
            );
        }
    }
}
