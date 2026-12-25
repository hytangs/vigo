//! `windowChoices: "tradeoffs"`: the journeys worth choosing between when a
//! rider can leave anywhen within `windowMinutes` after the requested time,
//! or has to arrive within `windowMinutes` before it.
//!
//! - A journey stays unless another leaves as late, arrives as soon, takes as
//!   few vehicles and as little walking, and is better in one of them, in the
//!   whole minutes that riders read. Less than a minute's walk makes no
//!   difference. Leaving after the window or arriving before it earns nothing
//!   more.
//! - No journey arrives more than `alternativeSlackMinutes` after another that
//!   leaves as late, or for a deadline, leaves that much before another that
//!   arrives as soon.
//! - `expandedWalkKm` admits longer walks. A journey that needs one stays only
//!   where none within `maxWalkKm` is as good.
//! - The direct walk is a journey too: riders can start it at any time.
//!
//! One search of the timetable finds them all. Departures that repeat the same
//! lines and stops are one choice. Of more choices than a list can hold, those
//! that differ most stay.
use super::*;
use vigo_route::timetable::TradeoffWindow;

/// Nobody walks farther only to save less than this.
const LEAST_WAIT_SAVED_MINUTES: f64 = 30.;

pub(super) fn validate(q: &Value) -> Result<()> {
    let window = number(q, "windowMinutes", 0., 0., 240.)?;
    if window <= 0. || window.fract() != 0. {
        return fail("Tradeoff window choices require whole windowMinutes above 0");
    }
    if q["mode"].as_str().unwrap_or("transit") != "transit" {
        return fail("Tradeoff window choices require transit mode");
    }
    if via(q).is_some_and(|points| !points.is_empty()) {
        return fail("Tradeoff window choices cannot be combined with waypoints");
    }
    for key in ["alternatives", "alternativeRanking", "windowStepMinutes"] {
        if q.get(key).is_some() {
            return fail(format!(
                "Tradeoff window choices list every alternative; omit {key}"
            ));
        }
    }
    number(q, "alternativeSlackMinutes", 15., 0., 120.)?;
    Ok(())
}

/// The clocks a window rewards, in minutes.
#[derive(Clone, Copy)]
struct Clocks {
    arrive: bool,
    latest: f64,
    soonest: f64,
}

struct Choice {
    value: Value,
    journey: Option<TimetableMatrixJourney>,
    farther: bool,
    walking: f64,
    /// What the journey costs its rider, less being better: the minutes it
    /// arrives and leaves, rides, minutes of walking, and walking farther.
    cost: [f64; 5],
}

impl Choice {
    fn new(
        value: Value,
        journey: Option<TimetableMatrixJourney>,
        farther: bool,
        clocks: Clocks,
    ) -> Self {
        let walking = walking(&value);
        let cost = [
            arrive(&value).max(clocks.soonest).round(),
            -choice_depart(&value).min(clocks.latest).round(),
            boardings(&value) as f64,
            walking.round(),
            f64::from(u8::from(farther)),
        ];
        Self {
            value,
            journey,
            farther,
            walking,
            cost,
        }
    }

    /// What sorts before a journey may leave no reason to offer it.
    fn before(&self, other: &Self) -> Ordering {
        let clocks = |choice: &Self| [arrive(&choice.value), -choice_depart(&choice.value)];
        let order = |a: &[f64], b: &[f64]| a.partial_cmp(b).unwrap_or(Ordering::Equal);
        order(&self.cost, &other.cost)
            .then_with(|| order(&clocks(self), &clocks(other)))
            .then(self.walking.total_cmp(&other.walking))
    }

    fn trips(&self) -> Vec<(u32, u64)> {
        let legs = self.journey.iter().flat_map(|journey| &journey.legs);
        legs.filter_map(|leg| Some((leg.trip?, leg.board_sequence?.to_bits())))
            .collect()
    }
}

/// Whether `other` leaves no reason to offer `choice`.
fn needless(choice: &Choice, other: &Choice, clocks: Clocks) -> bool {
    let (own, its) = (&choice.cost, &other.cost);
    let others = [0, 1, 2, 4];
    // Less than a minute's walk is no difference.
    if others.iter().all(|&i| its[i] <= own[i]) && other.walking < choice.walking + 1. {
        // Another line may take the rider just as well.
        return others.iter().any(|&i| its[i] < own[i])
            || other.walking + 1. <= choice.walking
            || family(&choice.value) == family(&other.value);
    }
    // More walking can save so much time that no rider would wait instead.
    if other.farther && !choice.farther && other.journey.is_some() {
        let spare = journey_minutes(&other.value).max(LEAST_WAIT_SAVED_MINUTES);
        return if clocks.arrive {
            its[0] <= own[0] && choice_depart(&choice.value) + spare < choice_depart(&other.value)
        } else {
            its[1] <= own[1] && arrive(&choice.value) > arrive(&other.value) + spare
        };
    }
    false
}

