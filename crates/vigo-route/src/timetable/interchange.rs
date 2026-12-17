//! Equal-objective interchanges. Keep both selected vehicles and the endpoint
//! clocks, but change where the rider moves between them: before the onward
//! vehicle comes back through stops the first one already served, and on the
//! faster service past stops the local serves when a later shared platform
//! still catches that same local train.
use super::*;
use std::collections::HashSet;

/// A ride leg's position in its trip's segments.
struct RideSpan {
    board: usize,
    exit: usize,
}

impl TimetableKernel {
    fn ride_span(&self, leg: &TimetableMatrixLeg) -> Option<RideSpan> {
        let (trip, board, exit) = (leg.trip?, leg.board_sequence?, leg.alight_sequence?);
        let sequence = self.sequence.view();
        let starts = self.trip_start.view();
        let range = starts[trip as usize] as usize..starts[trip as usize + 1] as usize;
        let find = |value: f64| range.clone().find(|&i| f64::from(sequence[i]) == value);
        let (board, exit) = (find(board)?, find(exit)?);
        (board <= exit).then_some(RideSpan { board, exit })
    }

    /// Change vehicles before a return ride. When the onward vehicle passes,
    /// after the rider boards it, a stop the first vehicle served earlier (or
    /// one a transfer walk away), the rider can leave the first vehicle there
    /// and wait for the onward one instead of riding out and back. The search
    /// prefers the ride when it needs less walking; keep the transfer it
    /// certified unless the change fits every rule the search applies and
    /// its extra walking takes less time than the ride it removes. Choose the
    /// change that leaves the least riding and walking, then the most slack.
    fn interchange_before_return(&self, journey: &mut TimetableMatrixJourney) -> bool {
        let sequence = self.sequence.view();
        let from = self.from_stop.view();
        let to = self.to_stop.view();
        let dep = self.departure_seconds.view();
        let arr = self.arrival_seconds.view();
        let board = self.can_board.view();
        let alight = self.can_alight.view();
        let breaks = self.continuity_break.view();
        let contiguous = |i: usize| breaks[i] == 0 && from[i] == to[i - 1];
        let mut changed = false;
        let mut passes: Vec<(u32, usize)> = Vec::new();
        let mut a = 0;
        while let Some(first) = (a..journey.legs.len()).find(|&i| journey.legs[i].trip.is_some()) {
            let Some(next) =
                (first + 1..journey.legs.len()).find(|&i| journey.legs[i].trip.is_some())
            else {
                break;
            };
            a = next;
            let (left, right) = (&journey.legs[first], &journey.legs[next]);
            let between = &journey.legs[first + 1..next];
            // A linked run is one trip here, so a bus that turns at its
            // terminal and continues as another trip is one onward vehicle.
            if left.trip == right.trip || between.iter().any(|l| l.kind != "walk") {
                continue;
            }
            let (Some(old), Some(new)) = (self.ride_span(left), self.ride_span(right)) else {
                continue;
            };
            // The onward vehicle's later boardings, latest pass of each stop.
            passes.clear();
            for j in new.board + 1..=new.exit {
                if !contiguous(j) {
                    break;
                }
                if board[j] == 1 {
                    passes.push((from[j], j));
                }
            }
            if passes.is_empty() {
                continue;
            }
            passes.sort_unstable_by_key(|&(stop, j)| (stop, std::cmp::Reverse(j)));
            passes.dedup_by_key(|pass| pass.0);
            let walked: f64 = between.iter().map(|l| l.arrival - l.departure).sum();
            let mut best: Option<(f64, f64, usize, usize, u32)> = None;
            let mut i = old.exit;
            while i > old.board && contiguous(i) {
                i -= 1;
                if alight[i] != 1 {
                    continue;
                }
                let arrival = f64::from(arr[i]);
                for (stop, walk) in std::iter::once((to[i], 0)).chain(self.transfer_walks(to[i])) {
                    let Ok(k) = passes.binary_search_by_key(&stop, |pass| pass.0) else {
                        continue;
                    };
                    let j = passes[k].1;
                    let departure = f64::from(dep[j]);
                    let Some(ready) =
                        self.same_stop_transfer_ready(stop, arrival + f64::from(walk))
                    else {
                        continue;
                    };
                    let removed = left.arrival - arrival + departure - right.departure;
                    let cost = f64::from(walk) - walked - removed;
                    let slack = departure - ready;
                    if slack >= 0.
                        && cost < 0.
                        && best.is_none_or(|b| cost < b.0 || (cost == b.0 && slack > b.1))
                    {
                        best = Some((cost, slack, i, j, walk));
                    }
                }
            }
            let Some((_, _, i, j, walk)) = best else {
                continue;
            };
            let (exit_stop, enter_stop) = (to[i], from[j]);
            let (arrival, departure) = (f64::from(arr[i]), f64::from(dep[j]));
            journey.ride_seconds -= left.arrival - arrival + departure - right.departure;
            journey.walking_seconds += f64::from(walk) - walked;
            let left = &mut journey.legs[first];
            left.to_stop = Some(exit_stop);
            left.alight_sequence = Some(f64::from(sequence[i]));
            left.arrival = arrival;
            let right = &mut journey.legs[next];
            right.from_stop = Some(enter_stop);
            right.board_sequence = Some(f64::from(sequence[j]));
            right.departure = departure;
            let walk_leg = (exit_stop != enter_stop).then(|| TimetableMatrixLeg {
                in_seat_seconds: None,
                kind: "walk".into(),
                from_stop: Some(exit_stop),
                to_stop: Some(enter_stop),
                trip: None,
                board_sequence: None,
                alight_sequence: None,
                departure: arrival,
                arrival: arrival + f64::from(walk),
            });
            a = first + 1 + usize::from(walk_leg.is_some());
            journey.legs.splice(first + 1..next, walk_leg);
            changed = true;
        }
        changed
    }

