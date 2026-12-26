//! Stay-aboard turnaround detours. A published in-seat continuation lets a
//! journey stay on a vehicle through its terminal layover. That is a real
//! choice when it moves the rider onward, and a detour when the vehicle only
//! brings the rider back to where they already were.
//!
//! The test uses the journey's own stops and clocks, the linked trips' own
//! boundaries, and the City's stop-to-stop walks with the request's transfer
//! buffer. After a continuation boundary, the journey is a detour when the
//! vehicle reaches a stop the rider could already have reached sooner: the same
//! stop, or one a transfer walk away from a stop they were at. It is also a
//! detour when leaving the vehicle before the boundary reaches the
//! destination no later, or when walking from the origin to a stop after the
//! boundary catches the vehicle there. Direction, headsign and trip changes
//! alone never decide it.
use super::{Result, city::Timetable, linked_trips::Links};
use crate::{
    TimetableKernel, TimetableMatrixJourney, TimetableMatrixLeg, TimetableMatrixQueryInput,
};
use std::collections::HashMap;
use vigo_route::timetable::RideVisit;

struct Reach<'a> {
    kernel: &'a TimetableKernel,
    buffer: f64,
    earliest: HashMap<u32, f64>,
}

impl Reach<'_> {
    fn put(&mut self, stop: u32, time: f64) {
        let entry = self.earliest.entry(stop).or_insert(f64::INFINITY);
        *entry = entry.min(time);
    }
    /// The rider was at `stop` at `time`, and may walk on from there.
    fn visit(&mut self, stop: u32, time: f64) {
        self.put(stop, time + self.buffer);
        for (to, seconds) in self.kernel.transfer_walks(stop) {
            self.put(to, time + f64::from(seconds) + self.buffer);
        }
    }
    fn reached_by(&self, stop: u32, time: f64) -> bool {
        // These clocks omit the incoming vehicle and transfer anchor. A
        // conditional interchange must retain its certified through ride.
        !self.kernel.boarding_needs_transfer_context(stop)
            && self.earliest.get(&stop).is_some_and(|&t| t <= time)
    }
}

/// A linked ride's stops split at its continuation boundaries: each piece
/// starts where the previous one ends, at the stop where staying aboard
/// begins. A ride within one source trip is a single piece.
fn ride_pieces(
    kernel: &TimetableKernel,
    links: &Links,
    trip: u32,
    board: f64,
    alight: f64,
) -> Vec<Vec<RideVisit>> {
    let visits = kernel.ride_visits(trip, board, alight);
    // Visit i is the vehicle at the end of segment `board + i - 1`, so the
    // boundary before source trip part `first` is visit `first - board`.
    let mut boundaries: Vec<usize> = links
        .get(&trip)
        .into_iter()
        .flatten()
        .map(|part| f64::from(part.first))
        .filter(|&first| first > board && first <= alight)
        .map(|first| (first - board) as usize)
        .filter(|&i| i < visits.len())
        .collect();
    boundaries.sort_unstable();
    let mut pieces = vec![];
    let mut start = 0;
    for boundary in boundaries {
        pieces.push(visits[start..=boundary].to_vec());
        start = boundary;
    }
    pieces.push(visits[start..].to_vec());
    pieces
}

fn minimum_by_stop(stops: &[u32], seconds: &[f64]) -> HashMap<u32, f64> {
    let mut out = HashMap::new();
    for (&stop, &walk) in stops.iter().zip(seconds) {
        let entry = out.entry(stop).or_insert(f64::INFINITY);
        *entry = f64::min(*entry, walk);
    }
    out
}

/// A turnaround is possible only when a ridden segment crosses a source-trip
/// boundary. Ordinary rides need no corridor walk expansion or access maps.
fn crosses_continuation(links: &Links, journey: &TimetableMatrixJourney) -> bool {
    journey.legs.iter().any(|leg| {
        let (Some(trip), Some(board), Some(alight)) =
            (leg.trip, leg.board_sequence, leg.alight_sequence)
        else {
            return false;
        };
        links.get(&trip).is_some_and(|parts| {
            parts.iter().any(|part| {
                let boundary = f64::from(part.first);
                boundary > board && boundary <= alight
            })
        })
    })
}

