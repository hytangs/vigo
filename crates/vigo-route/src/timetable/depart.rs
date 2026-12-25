use super::*;

impl ScalarWorkspace {
    /// The preferred boarding up to and including this scan event. In a
    /// zero-duration closure a later position can have fewer boardings.
    #[inline(always)]
    fn boarding_through(
        &self,
        run: usize,
        connection: usize,
        bucket_boardings: &RunMap<Vec<ScalarRunBoarding>>,
    ) -> Option<(usize, i32)> {
        let mut boarding = self.expanded_run_start[run];
        let mut predecessor = self.run_predecessor_state[run];
        // Only zero-time buckets retain alternative boardings; avoid
        // hashing every active run when there are none.
        if !bucket_boardings.is_empty()
            && let Some(frontier) = bucket_boardings.get(&run)
        {
            let mut boardings = self.labels[predecessor as usize]
                .boardings
                .saturating_add(1);
            for &candidate in frontier {
                if candidate.connection <= connection as i32
                    && (boarding > connection as i32
                        || (candidate.boardings, candidate.connection) < (boardings, boarding))
                {
                    boarding = candidate.connection;
                    predecessor = candidate.predecessor;
                    boardings = candidate.boardings;
                }
            }
        }
        if boarding > connection as i32 {
            return None;
        }
        Some((boarding as usize, predecessor))
    }
}

/// A single earliest-arrival proof can use a tight deadline. A subsequent
/// search for later alternatives needs all reachable runs instead.
pub(super) enum ScalarGoal<'a> {
    Point,
    /// As `Point`, without telling why there is no journey.
    Within,
    Frontier,
    Deadline(&'a arrive::DeadlineBounds),
}

impl TimetableKernel {
    pub fn route_scalar_csa(&mut self, input: TimetableQueryInput) -> Result<TimetableQueryResult> {
        self.route_scalar_csa_impl::<true>(&input, ScalarGoal::Point)
    }

    /// The journey [`Self::route_scalar_csa`] finds. If there is none within
    /// the boarding limit, this does not look for one beyond it to tell why.
    pub fn route_within_limit_csa(
        &mut self,
        input: &TimetableQueryInput,
    ) -> Result<TimetableQueryResult> {
        self.route_scalar_csa_impl::<true>(input, ScalarGoal::Within)
    }

    /// Certify a journey and retain the forward reachability envelope for a
    /// following Pareto search on the same endpoints with positive slack.
    pub fn route_scalar_for_frontier_csa(
        &mut self,
        input: &TimetableQueryInput,
    ) -> Result<TimetableQueryResult> {
        self.route_scalar_csa_impl::<true>(input, ScalarGoal::Frontier)
    }

    /// Earliest arrival without retaining a journey, for Flex pruning probes.
    pub fn route_scalar_relaxed_csa(
        &mut self,
        input: &TimetableQueryInput,
    ) -> Result<Option<TimetableQueryResult>> {
        self.route_scalar_csa_impl::<false>(input, ScalarGoal::Point)
            .map(Some)
    }

    pub(super) fn validate_scalar(&self, input: &TimetableQueryInput) -> Result<()> {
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
            || !input.departure.is_finite()
            || !input.horizon.is_finite()
            || input.departure < 0.0
            || input.horizon < input.departure
        {
            return Err(Error::from_reason(
                "Rust timetable query arrays or bounds are inconsistent.",
            ));
        }

        Ok(())
    }

    fn certify_bound(
        &mut self,
        input: &TimetableQueryInput,
        bound: lines::Bound,
        slack: f64,
    ) -> Result<TimetableParetoQueryResult> {
        self.point_rounds(
            TimetableParetoQueryInput {
                origin_stops: input.origin_stops.clone(),
                origin_walk_seconds: input.origin_walk_seconds.clone(),
                origin_candidate_indices: input.origin_candidate_indices.clone(),
                destination_stops: input.destination_stops.clone(),
                destination_walk_seconds: input.destination_walk_seconds.clone(),
                destination_candidate_indices: input.destination_candidate_indices.clone(),
                departure: input.departure,
                horizon: input.horizon,
                allow_pre_ride_transfers: input.allow_pre_ride_transfers,
                allow_post_ride_transfers: input.allow_post_ride_transfers,
                earliest_arrival: bound.arrival,
                boarding_upper_bound: bound.boardings,
                candidate_destination_index: 0,
                candidate_walking_seconds: f64::MAX,
                arrival_slack_seconds: slack,
                transfer_penalty_seconds: 0.0,
                walk_reluctance: 0.0,
                collect_alternatives: (slack > 0.).then_some(true),
                alternative_ranking: None,
                alternative_limit: None,
                restriction_mode: None,
                deadline_objective: None,
            },
            None,
            bound.corridor,
        )
    }