    /// The earliest clock at which a rider who stayed at `stop` may board
    /// another vehicle: the stop's minimum and the requested buffer, as the
    /// scan applies them. `None` when the stop forbids the transfer.
    pub(super) fn same_stop_transfer_ready(&self, stop: u32, arrival: f64) -> Option<f64> {
        let index = stop as usize;
        (index < self.stop_count && self.forbidden_same_stop[index] == 0).then(|| {
            transfer_ready_time::<false>(
                arrival,
                arrival,
                self.same_stop_transfer_minimum[index],
                self.minimum_transfer_buffer_seconds,
            )
        })
    }
    /// A stop at which a clock alone cannot certify a new transfer without
    /// its minimum. Journey simplifiers keep the certified boarding there.
    pub fn boarding_needs_transfer_context(&self, stop: u32) -> bool {
        let stop = stop as usize;
        stop >= self.stop_count
            || self.forbidden_same_stop[stop] != 0
            || self.same_stop_transfer_minimum[stop] != 0
    }
    pub fn improve_interchanges(&self, journey: &mut TimetableMatrixJourney) -> bool {
        if journey.boardings < 2 {
            return false;
        }
        let mut changed = self.interchange_before_return(journey);
        let rides: Vec<_> = journey
            .legs
            .iter()
            .enumerate()
            .filter_map(|(i, leg)| leg.trip.map(|_| i))
            .collect();
        let starts = self.trip_start.view();
        let sequence = self.sequence.view();
        let from = self.from_stop.view();
        let to = self.to_stop.view();
        let dep = self.departure_seconds.view();
        let arr = self.arrival_seconds.view();
        let board = self.can_board.view();
        let alight = self.can_alight.view();
        let breaks = self.continuity_break.view();
        for pair in rides.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let first = &journey.legs[a];
            let next = &journey.legs[b];
            let (Some(trip), Some(exit), Some(onward), Some(enter), Some(end)) = (
                first.trip,
                first.alight_sequence,
                next.trip,
                next.board_sequence,
                next.alight_sequence,
            ) else {
                continue;
            };
            if first.to_stop != next.from_stop
                || first.to_stop.is_none()
                || journey.legs[a + 1..b]
                    .iter()
                    .any(|l| l.kind != "walk" || l.arrival != l.departure)
            {
                continue;
            }
            let left = starts[trip as usize] as usize..starts[trip as usize + 1] as usize;
            let right = starts[onward as usize] as usize..starts[onward as usize + 1] as usize;
            let Some(old_exit) = left.clone().find(|&i| f64::from(sequence[i]) == exit) else {
                continue;
            };
            let Some(old_enter) = right.clone().find(|&i| f64::from(sequence[i]) == enter) else {
                continue;
            };
            // Only extend a contiguous, non-looping ride. Do not manufacture
            // continuity across a source gap, cancellation or repeated stop.
            let mut seen = HashSet::from([to[old_exit]]);
            let mut calls = HashMap::new();
            for i in old_exit + 1..left.end {
                if breaks[i] != 0 || from[i] != to[i - 1] || !seen.insert(to[i]) {
                    break;
                }
                if alight[i] == 1 {
                    calls.insert(to[i], i);
                }
            }
            let mut best = None;
            for j in old_enter + 1..right.end {
                if f64::from(sequence[j]) > end || breaks[j] != 0 || from[j] != to[j - 1] {
                    break;
                }
                let Some(&i) = calls.get(&from[j]) else {
                    continue;
                };
                let stop = from[j];
                // The later transfer must satisfy the rule, same-stop minimum
                // and buffer the search would apply to these two vehicles.
                // Never infer platform permission from station names,
                // coordinates, or a matching public line.
                if board[j] != 1
                    || self
                        .same_stop_transfer_ready(stop, f64::from(arr[i]))
                        .is_none_or(|ready| ready > f64::from(dep[j]))
                    || i - old_exit >= j - old_enter
                    || f64::from(arr[i]) - first.arrival > f64::from(dep[j]) - next.departure
                {
                    continue;
                }
                best = Some((i, j, stop));
            }
            if let Some((i, j, stop)) = best {
                changed = true;
                journey.ride_seconds +=
                    f64::from(arr[i]) - first.arrival - (f64::from(dep[j]) - next.departure);
                let first = &mut journey.legs[a];
                first.to_stop = Some(stop);
                first.alight_sequence = Some(f64::from(sequence[i]));
                first.arrival = f64::from(arr[i]);
                for walk in &mut journey.legs[a + 1..b] {
                    walk.from_stop = Some(stop);
                    walk.to_stop = Some(stop);
                    walk.departure = f64::from(arr[i]);
                    walk.arrival = walk.departure;
                }
                let next = &mut journey.legs[b];
                next.from_stop = Some(stop);
                next.board_sequence = Some(f64::from(sequence[j]));
                next.departure = f64::from(dep[j]);
            }
        }
        journey.waiting_seconds =
            (journey.arrival - journey.departure - journey.walking_seconds - journey.ride_seconds)
                .max(0.);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Express O-X-Z, local X-A-B-Z-D. Both selected vehicles are retained.
    fn kernel(
        buffer: u32,
        forbidden: bool,
        minimum: u32,
        pickup: u8,
        dropoff: u8,
        arrival: u32,
    ) -> TimetableKernel {
        TimetableKernel::new(TimetableKernelInput {
            stop_count: 6,
            run_count: 2,
            departure_seconds: vec![0, 10, 12, 20, 30, 40].into(),
            arrival_seconds: vec![10, arrival, 20, 30, 40, 50].into(),
            from_stop: vec![0, 1, 1, 2, 3, 4].into(),
            to_stop: vec![1, 4, 2, 3, 4, 5].into(),
            sequence: vec![1, 2, 1, 2, 3, 4].into(),
            segment_trip: vec![0, 0, 1, 1, 1, 1].into(),
            segment_run: vec![0, 0, 1, 1, 1, 1].into(),
            continuity_break: vec![1, 0, 1, 0, 0, 0].into(),
            can_board: vec![1, 1, 1, 1, 1, pickup].into(),
            can_alight: vec![1, dropoff, 1, 1, 1, 1].into(),
            trip_start: vec![0, 2, 6].into(),
            departure_offset: vec![0, 1, 3, 4, 5, 5 + u32::from(pickup), 5 + u32::from(pickup)]
                .into(),
            departure_order: if pickup == 1 {
                vec![0, 1, 2, 3, 4, 5]
            } else {
                vec![0, 1, 2, 3, 4]
            }
            .into(),
            transfer_offset: vec![0; 7].into(),
            transfer_to: vec![].into(),
            transfer_duration: vec![].into(),
            forbidden_same_stop: vec![0, 0, 0, 0, u8::from(forbidden), 0].into(),
            same_stop_transfer_minimum: Some(vec![0, 0, 0, 0, minimum, 0].into()),
            minimum_transfer_buffer_seconds: Some(buffer),
        })
        .unwrap()
    }
    fn journey() -> TimetableMatrixJourney {
        let ride = |trip, from, to, board, alight, departure, arrival| TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: "ride".into(),
            from_stop: Some(from),
            to_stop: Some(to),
            trip: Some(trip),
            board_sequence: Some(board),
            alight_sequence: Some(alight),
            departure,
            arrival,
        };
        TimetableMatrixJourney {
            departure: 0.,
            arrival: 50.,
            boardings: 2,
            walking_seconds: 0.,
            ride_seconds: 48.,
            waiting_seconds: 2.,
            legs: vec![
                ride(0, 0, 1, 1., 1., 0., 10.),
                ride(1, 1, 5, 1., 4., 12., 50.),
            ],
        }
    }
    #[test]
    fn later_express_interchange_keeps_clocks_vehicles_and_objectives() {
        let mut j = journey();
        kernel(5, false, 0, 1, 1, 35).improve_interchanges(&mut j);
        assert_eq!((j.legs[0].to_stop, j.legs[1].from_stop), (Some(4), Some(4)));
        assert_eq!(
            (j.legs[0].alight_sequence, j.legs[1].board_sequence),
            (Some(2.), Some(4.))
        );
        assert_eq!(
            (j.departure, j.arrival, j.boardings, j.walking_seconds),
            (0., 50., 2, 0.)
        );
        assert_eq!((j.ride_seconds, j.waiting_seconds), (45., 5.));
        assert_eq!((j.legs[0].trip, j.legs[1].trip), (Some(0), Some(1)));
        let before = serde_json::to_value(&j).unwrap();
        kernel(5, false, 0, 1, 1, 35).improve_interchanges(&mut j);
        assert_eq!(serde_json::to_value(j).unwrap(), before);
    }
    #[test]
    fn restrictions_buffers_and_missed_connections_keep_the_certified_transfer() {
        for k in [
            kernel(6, false, 0, 1, 1, 35),
            kernel(0, true, 0, 1, 1, 35),
            kernel(0, false, 10, 1, 1, 35),
            kernel(0, false, 0, 0, 1, 35),
            kernel(0, false, 0, 1, 0, 35),
            kernel(0, false, 0, 1, 1, 41),
        ] {
            let mut j = journey();
            let before = serde_json::to_value(&j).unwrap();
            k.improve_interchanges(&mut j);
            assert_eq!(serde_json::to_value(j).unwrap(), before);
        }
    }
    #[test]
    fn a_met_same_stop_minimum_still_moves_the_interchange() {
        // The express reaches stop 4 at 35 and the local leaves it at 40.
        for (buffer, minimum, moves) in [(0, 5, true), (2, 3, true), (2, 4, false), (0, 6, false)] {
            let mut j = journey();
            kernel(buffer, false, minimum, 1, 1, 35).improve_interchanges(&mut j);
            let expected = if moves { Some(4) } else { Some(1) };
            assert_eq!(
                j.legs[0].to_stop, expected,
                "buffer {buffer}, minimum {minimum}"
            );
            assert_eq!((j.departure, j.arrival, j.boardings), (0., 50., 2));
        }
    }
    #[test]
    fn no_extra_ride_time_or_walking_and_no_service_gaps() {
        let k = kernel(0, false, 0, 1, 1, 39);
        let mut j = journey();
        k.improve_interchanges(&mut j);
        assert_eq!(j.legs[0].to_stop, Some(1), "Keep the shorter total ride");
        let mut k = kernel(0, false, 0, 1, 1, 35);
        k.continuity_break = Arc::new(vec![1, 1, 1, 0, 0, 0].into());
        let mut j = journey();
        k.improve_interchanges(&mut j);
        assert_eq!(j.legs[0].to_stop, Some(1), "Never bridge a service gap");
        let mut j = journey();
        let mut walk = j.legs[0].clone();
        walk.trip = None;
        walk.kind = "walk".into();
        walk.departure = 10.;
        walk.arrival = 11.;
        j.legs.insert(1, walk);
        j.walking_seconds = 1.;
        j.waiting_seconds = 1.;
        kernel(0, false, 0, 1, 1, 35).improve_interchanges(&mut j);
        assert_eq!(j.legs[0].to_stop, Some(1), "Retain a real platform walk");
    }
}