/// Board a linked ride where the vehicle passes again after a continuation
/// boundary: at the boarding stop itself, or, for the first ride, at a stop
/// the origin reaches by walking in time. Arrival and boardings are
/// unchanged; the rider waits or walks instead of riding the loop. The same
/// stop wins over a new walk, then the shortest walk, then the latest pass.
pub(super) fn board_last_pass(
    kernel: &TimetableKernel,
    links: &Links,
    input: &TimetableMatrixQueryInput,
    journey: &mut TimetableMatrixJourney,
) -> Result<()> {
    if !crosses_continuation(links, journey) {
        return Ok(());
    }
    let access = minimum_by_stop(&input.origin_stops, &input.origin_walk_seconds);
    let mut i = 0;
    while i < journey.legs.len() {
        let leg = &journey.legs[i];
        let first_ride = journey.legs[..i].iter().all(|l| l.trip.is_none());
        let (Some(trip), Some(board), Some(alight), Some(stop)) = (
            leg.trip,
            leg.board_sequence,
            leg.alight_sequence,
            leg.from_stop,
        ) else {
            i += 1;
            continue;
        };
        i += 1;
        let Some(parts) = links.get(&trip) else {
            continue;
        };
        if !first_ride && kernel.boarding_needs_transfer_context(stop) {
            continue;
        }
        // Only source trips after the one boarded follow a boundary.
        let mut boarded = false;
        // (walk seconds, -sequence): ordered by the preference above.
        let mut best: Option<(f64, f64, u32)> = None;
        for part in parts {
            let first = f64::from(part.first);
            if first > alight {
                break;
            }
            if boarded {
                for segment in
                    kernel.ride_segments(trip, part.first, part.last().min(alight as u32))
                {
                    let sequence = f64::from(segment.sequence);
                    let at = segment.from;
                    let walk = if at == stop {
                        Some(-1.)
                    } else if first_ride {
                        access.get(&at).copied().filter(|&walk| {
                            journey.departure + walk <= f64::from(segment.departure)
                        })
                    } else {
                        None
                    };
                    let Some(walk) = walk else {
                        continue;
                    };
                    if sequence <= alight
                        && kernel.ride_can_board(trip, sequence)
                        && best.is_none_or(|(w, s, _)| (walk, -sequence) < (w, s))
                    {
                        best = Some((walk, -sequence, at));
                    }
                }
            }
            boarded |= first <= board && board < first + f64::from(part.len);
        }
        let Some((walk, sequence, at)) = best else {
            continue;
        };
        let sequence = -sequence;
        let departure = kernel.ride_departure(trip, sequence)?;
        let mut ride = i - 1;
        if walk >= 0. {
            // The new access walk replaces every walk before the first ride.
            let before: f64 = journey.legs[..ride]
                .iter()
                .map(|l| l.arrival - l.departure)
                .sum();
            journey.walking_seconds += walk - before;
            journey.legs.splice(
                ..ride,
                [TimetableMatrixLeg {
                    in_seat_seconds: None,
                    kind: "walk".into(),
                    from_stop: None,
                    to_stop: Some(at),
                    trip: None,
                    board_sequence: None,
                    alight_sequence: None,
                    departure: journey.departure,
                    arrival: journey.departure + walk,
                }],
            );
            ride = 1;
            i = 2;
        }
        let leg = &mut journey.legs[ride];
        journey.ride_seconds -= departure - leg.departure;
        leg.from_stop = Some(at);
        leg.board_sequence = Some(sequence);
        leg.departure = departure;
        journey.waiting_seconds =
            (journey.arrival - journey.departure - journey.walking_seconds - journey.ride_seconds)
                .max(0.);
    }
    Ok(())
}

