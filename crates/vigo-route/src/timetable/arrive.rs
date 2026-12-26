use super::*;

/// The reverse search has two distinct deadlines at each stop. A rider
/// alighting here can still walk one transfer edge. A rider reaching the
/// stop by that edge can only board or finish. Keep these dense for the
/// point scan, separate from the layered many-to-one workspace.
pub(super) struct DeadlineBounds {
    // Last connection that can lead to a valid exit on each run. A
    // bridge is visited at its outgoing event but exits the prior segment.
    pub(super) through: Vec<i32>,
    pub(super) exit: Vec<f64>,
    pub(super) transfer: Vec<f64>,
}

impl DeadlineBounds {
    fn new(stops: usize, runs: usize) -> Self {
        Self {
            through: vec![NO_STATE; runs],
            exit: vec![f64::NEG_INFINITY; stops],
            transfer: vec![f64::NEG_INFINITY; stops],
        }
    }

    #[inline]
    fn offer_exit(
        &mut self,
        stop: usize,
        time: f64,
        earliest: f64,
        stats: &mut SearchStats,
    ) -> bool {
        if time < earliest || time <= self.exit[stop] {
            return false;
        }
        self.exit[stop] = time;
        stats.relaxed_stops = stats.relaxed_stops.saturating_add(1);
        true
    }

    /// Return whether the current bucket gained an immediately usable exit.
    #[inline]
    fn offer_transfer(
        &mut self,
        stop: usize,
        time: f64,
        earliest: f64,
        bucket: f64,
        edges: &[TransferEdge],
        stats: &mut SearchStats,
    ) -> bool {
        if time < earliest || time <= self.transfer[stop] {
            return false;
        }
        self.transfer[stop] = time;
        stats.explicit_transfer_checks = stats
            .explicit_transfer_checks
            .saturating_add(edges.len() as u32);
        let mut instant = false;
        for edge in edges {
            let exit = time - f64::from(edge.duration());
            if self.offer_exit(edge.stop(), exit, earliest, stats) {
                instant |= exit == bucket;
            }
        }
        instant
    }
}

/// A reverse scan and what followed from it, for a search that asks the same
/// again.
pub(super) struct KeptScan {
    input: TimetableArriveByQueryInput,
    transfer_buffer_seconds: u32,
    found: TimetableArriveByQueryResult,
    /// Until the witness is known.
    bounds: Option<DeadlineBounds>,
    witness: Option<TimetableQueryResult>,
}

impl KeptScan {
    fn answers(&self, input: &TimetableArriveByQueryInput, transfer_buffer_seconds: u32) -> bool {
        let of = |q: &TimetableArriveByQueryInput| {
            (
                q.earliest,
                q.deadline,
                q.allow_pre_ride_transfers,
                q.allow_post_ride_transfers,
                q.maximum_boardings,
            )
        };
        self.transfer_buffer_seconds == transfer_buffer_seconds
            && of(&self.input) == of(input)
            && self.input.origin_stops == input.origin_stops
            && self.input.origin_walk_seconds == input.origin_walk_seconds
            && self.input.destination_stops == input.destination_stops
            && self.input.destination_walk_seconds == input.destination_walk_seconds
    }
}

impl TimetableKernel {
    pub fn route_arrive_by_csa(
        &mut self,
        input: TimetableArriveByQueryInput,
    ) -> Result<TimetableArriveByQueryResult> {
        if input.maximum_boardings.is_none() {
            return self.arrive_by_scan(input, None);
        }
        let scan = self.reverse_scan(&input)?;
        let found = scan.found.clone();
        self.keep(scan);
        Ok(found)
    }

    /// Establish the latest departure and a feasible boarding bound for
    /// subsequent deadline rounds. The reverse mask belongs only to this
    /// request. Never use it for a later departure query or a wider window.
    pub fn arrive_by_bounds(
        &mut self,
        input: TimetableArriveByQueryInput,
    ) -> Result<(TimetableArriveByQueryResult, Option<TimetableQueryResult>)> {
        let mut scan = self.reverse_scan(&input)?;
        if scan.witness.is_none()
            && let Some(departure) = scan.found.latest_departure
        {
            scan.witness = Some(self.witness(input, departure, scan.bounds.take())?);
        }
        let answer = (scan.found.clone(), scan.witness.clone());
        self.keep(scan);
        Ok(answer)
    }

