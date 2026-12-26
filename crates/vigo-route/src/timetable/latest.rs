//! The latest departure that still arrives in time, searched over the
//! timetable's lines from the destination back. The mirror of the bound in
//! `lines`: each round adds one ride before those already taken.
use super::arrays::Array;
use super::lines::{Lines, RidesBack};
use super::*;

/// The latest departure within `cap` rides, if any, with the fewest rides it
/// takes, and the work to find it.
/// Times are kept one second later than they are, so that zero is never.
pub(super) fn latest_departure(
    lines: &Lines,
    k: &TimetableKernel,
    q: &TimetableArriveByQueryInput,
    cap: usize,
) -> (Option<(f64, u32)>, u32) {
    // Nothing before the first ride to leave an origin can matter.
    let first = earliest_boardable_departure(
        &k.departure_offset,
        &k.departure_events,
        &q.origin_stops,
        &q.origin_walk_seconds,
        q.earliest,
    );
    if first > q.deadline {
        return (None, 0);
    }
    let n = k.stop_count;
    let mut access = Array::filled(n, f64::INFINITY);
    let mut nearest = f64::INFINITY;
    for (&stop, &walk) in q.origin_stops.iter().zip(&q.origin_walk_seconds) {
        let offset = &mut access[stop as usize];
        *offset = offset.min(walk);
        nearest = nearest.min(walk);
    }
    let mut until = Array::filled(n, 0_u32);
    let mut active = Vec::new();
    for (&stop, &walk) in q.destination_stops.iter().zip(&q.destination_walk_seconds) {
        let deadline = q.deadline - walk;
        if deadline >= q.earliest {
            let time = deadline.min(f64::from(EXIT_TIME_MASK)) as u32;
            raise(&mut until, &mut active, stop as usize, time + 1);
        }
    }
    let mut best = f64::NEG_INFINITY;
    let mut boardings = 0;
    // Rides that leave before this cannot improve the departure.
    let floor = |best: f64| (best.max(q.earliest) + nearest).max(first).floor() as u32;
    let mut rides = RidesBack::new(lines, &k.calls);
    // The first ride must leave an origin.
    let first_rides = |rides: &RidesBack, best: f64| {
        let stops = q.origin_stops.iter().zip(&q.origin_walk_seconds);
        let stops = stops.map(|(&s, &walk)| (s, (best.max(q.earliest) + walk).floor() as u32));
        rides.leading_out(stops, q.deadline.min(f64::from(EXIT_TIME_MASK)) as u32)
    };
    let mut part = (cap == 1).then(|| first_rides(&rides, best));
    let mut boarded = Array::filled(n, 0_u32);
    let mut seen_boarded = Array::filled(n, 0_u32);
    let mut seen_until = Array::filled(n, 0_u32);
    seen_until.copy_from_slice(&until);
    for round in 1..=cap {
        if active.is_empty() {
            break;
        }
        for &stop in &active {
            rides.alight(stop, until[stop], floor(best), part.as_ref());
        }
        let mut changed = Vec::new();
        rides.ride(&until, floor(best), part.as_ref(), |stop, departure| {
            let stop = stop as usize;
            let candidate = f64::from(departure) - access[stop];
            if candidate > best && candidate >= q.earliest {
                best = candidate;
                boardings = round as u32;
            }
            if round < cap && departure >= seen_boarded[stop] {
                seen_boarded[stop] = departure + 1;
                raise(&mut boarded, &mut changed, stop, departure + 1);
            }
            floor(best)
        });
        for stop in active.drain(..) {
            until[stop] = 0;
        }
        if round == cap {
            break;
        }
        let floor = floor(best);
        // Being at a stop no later than with fewer rides ahead is no gain.
        let mut offer = |stop: usize, time: u32| {
            if time > floor && time > seen_until[stop] {
                seen_until[stop] = time;
                raise(&mut until, &mut active, stop, time);
            }
        };
        if round + 1 == cap {
            let first = first_rides(&rides, best);
            let mut visited = Array::filled(n, false);
            rides.exits_in(&first, |stop| {
                if !std::mem::replace(&mut visited[stop as usize], true) {
                    offer(stop as usize, pull(k, &boarded, stop as usize));
                }
            });
            part = Some(first);
        } else {
            push(k, &boarded, &changed, &mut offer);
        }
        for &stop in &changed {
            boarded[stop] = 0;
        }
    }
    let latest = (best >= q.earliest).then_some((best, boardings));
    (latest, rides.scans.min(u64::from(u32::MAX)) as u32)
}

fn raise(times: &mut [u32], active: &mut Vec<usize>, stop: usize, time: u32) {
    if time > times[stop] {
        if times[stop] == 0 {
            active.push(stop);
        }
        times[stop] = time;
    }
}

/// Until when a rider may arrive at each stop to change to a ride found.
fn push(
    k: &TimetableKernel,
    boarded: &[u32],
    changed: &[usize],
    offer: &mut impl FnMut(usize, u32),
) {
    for &stop in changed {
        let time = boarded[stop].saturating_sub(k.minimum_transfer_buffer_seconds);
        if k.forbidden_same_stop[stop] == 0 {
            offer(
                stop,
                time.saturating_sub(k.same_stop_transfer_minimum[stop]),
            );
        }
        let edges =
            k.reverse_transfer_offset[stop] as usize..k.reverse_transfer_offset[stop + 1] as usize;
        for edge in &k.reverse_transfer_edges[edges] {
            offer(edge.stop(), time.saturating_sub(edge.duration()));
        }
    }
}

/// As `push`, for one stop.
fn pull(k: &TimetableKernel, boarded: &[u32], stop: usize) -> u32 {
    let mut time = if k.forbidden_same_stop[stop] == 0 {
        boarded[stop].saturating_sub(k.same_stop_transfer_minimum[stop])
    } else {
        0
    };
    let edges = k.transfer_offset[stop] as usize..k.transfer_offset[stop + 1] as usize;
    for edge in &k.transfer_edges[edges] {
        time = time.max(boarded[edge.stop()].saturating_sub(edge.duration()));
    }
    time.saturating_sub(k.minimum_transfer_buffer_seconds)
}