/// Whether the last ride of `choice` only shortens the walk that `other` takes
/// from where that ride begins, and arrives a minute later or more.
fn walks_the_rest(choice: &Choice, other: &Choice) -> bool {
    let (rides, fewer) = (choice.trips(), other.trips());
    !fewer.is_empty()
        && rides.len() == fewer.len() + 1
        && rides.starts_with(&fewer)
        && arrive(&other.value) + 1. <= arrive(&choice.value)
}

/// The choices to list, at most `limit` that differ in lines or stops: first
/// the best by each cost, then always the one least like those listed.
fn spread(choices: Vec<Choice>, limit: usize) -> Vec<Choice> {
    let mut services: Vec<String> = choices.iter().map(|c| sequence(&c.value)).collect();
    let distinct: HashSet<_> = services.iter().cloned().collect();
    if distinct.len() <= limit {
        return choices;
    }
    let range = |i: usize| {
        let costs = choices.iter().map(|choice| choice.cost[i]);
        let least = costs.clone().fold(f64::INFINITY, f64::min);
        (costs.fold(f64::NEG_INFINITY, f64::max) - least).max(1.)
    };
    let ranges: Vec<f64> = (0..5).map(range).collect();
    let unlike = |a: &Choice, b: &Choice| -> f64 {
        let costs = a.cost.iter().zip(&b.cost).zip(&ranges);
        costs.map(|((a, b), range)| ((a - b) / range).powi(2)).sum()
    };
    let mut listed: Vec<usize> = vec![];
    let mut kept: HashSet<String> = HashSet::new();
    let mut nearest = vec![f64::INFINITY; choices.len()];
    for turn in 0.. {
        let open = (0..choices.len()).filter(|&i| !kept.contains(&services[i]));
        let next = if turn < 4 {
            let least = (0..choices.len()).min_by(|&a, &b| {
                let (a, b) = (&choices[a].cost, &choices[b].cost);
                a[turn].total_cmp(&b[turn]).then(a.partial_cmp(b).unwrap())
            });
            least.filter(|&i| !kept.contains(&services[i]))
        } else {
            open.reduce(|a, b| if nearest[b] > nearest[a] { b } else { a })
        };
        let Some(next) = next else { continue };
        kept.insert(services[next].clone());
        listed.push(next);
        if kept.len() == limit {
            break;
        }
        for (i, choice) in choices.iter().enumerate() {
            nearest[i] = nearest[i].min(unlike(choice, &choices[next]));
        }
    }
    let mut services = services.drain(..);
    choices
        .into_iter()
        .filter(|_| kept.contains(&services.next().unwrap()))
        .collect()
}

fn order(a: &Value, b: &Value, arrive_by: bool) -> Ordering {
    if arrive_by {
        choice_depart(b)
            .total_cmp(&choice_depart(a))
            .then_with(|| compare_arrival(a, b))
    } else {
        compare_arrival(a, b)
    }
}

/// What each listed journey is best at.
fn label(choices: &mut [Choice], selected: usize, arrive_by: bool) {
    let best = |key: &dyn Fn(&Value) -> f64| {
        (0..choices.len()).min_by(|&a, &b| {
            key(&choices[a].value)
                .total_cmp(&key(&choices[b].value))
                .then(a.cmp(&b))
        })
    };
    let first = if arrive_by {
        "Latest departure"
    } else {
        "Earliest arrival"
    };
    let roles = [
        (Some(selected), first),
        (best(&choice_journey_minutes), "Shortest journey"),
        (best(&|v| boardings(v) as f64), "Fewest transfers"),
        (best(&walking), "Least walking"),
    ];
    for (index, choice) in choices.iter_mut().enumerate() {
        let label = if choice.journey.is_none() {
            "Walk only"
        } else {
            let role = roles.iter().find(|(best, _)| *best == Some(index));
            role.map_or("Another route", |(_, label)| label)
        };
        choice.value["choiceLabel"] = json!(label);
        choice.value["recommended"] = json!(index == selected);
    }
}