#[cfg(test)]
mod return_tests {
    use super::*;

    /// A station like Rosslyn: the inbound train calls at platform 1, the
    /// outbound one at platform 3 (a pathway apart), and both serve the
    /// single island platform 2 one stop further in. The first train runs
    /// 0 -> 1 -> 2 -> 5; the onward train runs 2 -> `back` -> 4.
    struct Station {
        walk: u32,
        back: u32,
        buffer: u32,
        minimum: u32,
        forbidden: bool,
        dropoff: u8,
        pickup: u8,
    }
    impl Default for Station {
        fn default() -> Self {
            Self {
                walk: 61,
                back: 3,
                buffer: 0,
                minimum: 0,
                forbidden: false,
                dropoff: 1,
                pickup: 1,
            }
        }
    }
    impl Station {
        fn kernel(&self) -> TimetableKernel {
            let from = vec![0, 1, 2, 2, self.back];
            let to = vec![1, 2, 5, self.back, 4];
            let departure = vec![0, 660, 840, 960, 1140];
            let can_board = vec![1, 1, 1, 1, self.pickup];
            let mut order: Vec<u32> = (0..5)
                .filter(|&s| can_board[s] == 1)
                .map(|s| s as u32)
                .collect();
            order.sort_by_key(|&s| (from[s as usize], departure[s as usize]));
            let offsets = (0..=6)
                .map(|stop| order.iter().filter(|&&s| from[s as usize] < stop).count() as u32)
                .collect::<Vec<u32>>();
            let mut minimum = vec![0; 6];
            minimum[self.back as usize] = self.minimum;
            let mut forbidden = vec![0; 6];
            forbidden[self.back as usize] = u8::from(self.forbidden);
            TimetableKernel::new(TimetableKernelInput {
                stop_count: 6,
                run_count: 2,
                departure_seconds: departure.into(),
                arrival_seconds: vec![660, 840, 1000, 1140, 1380].into(),
                from_stop: from.into(),
                to_stop: to.into(),
                sequence: vec![1, 2, 3, 1, 2].into(),
                segment_trip: vec![0, 0, 0, 1, 1].into(),
                segment_run: vec![0, 0, 0, 1, 1].into(),
                continuity_break: vec![1, 0, 0, 1, 0].into(),
                can_board: can_board.into(),
                can_alight: vec![self.dropoff, 1, 1, 1, 1].into(),
                trip_start: vec![0, 3, 5].into(),
                departure_offset: offsets.into(),
                departure_order: order.into(),
                transfer_offset: vec![0, 0, 1, 1, 2, 2, 2].into(),
                transfer_to: vec![3, 1].into(),
                transfer_duration: vec![self.walk, 147].into(),
                forbidden_same_stop: forbidden.into(),
                same_stop_transfer_minimum: Some(minimum.into()),
                minimum_transfer_buffer_seconds: Some(self.buffer),
            })
            .unwrap()
        }
    }
    fn route(kernel: &mut TimetableKernel) -> TimetableMatrixJourney {
        kernel
            .route_matrix_csa(TimetableMatrixQueryInput {
                origin_offsets: vec![0, 1],
                origin_stops: vec![0],
                origin_walk_seconds: vec![0.],
                allow_pre_ride_transfers: vec![false],
                destination_offsets: vec![0, 1],
                destination_stops: vec![4],
                destination_walk_seconds: vec![0.],
                allow_post_ride_transfers: Some(vec![false]),
                departure: 0.,
                horizon: 2000.,
                arrive_by: false,
                maximum_boardings: None,
                include_journeys: Some(true),
            })
            .unwrap()
            .journeys
            .unwrap()
            .remove(0)
            .unwrap()
    }
    /// The search's tie-break: least walking, so ride on to the island.
    fn island() -> TimetableMatrixJourney {
        let ride = |trip, from, to, board, alight, departure, arrival| TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: "ride".into(),
            from_stop: Some(from),
            to_stop: Some(to),
            trip: Some(trip),
            board_sequence: Some(board),
            alight_sequence: Some(alight),
            departure,
            arrival,
        };
        TimetableMatrixJourney {
            departure: 0.,
            arrival: 1380.,
            boardings: 2,
            walking_seconds: 0.,
            ride_seconds: 1260.,
            waiting_seconds: 120.,
            legs: vec![
                ride(0, 0, 2, 1., 2., 0., 840.),
                ride(1, 2, 4, 1., 2., 960., 1380.),
            ],
        }
    }
    fn stops(journey: &TimetableMatrixJourney) -> Vec<(Option<u32>, Option<u32>)> {
        journey
            .legs
            .iter()
            .map(|l| (l.from_stop, l.to_stop))
            .collect()
    }

    #[test]
    fn a_return_ride_changes_at_the_first_shared_station() {
        let mut kernel = Station::default().kernel();
        let mut journey = route(&mut kernel);
        assert_eq!(
            stops(&journey),
            [
                (None, Some(0)),
                (Some(0), Some(2)),
                (Some(2), Some(4)),
                (Some(4), None)
            ],
            "the search rides out to the island platform and back"
        );
        assert!(kernel.improve_interchanges(&mut journey));
        assert_eq!(
            stops(&journey),
            [
                (None, Some(0)),
                (Some(0), Some(1)),
                (Some(1), Some(3)),
                (Some(3), Some(4)),
                (Some(4), None)
            ]
        );
        let walk = &journey.legs[2];
        assert_eq!(
            (walk.kind.as_str(), walk.departure, walk.arrival),
            ("walk", 660., 721.)
        );
        assert_eq!(
            (
                journey.legs[1].alight_sequence,
                journey.legs[3].board_sequence
            ),
            (Some(1.), Some(2.))
        );
        assert_eq!(
            (journey.legs[1].arrival, journey.legs[3].departure),
            (660., 1140.)
        );
        assert_eq!(
            (journey.departure, journey.arrival, journey.boardings),
            (0., 1380., 2)
        );
        assert_eq!(
            (
                journey.ride_seconds,
                journey.walking_seconds,
                journey.waiting_seconds
            ),
            (900., 61., 419.)
        );
        let before = serde_json::to_value(&journey).unwrap();
        assert!(!kernel.improve_interchanges(&mut journey));
        assert_eq!(serde_json::to_value(&journey).unwrap(), before);
    }

    #[test]
    fn a_same_platform_return_needs_no_walk() {
        let kernel = Station {
            back: 1,
            ..Default::default()
        }
        .kernel();
        let mut journey = island();
        journey.legs[1].board_sequence = Some(1.);
        assert!(kernel.improve_interchanges(&mut journey));
        assert_eq!(stops(&journey), [(Some(0), Some(1)), (Some(1), Some(4))]);
        assert_eq!(
            (
                journey.ride_seconds,
                journey.walking_seconds,
                journey.waiting_seconds
            ),
            (900., 0., 480.)
        );
    }

    #[test]
    fn return_interchanges_keep_every_rule_the_search_applies() {
        for (station, why) in [
            (
                Station {
                    minimum: 420,
                    ..Default::default()
                },
                "platform minimum",
            ),
            (
                Station {
                    buffer: 420,
                    ..Default::default()
                },
                "requested buffer",
            ),
            (
                Station {
                    forbidden: true,
                    ..Default::default()
                },
                "forbidden transfer",
            ),
            (
                Station {
                    dropoff: 0,
                    ..Default::default()
                },
                "no drop-off",
            ),
            (
                Station {
                    pickup: 0,
                    ..Default::default()
                },
                "no pickup",
            ),
        ] {
            let mut journey = island();
            let before = serde_json::to_value(&journey).unwrap();
            assert!(
                !station.kernel().improve_interchanges(&mut journey),
                "{why}"
            );
            assert_eq!(serde_json::to_value(&journey).unwrap(), before, "{why}");
        }
        // Walking to platform 3 and its 419 s minimum end as the train leaves.
        let mut journey = island();
        assert!(
            Station {
                minimum: 419,
                ..Default::default()
            }
            .kernel()
            .improve_interchanges(&mut journey)
        );
    }

    #[test]
    fn the_walk_must_take_less_time_than_the_ride_it_removes() {
        // Leaving at platform 1 removes 180 s on each train.
        for (walk, moves) in [(359, true), (360, false)] {
            let mut journey = island();
            let kernel = Station {
                walk,
                ..Default::default()
            }
            .kernel();
            assert_eq!(
                kernel.improve_interchanges(&mut journey),
                moves,
                "walk {walk}"
            );
            assert_eq!(
                (journey.departure, journey.arrival, journey.boardings),
                (0., 1380., 2)
            );
        }
    }
}