    /// Return a capped window sample in one set of exact rounds. A missing
    /// grouped index or insufficient workspace leaves the ordinary scan in
    /// charge. A proved no-route result needs no scan beyond the cap.
    pub fn grouped_window_sample(
        &mut self,
        input: &TimetableQueryInput,
        slack: f64,
    ) -> Result<Option<TimetableParetoQueryResult>> {
        let started = Instant::now();
        let Some(maximum) = input.maximum_boardings else {
            return Ok(None);
        };
        if !slack.is_finite() || slack <= 0. {
            return Ok(None);
        }
        self.validate_scalar(input)?;
        let Some(bound) = self.point_bound(input, maximum, slack) else {
            return Ok(None);
        };
        self.query.forward_workspace.scalar_identity = None;
        let arrival = bound.arrival;
        let boardings = bound.boardings;
        let scanned = bound.scans;
        if !arrival.is_finite() {
            let mut result = empty_pareto_result(
                started,
                true,
                "no_path_within_transfer_limit",
                ParetoRestrictionMode::Both,
            );
            result.status = "blocked".to_owned();
            result.scanned_departures = scanned;
            return Ok(Some(result));
        }
        let mut r = self.certify_bound(input, bound, slack)?;
        if !r.supported
            || !r.improved_candidate
            || r.best_arrival != Some(arrival)
            || r.best_boardings != Some(boardings)
        {
            return Ok(None);
        }
        r.scanned_departures = r.scanned_departures.saturating_add(scanned);
        r.query_ns = started.elapsed().as_nanos() as f64;
        Ok(Some(r))
    }