impl City {
    /// Which candidates are within a walk of `opt.walk_m`.
    fn within_walk(&self, candidates: &Candidates, opt: &Options) -> Vec<bool> {
        let timetable = self.timetable.as_ref();
        let mut meters = candidates.evidence.iter().flat_map(|evidence| {
            let members = evidence.member_indices.iter().zip(&evidence.distances_m);
            members.filter_map(|(&member, &meters)| {
                let id = self.members.get(member as usize)?;
                timetable?.index.get(id).map(|_| meters)
            })
        });
        // Stops that a scenario adds come after the City's own.
        let seconds =
            opt.walk_m / opt.walk_speed.unwrap_or(self.speed) * 3.6 * self.padding + self.overhead;
        let own = candidates.seconds.iter();
        own.map(|&walk| match meters.next() {
            Some(meters) => meters <= opt.walk_m + 1e-6,
            None => candidates.evidence.is_none() || walk <= seconds.ceil(),
        })
        .collect()
    }

    pub(super) fn tradeoff_window(&mut self, q: &Value) -> Result<Value> {
        let started = std::time::Instant::now();
        let opt = Options::parse(q)?;
        let window = number(q, "windowMinutes", 0., 0., 240.)?;
        let slack = number(q, "alternativeSlackMinutes", 15., 0., 120.)? * 60.;
        let horizon = number(q, "horizonMinutes", 480., 1., 2880.)? * 60.;
        let km = q
            .get("expandedWalkKm")
            .map(|_| number(q, "expandedWalkKm", 2.4, 0.2, 5.))
            .transpose()?
            .filter(|_| self.metadata["accessibility"]["profile"] != "wheelchair-strict-v1");
        let center = opt.time / 60.;
        let mut activation = without_options(q);
        if !opt.arrive {
            // Service for the last departure covers the others too.
            let object = activation.as_object_mut().unwrap();
            object.remove("time");
            object.insert("timeMinutes".into(), json!(center + window));
        }
        self.activate(&activation)?;
        let wide = Options {
            walk_m: km.map_or(opt.walk_m, |km| km * 1000.),
            ..opt.clone()
        };
        let origin = self.point(&q["origin"])?;
        let destination = self.point(&q["destination"])?;
        let (a, b) = self.point_candidates(&origin, &destination, &wide)?;
        let ends = Endpoints {
            origin,
            destination,
            a,
            b,
        };
        let (clocks, window_seconds) = if opt.arrive {
            let from = (opt.time - window * 60.).max(0.);
            let clocks = Clocks {
                arrive: true,
                latest: f64::INFINITY,
                soonest: from / 60.,
            };
            let window = TradeoffWindow::Arrive {
                from,
                until: opt.time,
                earliest: (from - horizon).max(0.),
            };
            (clocks, window)
        } else {
            let until = opt.time + window * 60.;
            let clocks = Clocks {
                arrive: false,
                latest: until / 60.,
                soonest: f64::NEG_INFINITY,
            };
            let window = TradeoffWindow::Depart {
                from: opt.time,
                until,
                horizon: until + horizon,
            };
            (clocks, window)
        };
        let mut earliest_worth = f64::NEG_INFINITY;
        let mut choices = vec![];
        if !ends.a.stops.is_empty() && !ends.b.stops.is_empty() {
            let mut input = Self::matrix_input(
                std::slice::from_ref(&ends.a),
                std::slice::from_ref(&ends.b),
                &opt,
                true,
            );
            let mut usual = [0; 2];
            for (side, candidates, stops, walks) in [
                (
                    0,
                    &ends.a,
                    &mut input.origin_stops,
                    &mut input.origin_walk_seconds,
                ),
                (
                    1,
                    &ends.b,
                    &mut input.destination_stops,
                    &mut input.destination_walk_seconds,
                ),
            ] {
                let near = self.within_walk(candidates, &opt);
                usual[side] = near.iter().filter(|&&near| near).count();
                let mut ordered: Vec<usize> = (0..near.len()).collect();
                ordered.sort_by_key(|&i| !near[i]);
                *stops = ordered.iter().map(|&i| candidates.stops[i]).collect();
                *walks = ordered.iter().map(|&i| candidates.seconds[i]).collect();
            }
            let t = self.timetable.as_mut().ok_or("Timetable is not active")?;
            let Some((found, earliest)) =
                point::tradeoffs(&mut t.kernel, &input, usual, window_seconds, slack)?
            else {
                // Too much to weigh at once: try some of the window's minutes.
                // They always use the usual slack.
                let mut sampled = q.clone();
                let choices = if opt.arrive { "frontier" } else { "supported" };
                let object = sampled.as_object_mut().unwrap();
                object.insert("windowChoices".into(), json!(choices));
                object.remove("alternativeSlackMinutes");
                let mut output = self.route_journeys_inner(&sampled)?;
                if let Some(record) = output["window"].as_object_mut() {
                    let slack = point::WINDOW_ARRIVAL_SLACK_SECONDS / 60.;
                    record.insert("arrivalSlackMinutes".into(), json!(slack));
                    record.insert("sampledBecause".into(), json!("too_many_ways_to_compare"));
                }
                return Ok(output);
            };
            earliest_worth = earliest;
            let mut journeys = vec![];
            for (mut journey, farther) in found {
                super::super::corridor::simplify(t, &input, &mut journey)?;
                let detours =
                    super::super::corridor::detours(&t.kernel, &t.links, &input, &journey);
                journeys.push((journey, farther, detours));
            }
            let mut detoured = vec![];
            for (journey, farther, detours) in journeys {
                let value = self.window_ranking_journey(&journey)?;
                let catch = latest_catch(&value).unwrap_or_else(|| depart(&value));
                let start = if opt.arrive {
                    catch
                } else {
                    catch.min(center + window).max(center)
                };
                let value = retime(&value, start, Some(catch));
                choices.push(Choice::new(value, Some(journey), farther, clocks));
                detoured.push(detours);
            }
            // A journey that detours through a turnaround is offered only where
            // no other is as quick, not for fewer rides or less walking.
            let quicker = |i: usize, j: usize| {
                let (its, own): (&Choice, &Choice) = (&choices[j], &choices[i]);
                let (sooner, later) = (its.cost[0] <= own.cost[0], its.cost[1] <= own.cost[1]);
                let first = (its.cost, j) < (own.cost, i);
                i != j
                    && sooner
                    && later
                    && its.farther <= own.farther
                    && (!detoured[j] || its.cost[..2] != own.cost[..2] || first)
            };
            let kept: Vec<bool> = (0..choices.len())
                .map(|i| !detoured[i] || !(0..choices.len()).any(|j| quicker(i, j)))
                .collect();
            let mut kept = kept.into_iter();
            choices.retain(|_| kept.next().unwrap());
        }
        let earliest = earliest_transit(choices.iter().map(|choice| &choice.value));
        if !flag(q, "requireTransitRide", false)?
            && !self.weigh_walk(q, &ends, &opt, clocks, center, &mut choices)?
        {
            earliest_worth = f64::NEG_INFINITY;
        }
        choices.sort_by(Choice::before);
        let mut kept: Vec<Choice> = vec![];
        for choice in choices {
            let beaten = |other: &Choice| {
                needless(&choice, other, clocks) || km.is_some() && walks_the_rest(&choice, other)
            };
            if !kept.iter().any(beaten) {
                kept.push(choice);
            }
        }
        let mut choices = kept;
        choices.sort_by(|a, b| order(&a.value, &b.value, opt.arrive));
        let ready_count = choices.len();
        let mut choices = spread(choices, MAXIMUM_MERGED_CHOICES);
        let selected = choices.iter().position(|c| !c.farther).unwrap_or(0);
        label(&mut choices, selected, opt.arrive);
        let mut values = vec![];
        let shared_legs = flag(q, "sharedLegs", false)?;
        let mut cache = MatrixMaterializationCache::default();
        // The search has told these apart by what they ride.
        self.omit_intermediate_stops = self.unwanted_intermediate_stops;
        for Choice {
            mut value,
            journey,
            farther,
            ..
        } in choices
        {
            super::super::within_deadline()?;
            if let Some(mut journey) = journey {
                let kernel = &self.timetable.as_ref().unwrap().kernel;
                kernel.improve_interchanges(&mut journey);
                let at = if opt.arrive {
                    opt.clone()
                } else {
                    opt.at_minute(journey.departure / 60., horizon)
                };
                let mut full = self.window_journey(&ends, &journey, &at, &mut cache, true)?;
                let delta = depart(&value) - depart(&full);
                move_start(&mut full, delta);
                if shared_legs {
                    full["sharedLegAlternatives"] = self.shared_leg_alternatives(
                        &full,
                        &journey,
                        [&ends.origin, &ends.destination],
                        &at,
                        [&ends.a, &ends.b],
                    )?;
                }
                if let Value::Object(fields) = full {
                    value.as_object_mut().unwrap().extend(fields);
                }
                if let Some(km) = km.filter(|_| farther) {
                    value["expandedWalkingLimitKm"] = json!(km);
                }
            }
            values.push(value);
        }
        let mut output = match values.get(selected) {
            Some(value) => value.clone(),
            None => json!({"status":"blocked","mode":"transit","departureMinutes":center,
                "reason":if ends.a.stops.is_empty() || ends.b.stops.is_empty() {
                    "no_access"
                } else {
                    "no_path"
                },
                "access":{"origin":self.access_status(&ends.origin,"origin",&ends.a,&opt,true)?,
                    "destination":self.access_status(&ends.destination,"destination",&ends.b,&opt,true)?}}),
        };
        output["choices"] = if values.is_empty() {
            json!([output.clone()])
        } else {
            Value::Array(values)
        };
        output["selectedChoice"] = json!(selected);
        output["window"] = json!({"minutes":window,"searches":1,"coverage":"complete",
            "direction":if opt.arrive {"earlier_arrival_deadlines"} else {"later_departures"},
            "choices":"tradeoffs","arrivalSlackMinutes":slack / 60.,
            "maximumJourneys":MAXIMUM_MERGED_CHOICES,"readyCount":ready_count,
            "startMinutes":if opt.arrive { center - window } else { center },
            "endMinutes":if opt.arrive { center } else { center + window },
            "windowQueryMs":started.elapsed().as_secs_f64() * 1000.});
        if earliest_worth.is_finite() {
            output["window"]["earliestWorthMinutes"] = json!(earliest_worth / 60.);
        }
        if flag(q, "includeEarliestTransit", false)? {
            output["earliestTransit"] = earliest.unwrap_or_else(|| {
                json!({"status":"none",
                    "detail":"No scheduled transit option was found in the selected search window."})
            });
        }
        output["serviceDate"] = q["serviceDate"].clone();
        output["diagnostics"]["realtime"] = self.realtime_diagnostics();
        output["diagnostics"]["originAccess"] = json!({"candidateCount":ends.a.stops.len()});
        output["diagnostics"]["destinationAccess"] = json!({"candidateCount":ends.b.stops.len()});
        output["warnings"] = self.metadata["routingLimitations"].clone();
        Ok(output)
    }

