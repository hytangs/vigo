//! Equal-objective interchanges. Keep both selected vehicles and the endpoint
//! clocks, but change where the rider moves between them: before the onward
//! vehicle comes back through stops the first one already served, and on the
//! faster service past stops the local serves when a later shared platform
//! still catches that same local train.
use super::*;
use std::collections::hash_map::Entry;

/// A ride leg's position in its trip's segments.
struct RideSpan {
    board: usize,
    exit: usize,
}

struct PlatformChange {
    exit: usize,
    enter: usize,
    ride_delta: f64,
}

/// Whether the vehicle goes from `previous` straight into `next`.
fn follows(previous: Option<calls::Segment>, next: calls::Segment) -> bool {
    !next.gap && previous.is_some_and(|previous| previous.to == next.from)
}

impl TimetableKernel {
    fn trip_segments(&self, trip: u32) -> std::ops::Range<usize> {
        let trip = trip as usize;
        self.trip_start[trip] as usize..self.trip_start[trip + 1] as usize
    }

    /// The segment of `trip` numbered `sequence`.
    fn numbered_segment(&self, trip: u32, sequence: f64) -> Option<usize> {
        self.calls
            .segments(self.trip_segments(trip))
            .find(|(_, s)| f64::from(s.sequence) == sequence)
            .map(|(i, _)| i)
    }