/// Leave a returning vehicle before its turnaround when a permitted walk
/// reaches the same onward boarding sooner. Walking ties alone can otherwise
/// select an entire out-and-back run to save a few seconds crossing the road.
/// Keep the certified onward trip, final arrival and boarding count. Only a
/// return to the earlier corridor qualifies, and any extra walking must cost
/// less time than the ride removed. Conditional transfers retain their exact
/// certified incoming trip and anchor instead of guessing their permissions.
pub(super) fn alight_before_return(
    kernel: &TimetableKernel,
    links: &Links,
    journey: &mut TimetableMatrixJourney,
) {
    if links.is_empty() {
        return;
    }
    let mut i = 0;
    while i < journey.legs.len() {
        let leg = &journey.legs[i];
        let (Some(trip), Some(board), Some(alight), Some(old_stop)) = (
            leg.trip,
            leg.board_sequence,
            leg.alight_sequence,
            leg.to_stop,
        ) else {
            i += 1;
            continue;
        };
        let Some(parts) = links.get(&trip) else {
            i += 1;
            continue;
        };
        let boundaries: Vec<_> = parts
            .iter()
            .filter(|p| f64::from(p.first) > board && f64::from(p.first) <= alight)
            .map(|p| (f64::from(p.first) - board) as usize)
            .collect();
        let Some(&last_boundary) = boundaries.last() else {
            i += 1;
            continue;
        };
        let Some(next) = (i + 1..journey.legs.len()).find(|&n| journey.legs[n].trip.is_some())
        else {
            i += 1;
            continue;
        };
        let Some(target) = journey.legs[next]
            .from_stop
            .filter(|&s| !kernel.boarding_needs_transfer_context(s))
        else {
            i += 1;
            continue;
        };
        let walks = &journey.legs[i + 1..next];
        if walks.iter().any(|l| l.kind != "walk") {
            i += 1;
            continue;
        }
        let old_walk: f64 = walks.iter().map(|l| l.arrival - l.departure).sum();
        let ready = walks.last().map_or(leg.arrival, |l| l.arrival);
        let deadline =
            journey.legs[next].departure - f64::from(kernel.minimum_transfer_buffer_seconds());
        let visits = kernel.ride_visits(trip, board, alight);
        // Arrival at the turnaround, before its layover. Reaching the old
        // alighting stop before this time proves the vehicle returns to a
        // corridor already available to this rider.
        let mut best: Option<(f64, f64, usize, u32)> = None;
        for (v, visit) in visits.iter().enumerate().take(last_boundary).skip(1) {
            if !visit.leave {
                continue;
            }
            let mut return_walk = (visit.stop == old_stop).then_some(0.);
            let mut onward_walk = (visit.stop == target).then_some(0.);
            for (to, seconds) in kernel.transfer_walks(visit.stop) {
                let seconds = f64::from(seconds);
                if to == old_stop {
                    return_walk = Some(return_walk.map_or(seconds, |w| w.min(seconds)));
                }
                if to == target {
                    onward_walk = Some(onward_walk.map_or(seconds, |w| w.min(seconds)));
                }
            }
            let (Some(back), Some(walk)) = (return_walk, onward_walk) else {
                continue;
            };
            let at = visit.time + walk;
            let returns = boundaries.iter().any(|&b| {
                b > v
                    && visits
                        .get(b)
                        .is_some_and(|turnaround| visit.time + back <= turnaround.time)
            });
            if !returns
                || at > deadline
                || at >= ready
                || walk - old_walk >= leg.arrival - visit.time
            {
                continue;
            }
            let candidate = (walk, visit.time, v, visit.stop);
            if best.is_none_or(|b| candidate < b) {
                best = Some(candidate);
            }
        }
        if let Some((walk, arrival, v, stop)) = best {
            let leg = &mut journey.legs[i];
            journey.ride_seconds -= leg.arrival - arrival;
            journey.walking_seconds += walk - old_walk;
            leg.to_stop = Some(stop);
            // Linked-run segments are numbered consecutively; visit v is
            // the arrival of segment board + v - 1.
            leg.alight_sequence = Some(board + v as f64 - 1.);
            leg.arrival = arrival;
            journey.legs.splice(
                i + 1..next,
                [TimetableMatrixLeg {
                    kind: "walk".into(),
                    from_stop: Some(stop),
                    to_stop: Some(target),
                    trip: None,
                    board_sequence: None,
                    alight_sequence: None,
                    departure: arrival,
                    arrival: arrival + walk,
                    in_seat_seconds: None,
                }],
            );
            journey.waiting_seconds = (journey.arrival
                - journey.departure
                - journey.walking_seconds
                - journey.ride_seconds)
                .max(0.);
        }
        i += 1;
    }
}