    /// Add the direct walk where it is within the usual walk or the quickest
    /// way at the requested time, and drop the journeys it makes pointless.
    /// Returns false if it would have to begin before the day does.
    fn weigh_walk(
        &mut self,
        q: &Value,
        ends: &Endpoints,
        opt: &Options,
        clocks: Clocks,
        center: f64,
        choices: &mut Vec<Choice>,
    ) -> Result<bool> {
        if ends.origin.stop.is_some() || ends.destination.stop.is_some() {
            return Ok(true);
        }
        let preferred_km = if flag(q, "allowLongWalk", true)? {
            number(q, "maxWalkKm", 1.2, 0., 100.)?.clamp(0.05, 100.)
        } else {
            number(q, "maxWalkKm", 1.2, 0., 100.)?.clamp(0.2, 5.)
        };
        // What walking has to match to be the quickest way.
        let quickest = choices
            .iter()
            .map(|choice| {
                if clocks.arrive {
                    center - choice_depart(&choice.value)
                } else {
                    arrive(&choice.value) - center
                }
            })
            .fold(f64::INFINITY, f64::min);
        // No walk is shorter than the straight line, less a margin for edge
        // lengths measured another way: often that already settles it.
        let line =
            vigo_route::geo::haversine_km(ends.origin.coordinate, ends.destination.coordinate)
                * 0.99;
        let minutes_at_least = line / opt.walk_speed.unwrap_or(self.speed) * 60.;
        if line > preferred_km
            && minutes_at_least > quickest
            && choices
                .iter()
                .all(|choice| useful_against_walk(&choice.value, minutes_at_least))
        {
            return Ok(true);
        }
        // Only how long the walk takes matters, even if it would have to begin
        // before the day does.
        let mut at = opt.clone();
        if opt.arrive {
            at.time += 86_400.;
            at.end = at.time;
            at.start = at.time - number(q, "horizonMinutes", 480., 1., 2880.)? * 60.;
        }
        let mut request = q.clone();
        request["allowLongWalk"] = json!(true);
        let walk = self.street_route(&request, &ends.origin, &ends.destination, &at, "walk")?;
        if walk["status"] != "ready" {
            return Ok(true);
        }
        let duration = minutes(&walk, "durationMinutes");
        choices.retain(|choice| useful_against_walk(&choice.value, duration));
        let near = walk["distanceMeters"]
            .as_f64()
            .is_some_and(|meters| meters <= preferred_km * 1000. + 1e-6);
        let allowed = flag(q, "allowLongWalk", true)?;
        if near || (allowed && duration <= quickest) || choices.is_empty() && allowed {
            let start = if opt.arrive {
                center - duration
            } else {
                center
            };
            if start < 0. {
                return Ok(false);
            }
            let mut value = retime(&walk, start, None);
            value["alternativeStrategy"] = json!("long_walk_direct");
            choices.push(Choice::new(value, None, false, clocks));
        }
        Ok(true)
    }
}
