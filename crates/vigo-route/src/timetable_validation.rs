use crate::timetable::TimetableKernelInput;

pub(crate) fn kernel_input_is_valid(
    input: &TimetableKernelInput,
    scan_run_mask: u32,
    exit_time_mask: u32,
    derive_departures: bool,
) -> bool {
    let stop_count = input.stop_count as usize;
    let run_count = input.run_count as usize;
    let segment_count = input.departure_seconds.len();
    let departures_valid = || {
        if derive_departures {
            input.departure_offset.is_empty() && input.departure_order.is_empty()
        } else {
            departure_index_is_valid(
                stop_count,
                segment_count,
                &input.departure_offset,
                &input.departure_order,
                &input.from_stop,
                &input.departure_seconds,
                &input.can_board,
            )
        }
    };
    stop_count != 0
        // An exact service date (or a fully canceled realtime snapshot) may
        // have no runs. Keep the stop/transfer domain for walking and overlays.
        && (run_count == 0) == (segment_count == 0)
        && run_count <= scan_run_mask as usize
        && segment_count <= i32::MAX as usize
        && input.arrival_seconds.len() == segment_count
        && input.from_stop.len() == segment_count
        && input.to_stop.len() == segment_count
        && input.sequence.len() == segment_count
        && input.segment_trip.len() == segment_count
        && input.segment_run.len() == segment_count
        && input.continuity_break.len() == segment_count
        && input.can_board.len() == segment_count
        && input.can_alight.len() == segment_count
        && input.forbidden_same_stop.len() == stop_count
        && input
            .same_stop_transfer_minimum
            .as_ref()
            .is_none_or(|values| values.len() == stop_count)
        && all_below(&input.from_stop, stop_count)
        && all_below(&input.to_stop, stop_count)
        && all_below(&input.segment_run, run_count)
        && all_below(&input.departure_seconds, exit_time_mask as usize + 1)
        && all_below(&input.arrival_seconds, exit_time_mask as usize + 1)
        && segment_values_are_valid(
            &input.departure_seconds,
            &input.arrival_seconds,
            &input.continuity_break,
            &input.can_board,
            &input.can_alight,
        )
        && trip_index_is_valid(segment_count, &input.trip_start, &input.segment_trip)
        && departures_valid()
        && transfer_index_is_valid(
            stop_count,
            &input.transfer_offset,
            &input.transfer_to,
            &input.transfer_duration,
        )
}

/// Reduce values rather than pointers. LLVM can vectorize the maximum
/// without keeping track of the address of the winning element.
fn all_below(values: &[u32], bound: usize) -> bool {
    values
        .iter()
        .copied()
        .max()
        .is_none_or(|max| (max as usize) < bound)
}

/// Whether every flag is 0 or 1.
fn all_binary(values: &[u8]) -> bool {
    values.iter().copied().max().is_none_or(|max| max <= 1)
}

fn segment_values_are_valid(
    departure_seconds: &[u32],
    arrival_seconds: &[u32],
    continuity_break: &[u8],
    can_board: &[u8],
    can_alight: &[u8],
) -> bool {
    departure_seconds
        .iter()
        .zip(arrival_seconds)
        .fold(true, |valid, (departure, arrival)| {
            valid & (arrival >= departure)
        })
        && all_binary(continuity_break)
        && all_binary(can_board)
        && all_binary(can_alight)
}

/// The ranges cover every segment. Exact equality to each range's trip
/// also proves the trip IDs are in bounds, including after cancellations.
fn trip_index_is_valid(segment_count: usize, trip_start: &[u32], segment_trip: &[u32]) -> bool {
    if segment_trip.len() != segment_count
        || trip_start.is_empty()
        || (segment_count > 0 && trip_start.len() < 2)
        || trip_start.first() != Some(&0)
        || trip_start.last().copied() != Some(segment_count as u32)
        || trip_start.windows(2).any(|range| range[0] > range[1])
    {
        return false;
    }
    for trip in 0..trip_start.len() - 1 {
        let start = trip_start[trip] as usize;
        let end = trip_start[trip + 1] as usize;
        if end > segment_count
            || segment_trip[start..end]
                .iter()
                .any(|segment_trip| *segment_trip as usize != trip)
        {
            return false;
        }
    }
    true
}