    fn witness(
        &mut self,
        input: TimetableArriveByQueryInput,
        departure: f64,
        bounds: Option<DeadlineBounds>,
    ) -> Result<TimetableQueryResult> {
        let query = TimetableQueryInput {
            origin_stops: input.origin_stops,
            origin_walk_seconds: input.origin_walk_seconds,
            origin_candidate_indices: input.origin_candidate_indices,
            destination_stops: input.destination_stops,
            destination_walk_seconds: input.destination_walk_seconds,
            destination_candidate_indices: input.destination_candidate_indices,
            departure,
            horizon: input.deadline,
            allow_pre_ride_transfers: input.allow_pre_ride_transfers,
            allow_post_ride_transfers: input.allow_post_ride_transfers,
            maximum_boardings: input.maximum_boardings,
        };
        // The deadline rounds, not this scan, reconstruct the selected journey.
        let goal = bounds
            .as_ref()
            .map_or(depart::ScalarGoal::Point, depart::ScalarGoal::Deadline);
        self.route_scalar_csa_impl::<false>(&query, goal)
    }

    /// Whether a journey arrives in time. The search for it is then spared the
    /// scan that told.
    pub fn may_arrive_by(&mut self, input: &TimetableArriveByQueryInput) -> Result<bool> {
        let scan = self.reverse_scan(input)?;
        let may = !scan.found.supported || scan.found.latest_departure.is_some();
        self.keep(scan);
        Ok(may)
    }

    /// The preferred walk and the longer one take turns.
    fn keep(&mut self, scan: KeptScan) {
        self.query.kept_scans.rotate_right(1);
        self.query.kept_scans[0] = Some(scan);
    }

    fn reverse_scan(&mut self, input: &TimetableArriveByQueryInput) -> Result<KeptScan> {
        let transfer_buffer_seconds = self.minimum_transfer_buffer_seconds;
        let mut kept = self.query.kept_scans.iter_mut();
        if let Some(scan) =
            kept.find_map(|scan| scan.take_if(|scan| scan.answers(input, transfer_buffer_seconds)))
        {
            return Ok(scan);
        }
        // For fractional clocks the reverse subtraction and forward addition
        // can round differently at an integer stop time. Keep the unrestricted
        // pass if a forward-feasible exit could miss its reverse deadline.
        let restrict = input.maximum_boardings.is_none()
            && input
                .destination_walk_seconds
                .iter()
                .all(|&walk| (input.deadline - walk).floor() + 1. + walk > input.deadline);
        let mut bounds = restrict.then(|| DeadlineBounds::new(self.stop_count, self.run_count));
        let found = self.arrive_by_scan(input.clone(), bounds.as_mut())?;
        Ok(KeptScan {
            input: input.clone(),
            transfer_buffer_seconds,
            bounds: bounds.filter(|_| found.latest_departure.is_some()),
            found,
            witness: None,
        })
    }