/// Returns how many seconds later a start could be and still simplify the
/// same journey alike. It must catch the vehicle the search boarded, and the
/// last pass if that takes a longer walk. The other changes follow the first
/// boarding, and never make it earlier.
pub(super) fn simplify(
    t: &Timetable,
    input: &TimetableMatrixQueryInput,
    journey: &mut TimetableMatrixJourney,
) -> Result<f64> {
    let found = catch_seconds(journey);
    board_last_pass(&t.kernel, &t.links, input, journey)?;
    let last_pass = catch_seconds(journey);
    alight_before_return(&t.kernel, &t.links, journey);
    super::shared_legs::depart_later(t, journey)?;
    Ok(found.min(last_pass))
}

/// How many seconds later a journey could start and still make its first
/// boarding. A start that only just makes it counts as too late, so rounding
/// never decides. Infinite without a ride.
fn catch_seconds(journey: &TimetableMatrixJourney) -> f64 {
    const MARGIN_SECONDS: f64 = 1e-4;
    let Some(first) = journey.legs.iter().position(|leg| leg.trip.is_some()) else {
        return f64::INFINITY;
    };
    let ready = first
        .checked_sub(1)
        .map_or(journey.departure, |i| journey.legs[i].arrival);
    (journey.legs[first].departure - ready - MARGIN_SECONDS).max(0.)
}

/// The same vehicles from a start `seconds` later.
fn started_later(journey: &TimetableMatrixJourney, seconds: f64) -> TimetableMatrixJourney {
    let mut later = journey.clone();
    later.departure += seconds;
    for leg in later.legs.iter_mut().take_while(|leg| leg.trip.is_none()) {
        leg.departure += seconds;
        leg.arrival += seconds;
    }
    later
}

/// Whether `journey` stays aboard through a turnaround and returns to its own
/// corridor; see the module documentation.
pub(super) fn detours(
    kernel: &TimetableKernel,
    links: &Links,
    input: &TimetableMatrixQueryInput,
    journey: &TimetableMatrixJourney,
) -> bool {
    if !crosses_continuation(links, journey) {
        return false;
    }
    let access = minimum_by_stop(&input.origin_stops, &input.origin_walk_seconds);
    let egress = minimum_by_stop(&input.destination_stops, &input.destination_walk_seconds);
    let mut reach = Reach {
        kernel,
        buffer: f64::from(kernel.minimum_transfer_buffer_seconds()),
        earliest: HashMap::new(),
    };
    for leg in &journey.legs {
        let (Some(trip), Some(board), Some(alight)) =
            (leg.trip, leg.board_sequence, leg.alight_sequence)
        else {
            for (stop, time) in [(leg.from_stop, leg.departure), (leg.to_stop, leg.arrival)] {
                if let Some(stop) = stop {
                    reach.visit(stop, time);
                }
            }
            continue;
        };
        let pieces = ride_pieces(kernel, links, trip, board, alight);
        for (k, calls) in pieces.iter().enumerate() {
            if k > 0 {
                // The boundary stop itself is where staying aboard begins.
                // Reaching a later stop sooner only helps where the rider may
                // board there, or where the ride ends anyway.
                for v in calls[1..].iter().filter(|v| v.board) {
                    let from_origin = access
                        .get(&v.stop)
                        .is_some_and(|&walk| journey.departure + walk <= v.time);
                    if reach.reached_by(v.stop, v.time) || from_origin {
                        return true;
                    }
                }
            }
            // The rider is at the boarding stop, and may leave only where the
            // vehicle lets passengers off.
            let present = |i: usize, v: &RideVisit| v.leave || (k == 0 && i == 0);
            if k + 1 < pieces.len() {
                if calls.iter().enumerate().any(|(i, v)| {
                    present(i, v)
                        && egress
                            .get(&v.stop)
                            .is_some_and(|&walk| v.time + walk <= journey.arrival)
                }) {
                    return true;
                }
                let (boundary, before) = calls.split_last().unwrap();
                for (i, v) in before.iter().enumerate() {
                    if present(i, v) {
                        reach.visit(v.stop, v.time);
                    }
                }
                // Walking on from the boundary is not a return to the corridor.
                if boundary.leave {
                    reach.put(boundary.stop, boundary.time + reach.buffer);
                }
            } else {
                for (i, v) in calls.iter().enumerate() {
                    if present(i, v) {
                        reach.visit(v.stop, v.time);
                    }
                }
            }
        }
    }
    false
}