pub(crate) fn departure_index_is_valid(
    stop_count: usize,
    segment_count: usize,
    departure_offset: &[u32],
    departure_order: &[u32],
    from_stop: &[u32],
    departure_seconds: &[u32],
    can_board: &[u8],
) -> bool {
    let boardable_count = can_board.iter().filter(|value| **value == 1).count();
    if departure_offset.len() != stop_count.saturating_add(1)
        || can_board.len() != segment_count
        || departure_order.len() != boardable_count
        || departure_offset.first() != Some(&0)
        || departure_offset.last().copied() != Some(boardable_count as u32)
        || departure_offset.windows(2).any(|range| range[0] > range[1])
    {
        return false;
    }
    let mut seen = vec![false; segment_count];
    for stop in 0..stop_count {
        let start = departure_offset[stop] as usize;
        let end = departure_offset[stop + 1] as usize;
        if end > departure_order.len() {
            return false;
        }
        let mut prior_departure = None;
        for &segment in &departure_order[start..end] {
            let index = segment as usize;
            if index >= segment_count
                || seen[index]
                || from_stop[index] as usize != stop
                || can_board[index] != 1
                || prior_departure.is_some_and(|prior| prior > departure_seconds[index])
            {
                return false;
            }
            seen[index] = true;
            prior_departure = Some(departure_seconds[index]);
        }
    }
    seen.into_iter()
        .zip(can_board)
        .all(|(present, boardable)| present == (*boardable == 1))
}

pub(crate) fn transfer_index_is_valid(
    stop_count: usize,
    transfer_offset: &[u32],
    transfer_to: &[u32],
    transfer_duration: &[u32],
) -> bool {
    transfer_offset.len() == stop_count.saturating_add(1)
        && transfer_to.len() == transfer_duration.len()
        && transfer_offset.first() == Some(&0)
        && transfer_offset
            .last()
            .is_some_and(|&n| n as usize == transfer_to.len())
        && transfer_offset.windows(2).all(|range| range[0] <= range[1])
        && all_below(transfer_to, stop_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_service_slice_has_an_empty_trip_index_not_a_fabricated_trip() {
        assert!(trip_index_is_valid(0, &[0], &[]));
        assert!(trip_index_is_valid(0, &[0, 0, 0], &[])); // all original trips canceled
        assert!(!trip_index_is_valid(0, &[], &[]));
        assert!(!trip_index_is_valid(1, &[0], &[0]));
    }

    #[test]
    fn rejects_out_of_range_transfer_without_indexing_it() {
        assert!(!transfer_index_is_valid(2, &[0, 1, 1], &[u32::MAX], &[60]));
        assert!(!transfer_index_is_valid(2, &[0, 1, 1], &[2], &[60]));
    }

    #[test]
    fn rejects_invalid_times_and_each_nonbinary_flag() {
        assert!(!segment_values_are_valid(&[20], &[10], &[0], &[0], &[1]));
        assert!(!segment_values_are_valid(&[20], &[20], &[2], &[0], &[1]));
        assert!(!segment_values_are_valid(&[20], &[20], &[1], &[2], &[1]));
        assert!(!segment_values_are_valid(&[20], &[20], &[1], &[1], &[2]));
        assert!(segment_values_are_valid(&[20], &[20], &[0], &[1], &[0]));
    }

    #[test]
    fn column_bounds_include_unaligned_tails() {
        for n in [0, 1, 3, 4, 7, 8, 16, 33, 64, 129, 1031] {
            let mut ids = vec![1; n + 1];
            let mut flags = vec![1; n + 1];
            for bound in [0, 1, 2, u32::MAX as usize] {
                assert_eq!(all_below(&ids[1..], bound), n == 0 || bound > 1);
            }
            assert!(all_binary(&flags[1..]));
            for at in 1..=n {
                ids[at] = u32::MAX;
                flags[at] = 2;
                assert!(!all_below(&ids[1..], u32::MAX as usize));
                assert!(!all_binary(&flags[1..]));
                ids[at] = 1;
                flags[at] = 1;
            }
        }
    }

    #[test]
    fn rejects_non_monotonic_or_mismatched_trip_ranges() {
        assert!(!trip_index_is_valid(2, &[0, 2, 1], &[0, 0]));
        assert!(!trip_index_is_valid(2, &[0, 1, 2], &[0, 0]));
        assert!(trip_index_is_valid(2, &[0, 1, 2], &[0, 1]));
        assert!(trip_index_is_valid(2, &[0, 1, 1, 2], &[0, 2]));
        assert!(!trip_index_is_valid(2, &[0, 1, 1, 2], &[0, u32::MAX]));
        assert!(!trip_index_is_valid(2, &[0, 1, 1, 2], &[0]));
    }

    #[test]
    fn rejects_incomplete_duplicate_or_unsorted_departure_indexes() {
        assert!(!departure_index_is_valid(
            2,
            2,
            &[0, 2, 2],
            &[0, 0],
            &[0, 0],
            &[10, 20],
            &[1, 1],
        ));
        assert!(!departure_index_is_valid(
            2,
            2,
            &[0, 2, 2],
            &[1, 0],
            &[0, 0],
            &[10, 20],
            &[1, 1],
        ));
        assert!(departure_index_is_valid(
            2,
            2,
            &[0, 2, 2],
            &[0, 1],
            &[0, 0],
            &[10, 20],
            &[1, 1],
        ));
        assert!(departure_index_is_valid(
            2,
            3,
            &[0, 1, 2],
            &[0, 2],
            &[0, 0, 1],
            &[10, 15, 20],
            &[1, 0, 1],
        ));
    }
}