    pub(super) fn route_scalar_csa_impl<const RETAIN_JOURNEY: bool>(
        &mut self,
        input: &TimetableQueryInput,
        goal: ScalarGoal<'_>,
    ) -> Result<TimetableQueryResult> {
        let started = Instant::now();
        self.validate_scalar(input)?;
        if let Some(maximum) = input.maximum_boardings {
            boarding_layers(Some(maximum))?;
            self.query.forward_workspace.scalar_identity = None;
            // The grouped corridor admits only arrivals at the optimum. For
            // a wider follow-up, start with the reusable scalar scan. The
            // cap check and exact tie certification below apply to both.
            let proof = match goal {
                ScalarGoal::Frontier => None,
                _ => self.point_bound(input, maximum, 0.),
            };
            let bound = match proof {
                Some(complete)
                    if complete.arrival.is_finite() || matches!(goal, ScalarGoal::Within) =>
                {
                    complete
                }
                proof => {
                    // Distinguish no path at all from a binding boarding cap.
                    // The unrestricted scan also provides an envelope when no
                    // reusable window was available.
                    let unrestricted = self.route_scalar_csa_impl::<false>(
                        &TimetableQueryInput {
                            maximum_boardings: None,
                            ..input.clone()
                        },
                        ScalarGoal::Point,
                    )?;

                    let scans = unrestricted
                        .scanned_departures
                        .saturating_add(proof.as_ref().map_or(0, |b| b.scans));
                    if unrestricted.status == "blocked" {
                        return Ok(TimetableQueryResult {
                            query_ns: started.elapsed().as_nanos() as f64,
                            scanned_departures: scans,
                            ..unrestricted
                        });
                    }
                    if let (Some(arrival), Some(boardings)) =
                        (unrestricted.best_arrival, unrestricted.best_boardings)
                        && boardings <= maximum
                    {
                        lines::Bound {
                            arrival,
                            boardings,
                            scans,
                            corridor: None,
                        }
                    } else if let Some(no_path) = proof {
                        lines::Bound { scans, ..no_path }
                    } else {
                        let times = self.route_many_csa(TimetableManyQueryInput {
                            origin_stops: input.origin_stops.clone(),
                            origin_walk_seconds: input.origin_walk_seconds.clone(),
                            destination_offsets: vec![0, input.destination_stops.len() as u32],
                            destination_stops: input.destination_stops.clone(),
                            destination_walk_seconds: input.destination_walk_seconds.clone(),
                            excluded_trips: Vec::new(),
                            departure: input.departure,
                            horizon: input.horizon,
                            allow_pre_ride_transfers: input.allow_pre_ride_transfers,
                            allow_post_ride_transfers: Some(vec![
                                input.allow_post_ride_transfers.unwrap_or(true),
                            ]),
                            maximum_boardings: Some(maximum),
                        })?;

                        lines::Bound {
                            arrival: times.best_arrivals[0],
                            boardings: maximum,
                            scans: scans.saturating_add(times.scanned_departures),
                            corridor: None,
                        }
                    }
                }
            };
            let initial_scanned = bound.scans;
            let initial_query_ns = started.elapsed().as_nanos() as f64;
            if !bound.arrival.is_finite() {
                let mut result = empty_result(started, true, "no_path_within_transfer_limit");
                result.status = "blocked".to_owned();
                result.scanned_departures = initial_scanned;
                return Ok(result);
            }
            // The shared capped scan supplies a proven feasible arrival. Its
            // worst-case walking bound admits every witness at that arrival;
            // exact rounds recover the least-boardings/least-walking chain.
            let result = self.certify_bound(input, bound, 0.)?;
            if !result.improved_candidate {
                return Err(Error::from_reason(
                    "Capped timetable arrival has no matching exact journey witness.",
                ));
            }
            return Ok(TimetableQueryResult {
                supported: result.supported,
                status: result.status,
                reason: result.reason,
                best_arrival: result.best_arrival,
                best_boardings: result.best_boardings,
                best_destination_index: result.best_destination_index,
                chain_kinds: result.chain_kinds,
                chain_from_stops: result.chain_from_stops,
                chain_to_stops: result.chain_to_stops,
                chain_trip_or_candidate: result.chain_trip_or_candidate,
                chain_board_sequences: result.chain_board_sequences,
                chain_alight_sequences: result.chain_alight_sequences,
                chain_durations: result.chain_durations,
                chain_arrivals: result.chain_arrivals,
                query_ns: started.elapsed().as_nanos() as f64,
                destination_seed_ns: 0.0,
                origin_seed_ns: 0.0,
                scan_ns: initial_query_ns + result.query_ns,
                chain_ns: 0.0,
                popped_states: 0,
                scanned_departures: initial_scanned.saturating_add(result.scanned_departures),
                relaxed_stops: result.relaxed_stops,
                expanded_trip_runs: result.expanded_trip_runs,
                dominated_trip_boardings: result.dominated_trip_boardings,
                explicit_transfer_checks: result.explicit_transfer_checks,
            });
        }
        let bounds = match goal {
            ScalarGoal::Deadline(bounds) => Some(bounds),
            _ => None,
        };
        let transfer_buffer_seconds = self.minimum_transfer_buffer_seconds;
        let Self {
            stop_count,
            run_count: _,
            calls,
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
            run_start,
            run_end: _,
            reverse_transfer_offset: _,
            reverse_transfer_edges: _,
            exit_event_offset,
            exit_events,
            query:
                TimetableQueryWorkspace {
                    workspace,
                    many_workspace: _,
                    forward_workspace,
                    profile_workspace: _,
                    journey_workspace: _,
                    terminals: _,
                    kept_scans: _,
                },
        } = self;
        let forbidden_same_stop = forbidden_same_stop.as_ref();
        forward_workspace.scalar_identity = None;
        // The set of active runs is exactly the reachability envelope.
        // Build it once, without an extra run list or a final replay.
        forward_workspace.scalar_runs.fill(0);
        forward_workspace.scalar_first_boarding.fill(u32::MAX);
        let epoch = workspace.begin_query();
        workspace.ride_arrival[..*stop_count].fill([f32::INFINITY; 2]);
        workspace.allow_post_ride_transfers = input.allow_post_ride_transfers.unwrap_or(true);
        let destination_seed_started = Instant::now();
        let mut destination_seeds = 0_u32;
        let mut minimum_destination_egress = f64::INFINITY;
        for index in 0..input.destination_stops.len() {
            let stop = input.destination_stops[index] as usize;
            let walk_seconds = input.destination_walk_seconds[index];
            minimum_destination_egress = minimum_destination_egress.min(walk_seconds);
            if workspace.destination_generation[stop] != epoch {
                workspace.destination_generation[stop] = epoch;
                workspace.destination_egress[stop] = walk_seconds;
                workspace.destination_candidate[stop] =
                    input.destination_candidate_indices[index] as i32;
                destination_seeds = destination_seeds.saturating_add(1);
            } else if walk_seconds < workspace.destination_egress[stop] {
                workspace.destination_egress[stop] = walk_seconds;
                workspace.destination_candidate[stop] =
                    input.destination_candidate_indices[index] as i32;
            }
        }
        if destination_seeds == 0 {
            return Ok(empty_result(started, false, "destination_outside_kernel"));
        }
        let destination_seed_ns = destination_seed_started.elapsed().as_nanos() as f64;

        let mut stats = SearchStats::default();
        let mut best = BestState::default();
        let origin_seed_started = Instant::now();
        let mut origin_seeds = 0_u32;
        for index in 0..input.origin_stops.len() {
            let stop = input.origin_stops[index] as usize;
            let arrival = input.departure + input.origin_walk_seconds[index];
            let state = relax_connection_scan::<RETAIN_JOURNEY>(
                workspace,
                epoch,
                &mut best,
                &mut stats,
                stop,
                arrival,
                false,
                false,
                false,
                ScanStep::Access {
                    candidate: input.origin_candidate_indices[index] as i32,
                    duration: input.origin_walk_seconds[index].max(0.0).round() as u32,
                },
            );
            if state < 0 {
                continue;
            }
            origin_seeds = origin_seeds.saturating_add(1);
            if input.allow_pre_ride_transfers {
                expand_connection_scan_transfer_edges::<RETAIN_JOURNEY>(
                    workspace,
                    epoch,
                    &mut best,
                    &mut stats,
                    transfer_offset,
                    transfer_edges,
                    stop,
                    arrival,
                    None,
                    false,
                    state,
                );
            }
        }
        if origin_seeds == 0 {
            return Ok(empty_result(started, false, "origin_outside_kernel"));
        }
        let origin_seed_ns = origin_seed_started.elapsed().as_nanos() as f64;

        let scan_started = Instant::now();
        // With coordinate access, pre-ride transfer expansion is disabled.
        // The first feasible event is therefore the earliest indexed departure
        // at any origin stop after that stop's own access walk completes.
        // Starting there skips only departures that cannot be boarded.
        let scan_start = if input.allow_pre_ride_transfers {
            input.departure
        } else {
            earliest_boardable_departure(
                departure_offset,
                departure_events,
                &input.origin_stops,
                &input.origin_walk_seconds,
                input.departure,
            )
        };
        let last_exit = if workspace.allow_post_ride_transfers {
            input.horizon
        } else {
            latest_direct_exit(
                exit_event_offset,
                exit_events,
                &input.destination_stops,
                &input.destination_walk_seconds,
                input.horizon,
                false,
            )
        };
        let mut time_index = scan_time_lower_bound(scan_times, scan_start);
        let mut bucket_boardings = RunMap::<Vec<ScalarRunBoarding>>::default();
        while time_index < scan_times.len() {
            let connection_departure = scan_times[time_index] as f64;
            // Every remaining journey must spend at least the smallest legal
            // destination-egress time after a departure at this timestamp.
            // A strict bound preserves equal-arrival, fewer-boarding ties.
            if connection_departure > last_exit
                || connection_departure + minimum_destination_egress > best.arrival
            {
                break;
            }
            let start = scan_time_offsets[time_index] as usize;
            let end = scan_time_offsets[time_index + 1] as usize;
            let bucket_events = &scan_events[start..end];
            let bucket_arrivals = &scan_arrivals[start..end];
            // Within a zero-time bucket, a later segment can be boarded first.
            // Its lower boarding count does not dominate a newly reachable
            // earlier segment. Retain both until this timestamp is closed.
            if !bucket_boardings.is_empty() {
                bucket_boardings.clear();
            }
            workspace.instant_time = connection_departure;
            let closure = scan_time_needs_closure[time_index];
            if closure && workspace.event_closure_tick.len() < end - start {
                workspace.event_closure_tick.resize(end - start, 0);
            }
            let mut revisit_all = true;
            loop {
                let previous_instant_labels = workspace.instant_labels;
                let previous_replacements = workspace.instant_replacements;
                if revisit_all {
                    stats.scanned_departures += (end - start) as u32;
                }
                for (offset, &event) in bucket_events.iter().enumerate() {
                    let connection = start + offset;
                    let scan_flags = event.flags();
                    let stop = event.source_stop();
                    let run = event.run();
                    // Once past a run's last feasible exit, even an active
                    // vehicle cannot contribute another ride. A bridge exit
                    // is processed at the following connection of that run.
                    if let Some(bounds) = bounds {
                        let through = bounds.through[run];
                        if through < connection as i32
                            && (scan_flags & SCAN_BRIDGE_EXIT == 0
                                || through != connection as i32 - 1)
                        {
                            continue;
                        }
                    }
                    // A previously unreachable event will still be revisited
                    // when its stop or run gets a newer closure stamp.
                    let mut run_active = bit_is_set(&forward_workspace.scalar_runs, run);
                    let can_reach_boarding = scan_flags & SCAN_CAN_BOARD != 0
                        && bit_is_set(&workspace.reached_stop_bits, stop)
                        && workspace.earliest_stop_arrival[stop] <= connection_departure;
                    if !run_active && !can_reach_boarding {
                        continue;
                    }
                    if closure {
                        // A revisit repeats this event's last decisions unless
                        // its stop gained a label it can board from, or its run
                        // changed, since that visit.
                        let visited = workspace.event_closure_tick[offset];
                        if !revisit_all
                            && workspace.stop_closure_tick[stop] <= visited
                            && workspace.run_closure_tick[run] <= visited
                        {
                            continue;
                        }
                        if !revisit_all {
                            stats.scanned_departures += 1;
                        }
                        workspace.closure_tick += 2;
                        workspace.event_closure_tick[offset] = workspace.closure_tick;
                        // A label this event creates at its own stop is newer
                        // than this visit; its own run changes are not.
                        workspace.instant_stamp = workspace.closure_tick + 1;
                    }
                    let arrival = bucket_arrivals[offset];
                    let place = arrival.place();
                    let mut boarding_state = NO_STATE;
                    // Outside a zero-time bucket an active run was boarded at
                    // a strictly earlier event. No later segment can move its
                    // first boarding back. Only fewer rides can improve it.
                    let boarding_dominated = can_reach_boarding
                        && run_active
                        && !closure
                        && place >= forward_workspace.scalar_first_boarding[run]
                        && workspace.labels[workspace.run_predecessor_state[run] as usize]
                            .boardings
                            <= workspace.minimum_stop_boardings[stop];
                    if can_reach_boarding && !boarding_dominated {
                        let mut active_states = workspace.active_state_mask[stop];
                        while active_states != 0 {
                            let flags = active_states.trailing_zeros() as usize;
                            active_states &= active_states - 1;
                            let state = stop * STATE_STRIDE + flags;
                            let has_ride = flags & 4 != 0;
                            if has_ride
                                && flags & 1 != 0
                                && !transfer_allowed(forbidden_same_stop[stop] != 0, None, false)
                            {
                                continue;
                            }
                            let needs_board_slack = flags & 1 != 0;
                            if boarding_ready_time(
                                workspace.labels[state].arrival,
                                has_ride,
                                needs_board_slack,
                                same_stop_transfer_minimum[stop],
                                transfer_buffer_seconds,
                            ) > connection_departure
                            {
                                continue;
                            }
                            if boarding_state < 0 {
                                boarding_state = state as i32;
                                continue;
                            }
                            let retained = boarding_state as usize;
                            if workspace.labels[state].boardings
                                < workspace.labels[retained].boardings
                                || (workspace.labels[state].boardings
                                    == workspace.labels[retained].boardings
                                    && (workspace.labels[state].arrival
                                        < workspace.labels[retained].arrival
                                        || (workspace.labels[state].arrival
                                            == workspace.labels[retained].arrival
                                            && (workspace.labels[state].walking_seconds
                                                < workspace.labels[retained].walking_seconds
                                                || (workspace.labels[state].walking_seconds
                                                    == workspace.labels[retained]
                                                        .walking_seconds
                                                    && state < retained)))))
                            {
                                boarding_state = state as i32;
                            }
                        }
                    }

                    let earlier_start = if run_active {
                        workspace.expanded_run_start[run]
                    } else {
                        NO_STATE
                    };
                    // The bridge belongs to the incoming ride. Process it before
                    // an access label at this stop can displace that ride.
                    if run_active
                        && scan_flags & SCAN_BRIDGE_EXIT != 0
                        && let Some((boarding, predecessor)) =
                            workspace.boarding_through(run, connection - 1, &bucket_boardings)
                    {
                        let bridge_arrival = connection_departure;
                        let bridge_stop = event.source_stop();
                        if bounds.is_none_or(|b| bridge_arrival <= b.exit[bridge_stop])
                            && bridge_arrival <= input.horizon
                            && bridge_arrival <= best.arrival
                            && !workspace.ride_candidate_later(bridge_stop, 1, bridge_arrival)
                        {
                            let bridge_state = relax_connection_scan::<RETAIN_JOURNEY>(
                                workspace,
                                epoch,
                                &mut best,
                                &mut stats,
                                bridge_stop,
                                bridge_arrival,
                                true,
                                true,
                                true,
                                ScanStep::Ride {
                                    state: predecessor,
                                    board: run_start[run] + scan_arrivals[boarding].place(),
                                    alight: run_start[run] + place - 1,
                                    bridge: true,
                                },
                            );
                            if bridge_state >= 0 {
                                expand_connection_scan_transfer_edges::<RETAIN_JOURNEY>(
                                    workspace,
                                    epoch,
                                    &mut best,
                                    &mut stats,
                                    transfer_offset,
                                    transfer_edges,
                                    bridge_stop,
                                    bridge_arrival,
                                    bounds,
                                    true,
                                    bridge_state,
                                );
                            }
                        }
                    }
                    if boarding_state >= 0 {
                        if place < forward_workspace.scalar_first_boarding[run] {
                            forward_workspace.scalar_first_boarding[run] = place;
                            workspace.run_closure_tick[run] = workspace.closure_tick;
                        }
                        let candidate_boardings = workspace.labels[boarding_state as usize]
                            .boardings
                            .saturating_add(1);
                        let retained_boardings = if run_active {
                            workspace.labels[workspace.run_predecessor_state[run] as usize]
                                .boardings
                                .saturating_add(1)
                        } else {
                            u16::MAX
                        };
                        if !run_active
                            || candidate_boardings < retained_boardings
                            || (candidate_boardings == retained_boardings
                                && connection < earlier_start as usize)
                        {
                            if run_active
                                && scan_time_needs_closure[time_index]
                                && connection as i32 > earlier_start
                            {
                                retain_scalar_bucket_boarding(
                                    &mut bucket_boardings,
                                    run,
                                    ScalarRunBoarding {
                                        connection: earlier_start,
                                        predecessor: workspace.run_predecessor_state[run],
                                        boardings: retained_boardings,
                                    },
                                );
                            }
                            if !run_active {
                                set_bit(&mut forward_workspace.scalar_runs, run);
                                run_active = true;
                            }
                            workspace.expanded_run_start[run] = connection as i32;
                            workspace.run_predecessor_state[run] = boarding_state;
                            workspace.run_closure_tick[run] = workspace.closure_tick;
                            stats.expanded_trip_runs += 1;
                        } else {
                            if (connection as i32) < earlier_start
                                && retain_scalar_bucket_boarding(
                                    &mut bucket_boardings,
                                    run,
                                    ScalarRunBoarding {
                                        connection: connection as i32,
                                        predecessor: boarding_state,
                                        boardings: candidate_boardings,
                                    },
                                )
                            {
                                workspace.run_closure_tick[run] = workspace.closure_tick;
                                stats.expanded_trip_runs += 1;
                            } else {
                                stats.dominated_trip_boardings += 1;
                            }
                        }
                    }
                    if !run_active {
                        continue;
                    }
                    let Some((boarding, predecessor)) =
                        workspace.boarding_through(run, connection, &bucket_boardings)
                    else {
                        continue;
                    };
                    let connection_arrival = connection_departure + f64::from(arrival.duration());
                    if scan_flags & SCAN_CAN_ALIGHT == 0
                        || connection_arrival > input.horizon
                        || connection_arrival > best.arrival
                    {
                        continue;
                    }
                    let alight_stop = arrival.to();
                    // A feasible run can have many unusable exits. Staying on
                    // board is still legal when a particular exit misses its deadline.
                    if bounds.is_some_and(|b| connection_arrival > b.exit[alight_stop])
                        || workspace.ride_candidate_later(alight_stop, 1, connection_arrival)
                    {
                        continue;
                    }
                    let alight_state = relax_connection_scan::<RETAIN_JOURNEY>(
                        workspace,
                        epoch,
                        &mut best,
                        &mut stats,
                        alight_stop,
                        connection_arrival,
                        true,
                        true,
                        true,
                        ScanStep::Ride {
                            state: predecessor,
                            board: run_start[run] + scan_arrivals[boarding].place(),
                            alight: run_start[run] + place,
                            bridge: false,
                        },
                    );
                    if alight_state >= 0 {
                        expand_connection_scan_transfer_edges::<RETAIN_JOURNEY>(
                            workspace,
                            epoch,
                            &mut best,
                            &mut stats,
                            transfer_offset,
                            transfer_edges,
                            alight_stop,
                            connection_arrival,
                            bounds,
                            true,
                            alight_state,
                        );
                    }
                }
                // Only a label arriving at this bucket's own time can board an
                // earlier departure of the bucket. Later labels and run updates
                // would repeat this pass's decisions.
                if !closure || workspace.instant_labels == previous_instant_labels {
                    break;
                }
                // A replaced label can be a run's boarding predecessor, which
                // later rides of that run read: revisit everything.
                revisit_all = workspace.instant_replacements != previous_replacements;
            }
            time_index += 1;
        }
        workspace.instant_time = f64::NEG_INFINITY;
        let scan_ns = scan_started.elapsed().as_nanos() as f64;

        if best.state >= 0 {
            forward_workspace.scalar_identity = Some(ScalarEnvelopeIdentity::new(
                input,
                &best,
                time_index,
                bounds.is_some(),
            ));
        }
        if best.state < 0 {
            return Ok(TimetableQueryResult {
                supported: true,
                status: "blocked".to_owned(),
                reason: None,
                best_arrival: None,
                best_boardings: None,
                best_destination_index: None,
                chain_kinds: Vec::new(),
                chain_from_stops: Vec::new(),
                chain_to_stops: Vec::new(),
                chain_trip_or_candidate: Vec::new(),
                chain_board_sequences: Vec::new(),
                chain_alight_sequences: Vec::new(),
                chain_durations: Vec::new(),
                chain_arrivals: Vec::new(),
                query_ns: started.elapsed().as_nanos() as f64,
                destination_seed_ns,
                origin_seed_ns,
                scan_ns,
                chain_ns: 0.0,
                popped_states: 0,
                scanned_departures: stats.scanned_departures,
                relaxed_stops: stats.relaxed_stops,
                expanded_trip_runs: stats.expanded_trip_runs,
                dominated_trip_boardings: stats.dominated_trip_boardings,
                explicit_transfer_checks: stats.explicit_transfer_checks,
            });
        }

        let (chain, chain_ns) = if RETAIN_JOURNEY {
            let chain_started = Instant::now();
            let mut chain = Vec::<JourneyChainStep>::new();
            let mut state = best.state;
            while state >= 0 {
                let state_index = state as usize;
                let stop = (state_index / STATE_STRIDE) as i32;
                let arrival = workspace.labels[state_index].arrival;
                let (kind, predecessor, trip, board, alight, duration) =
                    match workspace.predecessors[state_index] {
                        ScanStep::Access {
                            candidate,
                            duration,
                        } => {
                            chain.push((3, NO_STATE, stop, candidate, 0., 0., duration, arrival));
                            break;
                        }
                        ScanStep::Transfer { state, duration } => {
                            (1, state, NO_STATE, 0., 0., duration)
                        }
                        ScanStep::Ride {
                            state,
                            board,
                            alight,
                            bridge,
                        } => (
                            2,
                            state,
                            calls.trip(board as usize) as i32,
                            f64::from(calls.at(board as usize).sequence),
                            f64::from(calls.at(alight as usize).sequence)
                                + if bridge { 0.5 } else { 0. },
                            0,
                        ),
                        ScanStep::Unreached => unreachable!(),
                    };
                chain.push((
                    kind,
                    (predecessor as usize / STATE_STRIDE) as i32,
                    stop,
                    trip,
                    board,
                    alight,
                    duration,
                    arrival,
                ));
                state = predecessor;
            }
            chain.reverse();
            (chain, chain_started.elapsed().as_nanos() as f64)
        } else {
            (Vec::new(), 0.0)
        };

        Ok(TimetableQueryResult {
            supported: true,
            status: "ready".to_owned(),
            reason: None,
            best_arrival: Some(best.arrival),
            best_boardings: Some(best.boardings as u32),
            best_destination_index: Some(best.destination_index as u32),
            chain_kinds: chain.iter().map(|step| step.0).collect(),
            chain_from_stops: chain.iter().map(|step| step.1).collect(),
            chain_to_stops: chain.iter().map(|step| step.2).collect(),
            chain_trip_or_candidate: chain.iter().map(|step| step.3).collect(),
            chain_board_sequences: chain.iter().map(|step| step.4).collect(),
            chain_alight_sequences: chain.iter().map(|step| step.5).collect(),
            chain_durations: chain.iter().map(|step| step.6).collect(),
            chain_arrivals: chain.iter().map(|step| step.7).collect(),
            query_ns: started.elapsed().as_nanos() as f64,
            destination_seed_ns,
            origin_seed_ns,
            scan_ns,
            chain_ns,
            popped_states: 0,
            scanned_departures: stats.scanned_departures,
            relaxed_stops: stats.relaxed_stops,
            expanded_trip_runs: stats.expanded_trip_runs,
            dominated_trip_boardings: stats.dominated_trip_boardings,
            explicit_transfer_checks: stats.explicit_transfer_checks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridged_run(feeder: u32) -> TimetableKernel {
        TimetableKernel::new(TimetableKernelInput {
            stop_count: 4,
            run_count: 2,
            departure_seconds: vec![10, 30, feeder].into(),
            arrival_seconds: vec![15, 40, feeder + 5].into(),
            from_stop: vec![0, 2, 3].into(),
            to_stop: vec![1, 3, 0].into(),
            sequence: vec![3_000_000_000, 3_000_000_009, 1].into(),
            segment_trip: vec![0, 0, 1].into(),
            segment_run: vec![0, 0, 1].into(),
            continuity_break: vec![0; 3].into(),
            can_board: vec![1; 3].into(),
            can_alight: vec![1; 3].into(),
            trip_start: vec![0, 2, 3].into(),
            departure_offset: vec![0, 1, 1, 2, 3].into(),
            departure_order: vec![0, 1, 2].into(),
            transfer_offset: vec![0; 5].into(),
            transfer_to: vec![].into(),
            transfer_duration: vec![].into(),
            forbidden_same_stop: vec![0; 4].into(),
            same_stop_transfer_minimum: None,
            minimum_transfer_buffer_seconds: None,
        })
        .unwrap()
    }

    #[test]
    fn alight_before_a_new_boarding_can_replace_the_incoming_ride() {
        // Stops 0 and 1 precede a gap. The vehicle resumes at 2 at t=30.
        // Reaching stop 2 directly does not count as a ride to stop 2.
        let mut kernel = bridged_run(2);
        for (start, cap, expected) in [(0, Some(1), 1), (3, Some(2), 2), (3, None, 2)] {
            let result = kernel
                .route_scalar_csa(TimetableQueryInput {
                    origin_stops: vec![start, 2],
                    origin_walk_seconds: vec![1., 0.],
                    origin_candidate_indices: vec![5, 6],
                    destination_stops: vec![2],
                    destination_walk_seconds: vec![0.5],
                    destination_candidate_indices: vec![7],
                    departure: 0.,
                    horizon: 30.,
                    allow_pre_ride_transfers: false,
                    allow_post_ride_transfers: Some(false),
                    maximum_boardings: cap,
                })
                .unwrap();
            assert_eq!(result.best_arrival, Some(30.5));
            assert_eq!(result.best_boardings, Some(expected));
            assert_eq!(result.chain_alight_sequences.last(), Some(&3_000_000_000.5));
            assert_eq!(result.chain_trip_or_candidate[0], 5);
        }
    }

    #[test]
    fn reconstructs_full_width_sequences_and_bridges_in_source_order() {
        // A different run departs between the two segments of the first run.
        let mut kernel = bridged_run(20);
        for (stop, exit) in [(2, 3_000_000_000.5), (3, 3_000_000_009.)] {
            let route = kernel
                .route_scalar_csa(TimetableQueryInput {
                    origin_stops: vec![0],
                    origin_walk_seconds: vec![0.],
                    origin_candidate_indices: vec![7],
                    destination_stops: vec![stop],
                    destination_walk_seconds: vec![0.],
                    destination_candidate_indices: vec![8],
                    departure: 0.,
                    horizon: 60.,
                    allow_pre_ride_transfers: false,
                    allow_post_ride_transfers: None,
                    maximum_boardings: None,
                })
                .unwrap();
            assert_eq!(route.chain_trip_or_candidate, [7, 0]);
            assert_eq!(route.chain_board_sequences, [0., 3_000_000_000.]);
            assert_eq!(route.chain_alight_sequences, [0., exit]);

            // A bridge exit is processed on the outgoing connection,
            // even when other runs occur between the two connections.
            let (reverse, witness) = kernel
                .arrive_by_bounds(TimetableArriveByQueryInput {
                    origin_stops: vec![0],
                    origin_walk_seconds: vec![0.],
                    origin_candidate_indices: vec![7],
                    destination_stops: vec![stop],
                    destination_walk_seconds: vec![0.],
                    destination_candidate_indices: vec![8],
                    earliest: 0.,
                    deadline: route.best_arrival.unwrap(),
                    allow_pre_ride_transfers: false,
                    allow_post_ride_transfers: Some(false),
                    maximum_boardings: None,
                })
                .unwrap();
            assert_eq!(reverse.latest_departure, Some(10.));
            assert_eq!(witness.unwrap().best_arrival, route.best_arrival);

            // Exclude the intervening trip in a layered scenario scan.
            let overlay = kernel
                .route_overlay_many_csa(TimetableOverlayManyQueryInput {
                    origin_stops: vec![0],
                    origin_walk_seconds: vec![0.],
                    destination_offsets: vec![0, 1],
                    destination_stops: vec![stop],
                    destination_walk_seconds: vec![0.],
                    excluded_trips: vec![1],
                    departure: 0.,
                    horizon: 60.,
                    allow_pre_ride_transfers: false,
                    overlay_stop_count: 0,
                    overlay_base_stops: vec![],
                    direction_offsets: vec![0],
                    direction_stops: vec![],
                    direction_stop_offsets_seconds: vec![],
                    direction_arrival_offsets_seconds: None,
                    service_start_seconds: vec![],
                    service_end_seconds: vec![],
                    service_headway_seconds: vec![],
                    supplemental_transfer_offsets: vec![0; 5],
                    supplemental_transfer_to: vec![],
                    supplemental_transfer_duration: vec![],
                    origin_candidate_indices: Some(vec![7]),
                    destination_candidate_indices: Some(vec![8]),
                    direction_can_board: None,
                    direction_can_alight: None,
                    allow_post_ride_transfers: None,
                    maximum_boardings: Some(2),
                    certify_journey: None,
                })
                .unwrap()
                .timetable;
            assert_eq!(overlay.excluded_departures, 2);
            assert_eq!(
                overlay.chain_trip_or_candidate,
                route.chain_trip_or_candidate
            );
            assert_eq!(overlay.chain_board_sequences, route.chain_board_sequences);
            assert_eq!(overlay.chain_alight_sequences, route.chain_alight_sequences);
        }
    }
}