/// Alternatives without turnaround detours, each boarded on its last pass.
pub(super) fn settle(
    t: &Timetable,
    input: &TimetableMatrixQueryInput,
    journeys: &mut Vec<TimetableMatrixJourney>,
) -> Result<()> {
    settle_while_caught(t, input, journeys, &mut 0.)
}

/// `settle`, lowering `catch` to how many seconds later a start could be and
/// still settle the same journeys alike.
pub(super) fn settle_while_caught(
    t: &Timetable,
    input: &TimetableMatrixQueryInput,
    journeys: &mut Vec<TimetableMatrixJourney>,
    catch: &mut f64,
) -> Result<()> {
    for journey in journeys.iter_mut() {
        *catch = catch.min(simplify(t, input, journey)?);
    }
    drop_detours(&t.kernel, &t.links, input, journeys, catch);
    Ok(())
}

/// A later start reaches no stop sooner, so waiting never makes a detour. It
/// can end one, when the walk that proved it no longer catches the vehicle,
/// and the journey is then a real choice again: `catch` falls to zero unless
/// every dropped detour is still one at that start.
fn drop_detours(
    kernel: &TimetableKernel,
    links: &Links,
    input: &TimetableMatrixQueryInput,
    journeys: &mut Vec<TimetableMatrixJourney>,
    catch: &mut f64,
) {
    journeys.retain(|journey| {
        if !detours(kernel, links, input, journey) {
            return true;
        }
        if *catch > 0. && !detours(kernel, links, input, &started_later(journey, *catch)) {
            *catch = 0.;
        }
        false
    });
}

#[cfg(test)]
mod tests {
    use super::super::linked_trips::Part;
    use super::*;
    use crate::TimetableKernelInput;

    /// One vehicle runs `stops` as a single linked run: the first two
    /// segments are the outbound source trip, the last two the inbound one,
    /// after a ten-second layover at the turnaround.
    fn block(stops: [u32; 5], walks: &[(u32, u32, u32)]) -> (TimetableKernel, Links) {
        block_with(stops, walks, [1; 4])
    }

    /// `block` where `alight[i]` permits leaving at the end of segment `i`.
    fn block_with(
        stops: [u32; 5],
        walks: &[(u32, u32, u32)],
        alight: [u8; 4],
    ) -> (TimetableKernel, Links) {
        let departures = [10, 20, 40, 50];
        let arrivals = [20, 30, 50, 60];
        let stop_count = 6;
        let mut departure_offset = vec![0u32];
        let mut departure_order = vec![];
        for stop in 0..stop_count {
            for (segment, &from) in stops[..4].iter().enumerate() {
                if from == stop {
                    departure_order.push(segment as u32);
                }
            }
            departure_offset.push(departure_order.len() as u32);
        }
        let mut transfer_offset = vec![0u32];
        let (mut transfer_to, mut transfer_duration) = (vec![], vec![]);
        for stop in 0..stop_count {
            for &(from, to, seconds) in walks {
                if from == stop {
                    transfer_to.push(to);
                    transfer_duration.push(seconds);
                }
            }
            transfer_offset.push(transfer_to.len() as u32);
        }
        let kernel = TimetableKernel::new(TimetableKernelInput {
            stop_count,
            run_count: 1,
            departure_seconds: departures.to_vec().into(),
            arrival_seconds: arrivals.to_vec().into(),
            from_stop: stops[..4].to_vec().into(),
            to_stop: stops[1..].to_vec().into(),
            sequence: vec![0, 1, 2, 3].into(),
            segment_trip: vec![0; 4].into(),
            segment_run: vec![0; 4].into(),
            continuity_break: vec![1, 0, 0, 0].into(),
            can_board: vec![1; 4].into(),
            can_alight: alight.to_vec().into(),
            trip_start: vec![0, 4].into(),
            departure_offset: departure_offset.into(),
            departure_order: departure_order.into(),
            transfer_offset: transfer_offset.into(),
            transfer_to: transfer_to.into(),
            transfer_duration: transfer_duration.into(),
            forbidden_same_stop: vec![0; stop_count as usize].into(),
            same_stop_transfer_minimum: None,
            minimum_transfer_buffer_seconds: None,
        })
        .unwrap();
        let part = |first: u32| Part::consecutive(first / 2 + 1, first, 2, 1);
        (
            kernel,
            Links::new(HashMap::from([(0, vec![part(0), part(2)])]), vec![]),
        )
    }