    fn ride_span(&self, leg: &TimetableMatrixLeg) -> Option<RideSpan> {
        let board = self.numbered_segment(leg.trip?, leg.board_sequence?)?;
        let exit = self.numbered_segment(leg.trip?, leg.alight_sequence?)?;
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
        let mut changed = false;
        // The stop, segment and departure of each later boarding.
        let mut passes: Vec<(u32, usize, u32)> = Vec::new();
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
            let mut ride = self.calls.segments(new.board..new.exit + 1);
            let mut previous = ride.next().map(|(_, s)| s);
            for (j, segment) in ride {
                if !follows(previous.replace(segment), segment) {
                    break;
                }
                if segment.can_board {
                    passes.push((segment.from, j, segment.departure));
                }
            }
            if passes.is_empty() {
                continue;
            }
            passes.sort_unstable_by_key(|&(stop, j, _)| (stop, std::cmp::Reverse(j)));
            passes.dedup_by_key(|pass| pass.0);
            let walked: f64 = between.iter().map(|l| l.arrival - l.departure).sum();
            let mut best: Option<(f64, f64, usize, usize, u32)> = None;
            let mut ride = self.calls.segments(old.board..old.exit + 1).rev();
            let mut after = ride.next().map(|(_, s)| s);
            for (i, segment) in ride {
                if after
                    .replace(segment)
                    .is_some_and(|next| !follows(Some(segment), next))
                {
                    break;
                }
                if !segment.can_alight {
                    continue;
                }
                let arrival = f64::from(segment.arrival);
                let exits = std::iter::once((segment.to, 0));
                for (stop, walk) in exits.chain(self.transfer_walks(segment.to)) {
                    let Ok(k) = passes.binary_search_by_key(&stop, |pass| pass.0) else {
                        continue;
                    };
                    let (_, j, departure) = passes[k];
                    let departure = f64::from(departure);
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
            let Some((cost, _, i, j, walk)) = best else {
                continue;
            };
            // A walk would hide a later transfer at a shared stop from the
            // second pass. Keep that option if it saves at least as much
            // riding and walking, breaking a tie in favor of no walk.
            if walk > 0
                && self
                    .later_platform(left, right, between)
                    .is_some_and(|platform| platform.ride_delta <= cost)
            {
                continue;
            }
            let (exit, enter) = (self.calls.at(i), self.calls.at(j));
            let (exit_stop, enter_stop) = (exit.to, enter.from);
            let (arrival, departure) = (f64::from(exit.arrival), f64::from(enter.departure));
            journey.ride_seconds -= left.arrival - arrival + departure - right.departure;
            journey.walking_seconds += f64::from(walk) - walked;
            let left = &mut journey.legs[first];
            left.to_stop = Some(exit_stop);
            left.alight_sequence = Some(f64::from(exit.sequence));
            left.arrival = arrival;
            let right = &mut journey.legs[next];
            right.from_stop = Some(enter_stop);
            right.board_sequence = Some(f64::from(enter.sequence));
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

    fn later_platform(
        &self,
        first: &TimetableMatrixLeg,
        next: &TimetableMatrixLeg,
        between: &[TimetableMatrixLeg],
    ) -> Option<PlatformChange> {
        if first.to_stop? != next.from_stop?
            || between
                .iter()
                .any(|l| l.kind != "walk" || l.arrival != l.departure)
        {
            return None;
        }
        let end = next.alight_sequence?;
        let old_exit = self.numbered_segment(first.trip?, first.alight_sequence?)?;
        let old_enter = self.numbered_segment(next.trip?, next.board_sequence?)?;
        let mut left = self
            .calls
            .segments(old_exit..self.trip_segments(first.trip?).end);
        let mut right = self
            .calls
            .segments(old_enter..self.trip_segments(next.trip?).end);
        let mut previous = left.next()?.1;
        // Only extend a contiguous, non-looping ride. Do not manufacture
        // continuity across a source gap, cancellation or repeated stop.
        // A stop without alighting permission still closes a loop on a repeat.
        let mut calls = HashMap::from([(previous.to, None)]);
        for (i, segment) in left {
            if !follows(Some(std::mem::replace(&mut previous, segment)), segment) {
                break;
            }
            let Entry::Vacant(call) = calls.entry(segment.to) else {
                break;
            };
            call.insert(segment.can_alight.then_some((i, segment.arrival)));
        }
        let mut best = None;
        let mut previous = right.next()?.1;
        for (j, segment) in right {
            if f64::from(segment.sequence) > end
                || !follows(Some(std::mem::replace(&mut previous, segment)), segment)
            {
                break;
            }
            let stop = segment.from;
            let Some(&Some((i, arrival))) = calls.get(&stop) else {
                continue;
            };
            let (arrival, departure) = (f64::from(arrival), f64::from(segment.departure));
            // The later transfer must satisfy the rule, same-stop minimum
            // and buffer the search would apply to these two vehicles.
            // Never infer platform permission from station names,
            // coordinates, or a matching public line.
            let ride_delta = arrival - first.arrival - (departure - next.departure);
            if !segment.can_board
                || self
                    .same_stop_transfer_ready(stop, arrival)
                    .is_none_or(|ready| ready > departure)
                || i - old_exit >= j - old_enter
                || ride_delta > 0.
            {
                continue;
            }
            best = Some(PlatformChange {
                exit: i,
                enter: j,
                ride_delta,
            });
        }
        best
    }

    pub fn improve_interchanges(&self, journey: &mut TimetableMatrixJourney) -> bool {
        if journey.boardings < 2 {
            return false;
        }
        let mut changed = self.interchange_before_return(journey);
        let mut previous = None;
        for b in 0..journey.legs.len() {
            if journey.legs[b].trip.is_none() {
                continue;
            }
            let Some(a) = previous.replace(b) else {
                continue;
            };
            if let Some(PlatformChange {
                exit: i,
                enter: j,
                ride_delta,
            }) = self.later_platform(&journey.legs[a], &journey.legs[b], &journey.legs[a + 1..b])
            {
                changed = true;
                journey.ride_seconds += ride_delta;
                let (exit, enter) = (self.calls.at(i), self.calls.at(j));
                let stop = exit.to;
                let first = &mut journey.legs[a];
                first.to_stop = Some(stop);
                first.alight_sequence = Some(f64::from(exit.sequence));
                first.arrival = f64::from(exit.arrival);
                for walk in &mut journey.legs[a + 1..b] {
                    walk.from_stop = Some(stop);
                    walk.to_stop = Some(stop);
                    walk.departure = f64::from(exit.arrival);
                    walk.arrival = walk.departure;
                }
                let next = &mut journey.legs[b];
                next.from_stop = Some(stop);
                next.board_sequence = Some(f64::from(enter.sequence));
                next.departure = f64::from(enter.departure);
            }
        }
        journey.waiting_seconds =
            (journey.arrival - journey.departure - journey.walking_seconds - journey.ride_seconds)
                .max(0.);
        changed
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;
    pub(super) fn ride(
        trip: u32,
        from: u32,
        to: u32,
        board: f64,
        alight: f64,
        departure: f64,
        arrival: f64,
    ) -> TimetableMatrixLeg {
        TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: "ride".into(),
            from_stop: Some(from),
            to_stop: Some(to),
            trip: Some(trip),
            board_sequence: Some(board),
            alight_sequence: Some(alight),
            departure,
            arrival,
        }
    }
    pub(super) fn stops(journey: &TimetableMatrixJourney) -> Vec<(Option<u32>, Option<u32>)> {
        journey
            .legs
            .iter()
            .map(|l| (l.from_stop, l.to_stop))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fixtures::{ride, stops};

    // Express O-X-Z, local X-A-B-Z-D. Both selected vehicles are retained.
    fn kernel(
        buffer: u32,
        forbidden: bool,
        minimum: u32,
        pickup: u8,
        dropoff: u8,
        arrival: u32,
    ) -> TimetableKernel {
        TimetableKernel::new(input(buffer, forbidden, minimum, pickup, dropoff, arrival)).unwrap()
    }
    fn input(
        buffer: u32,
        forbidden: bool,
        minimum: u32,
        pickup: u8,
        dropoff: u8,
        arrival: u32,
    ) -> TimetableKernelInput {
        TimetableKernelInput {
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
        }
    }
    fn journey() -> TimetableMatrixJourney {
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
    // The selected vehicles meet at X. An earlier alighting at P lets the
    // rider walk to A, but staying on the express also reaches Z in time.
    // Express O-P-X-Z, local X-A-B-Z-D.
    fn competing_changes(walk: u32, minimum: u32) -> TimetableMatrixJourney {
        let k = TimetableKernel::new(TimetableKernelInput {
            stop_count: 7,
            run_count: 2,
            departure_seconds: vec![0, 50, 100, 100, 160, 180, 200].into(),
            arrival_seconds: vec![50, 100, 130, 160, 180, 200, 250].into(),
            from_stop: vec![0, 1, 2, 2, 3, 4, 5].into(),
            to_stop: vec![1, 2, 5, 3, 4, 5, 6].into(),
            sequence: vec![1, 2, 3, 1, 2, 3, 4].into(),
            segment_trip: vec![0, 0, 0, 1, 1, 1, 1].into(),
            segment_run: vec![0, 0, 0, 1, 1, 1, 1].into(),
            continuity_break: vec![1, 0, 0, 1, 0, 0, 0].into(),
            can_board: vec![1; 7].into(),
            can_alight: vec![1; 7].into(),
            trip_start: vec![0, 3, 7].into(),
            departure_offset: vec![0, 1, 2, 4, 5, 6, 7, 7].into(),
            departure_order: (0..7).collect::<Vec<u32>>().into(),
            transfer_offset: vec![0, 0, 1, 1, 1, 1, 1, 1].into(),
            transfer_to: vec![3].into(),
            transfer_duration: vec![walk].into(),
            forbidden_same_stop: vec![0; 7].into(),
            same_stop_transfer_minimum: Some(vec![0, 0, 0, 0, 0, minimum, 0].into()),
            minimum_transfer_buffer_seconds: Some(0),
        })
        .unwrap();
        let mut j = TimetableMatrixJourney {
            departure: 0.,
            arrival: 250.,
            boardings: 2,
            walking_seconds: 0.,
            ride_seconds: 250.,
            waiting_seconds: 0.,
            legs: vec![
                ride(0, 0, 2, 1., 2., 0., 100.),
                ride(1, 2, 6, 1., 4., 100., 250.),
            ],
        };
        assert!(k.improve_interchanges(&mut j));
        assert_eq!((j.departure, j.arrival, j.boardings), (0., 250., 2));
        assert_eq!(j.waiting_seconds + j.walking_seconds + j.ride_seconds, 250.);
        j
    }

    #[test]
    fn compare_interchanges_before_adding_a_walk() {
        for walk in [80, 41, 40] {
            let j = competing_changes(walk, 70);
            assert_eq!((j.walking_seconds, j.ride_seconds), (0., 180.));
            assert_eq!(stops(&j), vec![(Some(0), Some(5)), (Some(5), Some(6))]);
        }
        // Retain a beneficial walk and respect the later platform minimum.
        for (walk, minimum) in [(39, 70), (80, 71)] {
            let j = competing_changes(walk, minimum);
            assert_eq!((j.walking_seconds, j.ride_seconds), (f64::from(walk), 140.));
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
        let mut broken = input(0, false, 0, 1, 1, 35);
        broken.run_count = 3;
        broken.segment_run = vec![0, 1, 2, 2, 2, 2].into();
        broken.continuity_break = vec![1, 1, 1, 0, 0, 0].into();
        let k = TimetableKernel::new(broken).unwrap();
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
    use fixtures::{ride, stops};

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