    fn arrive_by_scan(
        &mut self,
        input: TimetableArriveByQueryInput,
        bounds: Option<&mut DeadlineBounds>,
    ) -> Result<TimetableArriveByQueryResult> {
        let started = Instant::now();
        if input.origin_stops.len() != input.origin_walk_seconds.len()
            || input.origin_stops.len() != input.origin_candidate_indices.len()
            || input.destination_stops.len() != input.destination_walk_seconds.len()
            || input.destination_stops.len() != input.destination_candidate_indices.len()
            || input
                .origin_stops
                .iter()
                .chain(input.destination_stops.iter())
                .any(|stop| *stop as usize >= self.stop_count)
            || input
                .origin_walk_seconds
                .iter()
                .chain(input.destination_walk_seconds.iter())
                .any(|seconds| !seconds.is_finite() || *seconds < 0.0)
            || !input.earliest.is_finite()
            || input.earliest < 0.0
            || !input.deadline.is_finite()
            || input.deadline < input.earliest
        {
            return Err(Error::from_reason(
                "Rust arrive-by query arrays or bounds are inconsistent.",
            ));
        }

        if let Some(cap) = input.maximum_boardings {
            boarding_layers(Some(cap))?;
            let walks =
                input.allow_pre_ride_transfers || input.allow_post_ride_transfers.unwrap_or(true);
            if let Some(lines) = self.lines_for(walks, cap) {
                let (latest, scanned) = latest::latest_departure(lines, self, &input, cap as usize);
                let latest = latest.map(|(departure, _)| departure);
                let elapsed = started.elapsed().as_nanos() as f64;
                return Ok(TimetableArriveByQueryResult {
                    supported: true,
                    status: if latest.is_some() { "ready" } else { "blocked" }.to_owned(),
                    reason: None,
                    latest_departure: latest,
                    candidate_count: u32::from(latest.is_some()),
                    verified_candidates: u32::from(latest.is_some()),
                    query_ns: elapsed,
                    engine_query_ns: elapsed,
                    scanned_departures: scanned,
                    relaxed_stops: 0,
                    expanded_trip_runs: 0,
                    dominated_trip_boardings: 0,
                    explicit_transfer_checks: 0,
                });
            }
            // The unrestricted latest departure is an upper bound for every
            // capped journey. Accept it only with a forward witness that fits
            // the cap and deadline. Otherwise the layered search below remains
            // authoritative. No scalar witness replaces journey tie selection.
            let mut proof = None;
            if !input.allow_pre_ride_transfers && input.allow_post_ride_transfers == Some(false) {
                let mut bound = self.route_arrive_by_csa(TimetableArriveByQueryInput {
                    maximum_boardings: None,
                    ..input.clone()
                })?;
                if let Some(departure) = bound.latest_departure {
                    let witness = self.route_scalar_csa(TimetableQueryInput {
                        origin_stops: input.origin_stops.clone(),
                        origin_walk_seconds: input.origin_walk_seconds.clone(),
                        origin_candidate_indices: input.origin_candidate_indices.clone(),
                        destination_stops: input.destination_stops.clone(),
                        destination_walk_seconds: input.destination_walk_seconds.clone(),
                        destination_candidate_indices: input.destination_candidate_indices.clone(),
                        departure,
                        horizon: input.deadline,
                        allow_pre_ride_transfers: false,
                        allow_post_ride_transfers: Some(false),
                        maximum_boardings: None,
                    })?;
                    bound.scanned_departures = bound
                        .scanned_departures
                        .saturating_add(witness.scanned_departures);
                    bound.relaxed_stops = bound.relaxed_stops.saturating_add(witness.relaxed_stops);
                    bound.expanded_trip_runs = bound
                        .expanded_trip_runs
                        .saturating_add(witness.expanded_trip_runs);
                    bound.dominated_trip_boardings = bound
                        .dominated_trip_boardings
                        .saturating_add(witness.dominated_trip_boardings);
                    bound.explicit_transfer_checks = bound
                        .explicit_transfer_checks
                        .saturating_add(witness.explicit_transfer_checks);
                    bound.engine_query_ns += witness.query_ns;
                    if witness.supported
                        && witness.status == "ready"
                        && witness
                            .best_arrival
                            .is_some_and(|arrival| arrival <= input.deadline)
                        && witness
                            .best_boardings
                            .is_some_and(|boardings| boardings <= cap)
                    {
                        bound.query_ns = started.elapsed().as_nanos() as f64;
                        return Ok(bound);
                    }
                } else if bound.supported && bound.status == "blocked" {
                    bound.query_ns = started.elapsed().as_nanos() as f64;
                    return Ok(bound);
                }
                proof = Some(bound);
            }
            let result = self.route_arrive_by_many_csa(TimetableArriveByManyQueryInput {
                origin_offsets: vec![0, input.origin_stops.len() as u32],
                origin_stops: input.origin_stops,
                origin_walk_seconds: input.origin_walk_seconds,
                allow_pre_ride_transfers: vec![input.allow_pre_ride_transfers],
                destination_stops: input.destination_stops,
                destination_walk_seconds: input.destination_walk_seconds,
                earliest: input.earliest,
                deadline: input.deadline,
                excluded_trips: Vec::new(),
                allow_post_ride_transfers: input.allow_post_ride_transfers,
                maximum_boardings: input.maximum_boardings,
            })?;
            let latest = result.latest_departures[0];
            let mut result = TimetableArriveByQueryResult {
                supported: true,
                status: if latest.is_finite() {
                    "ready"
                } else {
                    "blocked"
                }
                .to_owned(),
                reason: None,
                latest_departure: latest.is_finite().then_some(latest),
                candidate_count: u32::from(latest.is_finite()),
                verified_candidates: u32::from(latest.is_finite()),
                query_ns: started.elapsed().as_nanos() as f64,
                engine_query_ns: result.query_ns,
                scanned_departures: result.scanned_departures,
                relaxed_stops: result.relaxed_stops,
                expanded_trip_runs: result.expanded_trip_runs,
                dominated_trip_boardings: result.dominated_trip_boardings,
                explicit_transfer_checks: result.explicit_transfer_checks,
            };
            if let Some(proof) = proof {
                result.engine_query_ns += proof.engine_query_ns;
                result.scanned_departures = result
                    .scanned_departures
                    .saturating_add(proof.scanned_departures);
                result.relaxed_stops = result.relaxed_stops.saturating_add(proof.relaxed_stops);
                result.expanded_trip_runs = result
                    .expanded_trip_runs
                    .saturating_add(proof.expanded_trip_runs);
                result.dominated_trip_boardings = result
                    .dominated_trip_boardings
                    .saturating_add(proof.dominated_trip_boardings);
                result.explicit_transfer_checks = result
                    .explicit_transfer_checks
                    .saturating_add(proof.explicit_transfer_checks);
            }
            return Ok(result);
        }
        let transfer_buffer_seconds = self.minimum_transfer_buffer_seconds;
        let Self {
            stop_count: _,
            run_count: _,
            calls: _,
            lines: _,
            trip_start: _,
            departure_offset,
            departure_events,
            transfer_offset,
            transfer_edges,
            forbidden_same_stop,
            same_stop_transfer_minimum,
            minimum_transfer_buffer_seconds: _,
            scan_events,
            scan_times,
            scan_time_offsets,
            scan_time_needs_closure,
            scan_arrivals,
            run_start: _,
            run_end: _,
            reverse_transfer_offset,
            reverse_transfer_edges,
            exit_event_offset,
            exit_events,
            query:
                TimetableQueryWorkspace {
                    workspace,
                    many_workspace: _,
                    forward_workspace: _,
                    profile_workspace: _,
                    journey_workspace: _,
                    terminals: _,
                    kept_scans: _,
                },
        } = self;
        let forbidden_same_stop = forbidden_same_stop.as_ref();
        let collect = bounds.is_some();
        let mut scratch;
        let bounds = match bounds {
            Some(bounds) => bounds,
            None => {
                scratch = DeadlineBounds::new(self.stop_count, self.run_count);
                &mut scratch
            }
        };
        // Reuse forward scratch only for this scan. Subsequent searches
        // start a new generation before reading their labels.
        let origins = &mut workspace.earliest_stop_arrival[..self.stop_count];
        origins.fill(f64::INFINITY);
        // In descending time, only the first feasible boarding at a stop
        // can improve either access or its interchange deadlines. This is
        // independent of whether the destination already seeded that stop.
        let boarded = &mut workspace.reached_stop_bits;
        boarded.fill(0);
        let incoming = |stop: usize| {
            &reverse_transfer_edges
                [reverse_transfer_offset[stop] as usize..reverse_transfer_offset[stop + 1] as usize]
        };
        let maximum_offset = input.deadline - input.earliest;
        let mut minimum_origin_offset = f64::INFINITY;
        for index in 0..input.origin_stops.len() {
            let stop = input.origin_stops[index] as usize;
            let offset = input.origin_walk_seconds[index];
            if offset > maximum_offset || offset >= origins[stop] {
                continue;
            }
            origins[stop] = offset;
            minimum_origin_offset = minimum_origin_offset.min(offset);
        }
        if input.allow_pre_ride_transfers {
            for index in 0..input.origin_stops.len() {
                let source = input.origin_stops[index] as usize;
                let source_offset = input.origin_walk_seconds[index];
                if source_offset > maximum_offset {
                    continue;
                }
                let start = transfer_offset[source] as usize;
                let end = transfer_offset[source + 1] as usize;
                for edge in &transfer_edges[start..end] {
                    let target = edge.stop();
                    let offset = source_offset + f64::from(edge.duration());
                    if offset > maximum_offset || offset >= origins[target] {
                        continue;
                    }
                    origins[target] = offset;
                    minimum_origin_offset = minimum_origin_offset.min(offset);
                }
            }
        }

        // A post-ride state may finish directly, board another run after the
        // standard same-stop interchange time, or traverse exactly one
        // explicit transfer whose duration already represents interchange.
        // Seed both deadline forms at each destination, then propagate every
        // newly discovered boarding opportunity while scanning the timetable
        // once in reverse time order.
        let engine_started = Instant::now();
        let mut stats = SearchStats::default();
        let mut latest_destination_deadline = f64::NEG_INFINITY;
        for index in 0..input.destination_stops.len() {
            let stop = input.destination_stops[index] as usize;
            let destination_deadline = input.deadline - input.destination_walk_seconds[index];
            if destination_deadline < input.earliest {
                continue;
            }
            latest_destination_deadline = latest_destination_deadline.max(destination_deadline);
            bounds.offer_exit(stop, destination_deadline, input.earliest, &mut stats);
            if input.allow_post_ride_transfers.unwrap_or(true) {
                bounds.offer_transfer(
                    stop,
                    destination_deadline,
                    input.earliest,
                    f64::NEG_INFINITY,
                    incoming(stop),
                    &mut stats,
                );
            }
        }
        let mut latest_departure = None;
        // Nothing before the first ride to leave an origin can matter.
        let first_boarding = if input.allow_pre_ride_transfers {
            input.earliest + minimum_origin_offset
        } else {
            earliest_boardable_departure(
                departure_offset,
                departure_events,
                &input.origin_stops,
                &input.origin_walk_seconds,
                input.earliest,
            )
        };
        let first_time = scan_time_lower_bound(scan_times, first_boarding);
        if input.allow_post_ride_transfers == Some(false) {
            latest_destination_deadline = latest_direct_exit(
                exit_event_offset,
                exit_events,
                &input.destination_stops,
                &input.destination_walk_seconds,
                input.deadline,
                true,
            );
        }
        let time_end = scan_time_upper_bound(scan_times, latest_destination_deadline);
        'time_scan: for time_index in (first_time..time_end).rev() {
            let departure = f64::from(scan_times[time_index]);
            // Events are ordered by decreasing departure. Once even the
            // shortest origin access cannot improve the retained departure,
            // no earlier event can improve it either.
            // When collecting runs, finish the whole tied timestamp, including
            // any zero-time transfers. Every ride on a feasible journey must
            // have a reachable exit at or after its first boarding.
            if latest_departure.is_some_and(|latest| {
                let possible = departure - minimum_origin_offset;
                if collect {
                    departure < latest + minimum_origin_offset && possible < latest
                } else {
                    possible <= latest
                }
            }) {
                break;
            }
            let start = scan_time_offsets[time_index] as usize;
            let end = scan_time_offsets[time_index + 1] as usize;
            let events = scan_events[start..end].iter();
            let events = events.zip(&scan_arrivals[start..end]).enumerate();
            loop {
                // In descending event order a newly opened run only helps
                // earlier events. Revisit this bucket only when a changed
                // stop deadline can admit an exit at this very timestamp.
                let mut instant = false;
                stats.scanned_departures += (end - start) as u32;
                for (k, (event, arrival)) in events.clone().rev() {
                    let connection = start + k;
                    let flags = event.flags();
                    let stop = event.source_stop();
                    let run = event.run();
                    if bounds.through[run] < connection as i32 {
                        let direct = flags & SCAN_CAN_ALIGHT != 0
                            && departure + f64::from(arrival.duration())
                                <= bounds.exit[arrival.to()];
                        if !direct {
                            if flags & SCAN_BRIDGE_EXIT != 0
                                && departure <= bounds.exit[stop]
                                && connection as i32 - 1 > bounds.through[run]
                            {
                                bounds.through[run] = connection as i32 - 1;
                                stats.expanded_trip_runs += 1;
                            }
                            // Boarding here cannot use the incoming bridge.
                            continue;
                        }
                        bounds.through[run] = connection as i32;
                        stats.expanded_trip_runs += 1;
                    } else if flags & SCAN_CAN_BOARD != 0 {
                        stats.dominated_trip_boardings += 1;
                    }
                    if flags & SCAN_CAN_BOARD != 0 && !bit_is_set(boarded, stop) {
                        set_bit(boarded, stop);
                        let origin_offset = origins[stop];
                        if origin_offset.is_finite() {
                            let candidate = departure - origin_offset;
                            if candidate >= input.earliest
                                && candidate <= input.deadline
                                && latest_departure.is_none_or(|latest| candidate > latest)
                            {
                                latest_departure = Some(candidate);
                                // This is the largest physical departure possible
                                // at the latest timetable time still under
                                // consideration. Neither the rest of this bucket
                                // nor an earlier one can improve it.
                                if !collect && origin_offset <= minimum_origin_offset {
                                    break 'time_scan;
                                }
                            }
                        }

                        // The latest opportunity at this stop already covers
                        // earlier boardings with the same interchange rules.
                        // Origin access above is independent of those rules.
                        let transfer_deadline = departure - f64::from(transfer_buffer_seconds);
                        if transfer_deadline > bounds.transfer[stop] {
                            if transfer_allowed(forbidden_same_stop[stop] != 0, None, false) {
                                let ready = transfer_ready_time::<true>(
                                    departure,
                                    departure,
                                    same_stop_transfer_minimum[stop],
                                    transfer_buffer_seconds,
                                );
                                if bounds.offer_exit(stop, ready, input.earliest, &mut stats) {
                                    instant |= ready == departure;
                                }
                            }
                            // A same-stop ban does not rule out a transfer from another stop.
                            instant |= bounds.offer_transfer(
                                stop,
                                transfer_deadline,
                                input.earliest,
                                departure,
                                incoming(stop),
                                &mut stats,
                            );
                        }
                    }
                }
                if !scan_time_needs_closure[time_index] || !instant {
                    break;
                }
            }
        }
        let engine_query_ns = engine_started.elapsed().as_nanos() as f64;
        // The reverse scan resolves one exact upper boundary. The uncommon
        // presentation-only recovery reconstructs that same boundary in
        // JavaScript if forward materialization rejects that boundary.
        let verified_candidates = u32::from(latest_departure.is_some());
        let candidate_count = verified_candidates;

        Ok(TimetableArriveByQueryResult {
            supported: true,
            status: if latest_departure.is_some() {
                "ready".to_owned()
            } else {
                "blocked".to_owned()
            },
            reason: None,
            latest_departure,
            candidate_count,
            verified_candidates,
            query_ns: started.elapsed().as_nanos() as f64,
            engine_query_ns,
            scanned_departures: stats.scanned_departures,
            relaxed_stops: stats.relaxed_stops,
            expanded_trip_runs: stats.expanded_trip_runs,
            dominated_trip_boardings: stats.dominated_trip_boardings,
            explicit_transfer_checks: stats.explicit_transfer_checks,
        })
    }
}