    fn input(origin: u32, destination: u32) -> TimetableMatrixQueryInput {
        TimetableMatrixQueryInput {
            origin_offsets: vec![0, 1],
            origin_stops: vec![origin],
            origin_walk_seconds: vec![0.],
            allow_pre_ride_transfers: vec![false],
            destination_offsets: vec![0, 1],
            destination_stops: vec![destination],
            destination_walk_seconds: vec![0.],
            allow_post_ride_transfers: Some(vec![false]),
            departure: 0.,
            horizon: 100.,
            arrive_by: false,
            maximum_boardings: None,
            include_journeys: Some(true),
        }
    }

    fn ride(from: u32, to: u32, board: f64, departure: f64) -> TimetableMatrixJourney {
        let walk = |from: Option<u32>, to: Option<u32>, at: f64| TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: "walk".into(),
            from_stop: from,
            to_stop: to,
            trip: None,
            board_sequence: None,
            alight_sequence: None,
            departure: at,
            arrival: at,
        };
        TimetableMatrixJourney {
            departure: 0.,
            arrival: 60.,
            boardings: 1,
            walking_seconds: 0.,
            ride_seconds: 60. - departure,
            waiting_seconds: departure,
            legs: vec![
                walk(None, Some(from), 0.),
                TimetableMatrixLeg {
                    in_seat_seconds: None,
                    kind: "ride".into(),
                    from_stop: Some(from),
                    to_stop: Some(to),
                    trip: Some(0),
                    board_sequence: Some(board),
                    alight_sequence: Some(3.),
                    departure,
                    arrival: 60.,
                },
                walk(Some(to), None, 60.),
            ],
        }
    }

    #[test]
    fn parts_read_their_segments_from_the_run() {
        let (kernel, links) = block([0, 1, 2, 3, 4], &[]);
        let inbound = links[&0][1];
        let segments: Vec<_> = kernel
            .ride_segments(0, inbound.first, inbound.last())
            .map(|s| (s.sequence, s.from, s.to, s.departure, s.arrival))
            .collect();
        assert_eq!(segments, [(2, 2, 3, 40, 50), (3, 3, 4, 50, 60)]);
        assert_eq!(kernel.ride_segments(1, 0, 3).count(), 0);
    }

    #[test]
    fn returning_past_an_opposite_stop_is_a_detour() {
        // 0 -> 1 -> turnaround 2 -> 3 (across the street from 1) -> 4.
        let (kernel, links) = block([0, 1, 2, 3, 4], &[(1, 3, 20)]);
        assert!(detours(&kernel, &links, &input(0, 4), &ride(0, 4, 0., 10.)));
        // Without the walk, staying aboard is how the rider reaches stop 3.
        let (kernel, links) = block([0, 1, 2, 3, 4], &[]);
        assert!(!detours(
            &kernel,
            &links,
            &input(0, 4),
            &ride(0, 4, 0., 10.)
        ));
    }

    #[test]
    fn leaving_and_reboarding_at_the_same_stop_needs_the_transfer_buffer() {
        // Stop 1 is reached at 20 and again at 50. Staying aboard remains
        // necessary when the requested transfer buffer exceeds that gap.
        let (mut kernel, links) = block([0, 1, 2, 1, 4], &[]);
        let query = input(0, 4);
        let journey = ride(0, 4, 0., 10.);
        kernel.set_minimum_transfer_buffer_seconds(31);
        assert!(!detours(&kernel, &links, &query, &journey));
        kernel.set_minimum_transfer_buffer_seconds(30);
        assert!(detours(&kernel, &links, &query, &journey));
    }

    #[test]
    fn a_stop_without_drop_off_is_not_a_place_the_rider_was() {
        // Riders may not leave at stop 1, so they cannot walk across to 3.
        let (kernel, links) = block_with([0, 1, 2, 3, 4], &[(1, 3, 20)], [0, 1, 1, 1]);
        assert!(!detours(
            &kernel,
            &links,
            &input(0, 4),
            &ride(0, 4, 0., 10.)
        ));
        // The same restriction applies at the continuation boundary.
        let (kernel, links) = block_with([0, 1, 2, 2, 4], &[], [1, 0, 1, 1]);
        assert!(!detours(
            &kernel,
            &links,
            &input(0, 4),
            &ride(0, 4, 0., 10.)
        ));
    }

    #[test]
    fn leaving_before_the_turnaround_reaches_the_destination_no_later() {
        // Stop 1 is a destination stop: the overshoot through 2 adds nothing.
        let (kernel, links) = block([0, 1, 2, 3, 4], &[]);
        let mut journey_input = input(0, 4);
        journey_input.destination_stops = vec![4, 1];
        journey_input.destination_walk_seconds = vec![0., 30.];
        journey_input.destination_offsets = vec![0, 2];
        assert!(detours(
            &kernel,
            &links,
            &journey_input,
            &ride(0, 4, 0., 10.)
        ));
    }

    #[test]
    fn a_return_through_the_boarding_stop_boards_on_that_pass() {
        // 0 -> 1 -> turnaround 2 -> back through 0 -> 4.
        let (kernel, links) = block([0, 1, 2, 0, 4], &[]);
        let mut journey = ride(0, 4, 0., 10.);
        board_last_pass(&kernel, &links, &input(0, 4), &mut journey).unwrap();
        let leg = &journey.legs[1];
        assert_eq!((leg.board_sequence, leg.departure), (Some(3.), 50.));
        assert_eq!((journey.ride_seconds, journey.waiting_seconds), (10., 50.));
        assert!(!detours(&kernel, &links, &input(0, 4), &journey));
    }

    #[test]
    fn a_forward_continuation_is_kept() {
        let (kernel, links) = block([0, 1, 2, 3, 4], &[(2, 3, 5)]);
        let mut journey = ride(0, 4, 0., 10.);
        board_last_pass(&kernel, &links, &input(0, 4), &mut journey).unwrap();
        assert_eq!(journey.legs[1].board_sequence, Some(0.));
        assert!(!detours(&kernel, &links, &input(0, 4), &journey));
    }

    #[test]
    fn a_journey_can_start_later_until_its_first_vehicle_leaves() {
        let leg = |kind: &str, departure, arrival| TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: kind.into(),
            from_stop: None,
            to_stop: None,
            trip: (kind == "ride").then_some(0),
            board_sequence: None,
            alight_sequence: None,
            departure,
            arrival,
        };
        let journey = |legs: Vec<TimetableMatrixLeg>| TimetableMatrixJourney {
            departure: 1000.,
            arrival: 2000.,
            boardings: 1,
            walking_seconds: 0.,
            ride_seconds: 0.,
            waiting_seconds: 0.,
            legs,
        };
        let whole = |j| catch_seconds(&j).floor();
        let access = [leg("walk", 1000., 1090.), leg("walk", 1090., 1100.)];
        let ride = |departure| leg("ride", departure, 1900.);
        let walked = |departure| {
            let [a, b] = access.clone();
            journey(vec![a, b, ride(departure), ride(1950.)])
        };
        assert_eq!(whole(walked(1220.5)), 120.);
        // Exactly two minutes later the vehicle is only just made.
        assert_eq!(whole(walked(1220.)), 119.);
        assert_eq!(whole(walked(1100.)), 0.);
        assert_eq!(whole(journey(vec![ride(1061.)])), 60.);
        assert_eq!(whole(journey(access.to_vec())), f64::INFINITY);
    }

    #[test]
    fn a_later_start_must_still_reach_the_last_pass() {
        // The origin also reaches stop 3 on foot, 45 seconds away. The vehicle
        // leaves stop 0 at 10 and stop 3, after its turnaround, at 50.
        let (kernel, links) = block([0, 1, 2, 3, 4], &[]);
        let mut query = input(0, 4);
        query.origin_stops = vec![0, 3];
        query.origin_walk_seconds = vec![0., 45.];
        query.origin_offsets = vec![0, 2];
        let mut journey = ride(0, 4, 0., 10.);
        assert_eq!(catch_seconds(&journey).floor(), 9.);
        board_last_pass(&kernel, &links, &query, &mut journey).unwrap();
        assert_eq!(journey.legs[1].from_stop, Some(3));
        assert_eq!(catch_seconds(&journey).floor(), 4.);
        // Riding round from stop 0 is a detour only while that walk is in time.
        for (later, catch) in [(4., 4.), (9., 0.)] {
            let mut journeys = vec![ride(0, 4, 0., 10.)];
            let mut bound = later;
            drop_detours(&kernel, &links, &query, &mut journeys, &mut bound);
            assert!(journeys.is_empty());
            assert_eq!(bound, catch);
        }
    }

    fn connecting_journey() -> TimetableMatrixJourney {
        let mut j = ride(0, 4, 0., 10.);
        j.legs[2].to_stop = Some(5);
        j.legs[2].arrival = 65.;
        let mut onward = j.legs[1].clone();
        onward.trip = Some(1);
        onward.from_stop = Some(5);
        onward.to_stop = Some(0);
        onward.departure = 90.;
        onward.arrival = 100.;
        j.legs.push(onward);
        j.arrival = 100.;
        j.boardings = 2;
        j.ride_seconds = 60.;
        j.walking_seconds = 5.;
        j.waiting_seconds = 35.;
        j
    }

    #[test]
    fn leave_before_returning_to_an_onward_connection() {
        let (kernel, links) = block([0, 1, 2, 3, 4], &[(1, 4, 10), (1, 5, 8), (4, 5, 5)]);
        let mut j = connecting_journey();
        alight_before_return(&kernel, &links, &mut j);
        assert_eq!(
            (
                j.legs[1].to_stop,
                j.legs[1].alight_sequence,
                j.legs[1].arrival
            ),
            (Some(1), Some(0.), 20.)
        );
        assert_eq!(
            (
                j.legs[2].from_stop,
                j.legs[2].to_stop,
                j.legs[2].departure,
                j.legs[2].arrival
            ),
            (Some(1), Some(5), 20., 28.)
        );
        assert_eq!(
            (
                j.arrival,
                j.boardings,
                j.walking_seconds,
                j.ride_seconds,
                j.waiting_seconds
            ),
            (100., 2, 8., 20., 72.)
        );
        let once = serde_json::to_value(&j).unwrap();
        alight_before_return(&kernel, &links, &mut j);
        assert_eq!(serde_json::to_value(j).unwrap(), once);
    }

    #[test]
    fn return_shortcut_requires_drop_off_and_a_permitted_onward_walk() {
        for (walks, alight) in [
            (vec![(1, 4, 10)], [1; 4]),                  // no onward transfer path
            (vec![(1, 4, 10), (1, 5, 8)], [0, 1, 1, 1]), // cannot get off
            (vec![(1, 5, 8)], [1; 4]),                   // onward progress, not a return
            (vec![(1, 4, 10), (1, 5, 50)], [1; 4]),      // walking costs more than the loop
        ] {
            let (kernel, links) = block_with([0, 1, 2, 3, 4], &walks, alight);
            let mut j = connecting_journey();
            let original = serde_json::to_value(&j).unwrap();
            alight_before_return(&kernel, &links, &mut j);
            assert_eq!(serde_json::to_value(j).unwrap(), original);
        }
    }

    #[test]
    fn return_shortcut_respects_connection_buffer() {
        let (mut kernel, links) = block([0, 1, 2, 3, 4], &[(1, 4, 10), (1, 5, 8)]);
        kernel.set_minimum_transfer_buffer_seconds(63);
        let mut j = connecting_journey();
        alight_before_return(&kernel, &links, &mut j);
        assert_eq!(j.legs[1].to_stop, Some(4));
        kernel.set_minimum_transfer_buffer_seconds(62);
        alight_before_return(&kernel, &links, &mut j);
        assert_eq!(j.legs[1].to_stop, Some(1));
    }
}
