//! Which waiting request runs next.
//!
//! The one that has waited longest for its size goes first: the wait divided
//! by the time the request is expected to take. A point route passes a waiting
//! Reach, while everything that waits keeps moving up. What requests like it
//! took before tells what one is expected to take. A request that runs is
//! never interrupted, except to cancel it.
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    time::{Duration, Instant},
};

/// Options that change how much is searched or answered.
pub(super) const OPTIONS: [&str; 14] = [
    "alternatives",
    "includeDisplaySurface",
    "includeGeometry",
    "includeIntermediateStops",
    "includeJourneys",
    "includeNodes",
    "includeStreetEdges",
    "journeyPolicy",
    "mode",
    "operation",
    "sharedLegs",
    "via",
    "waypoints",
    "windowMinutes",
];

/// What shows of a request's cost before it runs.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Class {
    /// Its kind and options.
    like: u64,
    /// Its pairs, as a power of two.
    size: u32,
}
#[derive(Clone, Copy)]
pub(super) struct Work {
    class: Class,
    pairs: usize,
    /// Seconds to expect until something like it has run.
    guess: f64,
}
impl Work {
    /// `options` are the ones of `OPTIONS` that are set, as they were sent.
    /// Only an option's presence counts, except where its value names one of
    /// a few ways to search.
    pub(super) fn new<'a>(
        kind: &str,
        options: impl Iterator<Item = (&'static str, &'a str)>,
        pairs: usize,
    ) -> Self {
        let mut like = DefaultHasher::new();
        kind.hash(&mut like);
        for (name, value) in options {
            if ["false", "null", "0", "[]", "\"\""].contains(&value) {
                continue;
            }
            name.hash(&mut like);
            if ["mode", "operation"].contains(&name) {
                value.hash(&mut like);
            }
        }
        let pairs = pairs.max(1);
        Self {
            class: Class {
                like: like.finish(),
                size: pairs.ilog2(),
            },
            pairs,
            guess: match kind {
                "info" => 0.001,
                "route" => 0.01,
                "matrix" => 0.01 + pairs as f64 * 1e-4,
                _ => 1.,
            },
        }
    }
    #[cfg(test)]
    pub(super) fn pairs(&self) -> usize {
        self.pairs
    }
}

/// Seconds that requests took, an average that follows the latest ones.
#[derive(Default)]
pub(super) struct Costs(HashMap<Class, f64>);
impl Costs {
    /// Clients choose the options, so only so many combinations are kept.
    const KEPT: usize = 512;

    pub(super) fn learn(&mut self, work: Work, took: Duration) {
        let took = took.as_secs_f64().max(1e-6);
        if let Some(cost) = self.0.get_mut(&work.class) {
            *cost = (*cost + took) / 2.;
        } else if self.0.len() < Self::KEPT {
            self.0.insert(work.class, took);
        }
    }
    pub(super) fn expected(&self, work: Work) -> f64 {
        if let Some(&cost) = self.0.get(&work.class) {
            return cost;
        }
        // The nearest size of the same kind, in proportion.
        self.0
            .iter()
            .filter(|(class, _)| class.like == work.class.like)
            .min_by_key(|(class, _)| (class.size.abs_diff(work.class.size), class.size))
            .map_or(work.guess, |(class, cost)| {
                cost * work.pairs as f64 / (1u64 << class.size) as f64
            })
    }
}

/// The oldest request lets others pass for this long, and this many of them,
/// from the first that did. So a stream of quick ones cannot hold it up.
const PASSING_TIME: Duration = Duration::from_millis(250);
const PASSING: usize = 32;

/// The requests that passed the oldest one, and since when.
#[derive(Default)]
pub(super) struct Passing(Option<(Instant, usize)>);
impl Passing {
    /// The place in `waiting`, oldest first, of the request to run now.
    pub(super) fn next(
        &mut self,
        waiting: impl Iterator<Item = (Instant, Work)>,
        costs: &Costs,
        now: Instant,
    ) -> usize {
        let mut next = 0;
        if !self
            .0
            .is_some_and(|(since, count)| count >= PASSING || now - since >= PASSING_TIME)
        {
            let mut best = (-1., f64::INFINITY);
            for (index, (since, work)) in waiting.enumerate() {
                let expected = costs.expected(work);
                let waited = now.saturating_duration_since(since).as_secs_f64();
                let turn = (waited / expected, expected);
                if turn.0 > best.0 || turn.0 == best.0 && turn.1 < best.1 {
                    (next, best) = (index, turn);
                }
            }
        }
        if next == 0 {
            self.left();
        } else {
            self.0.get_or_insert((now, 0)).1 += 1;
        }
        next
    }
    /// The oldest request is no longer waiting.
    pub(super) fn left(&mut self) {
        self.0 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(kind: &str, pairs: usize) -> Work {
        Work::new(kind, std::iter::empty(), pairs)
    }
    /// The order in which `waiting` runs when each takes what is expected.
    fn order(waiting: &[(u64, Work)], costs: &Costs) -> Vec<usize> {
        let start = Instant::now();
        let mut waiting: Vec<_> = waiting
            .iter()
            .enumerate()
            .map(|(i, &(at, work))| (i, start + Duration::from_millis(at), work))
            .collect();
        let mut now = waiting.iter().map(|w| w.1).max().unwrap();
        let (mut passing, mut order) = (Passing::default(), vec![]);
        while !waiting.is_empty() {
            let next = passing.next(waiting.iter().map(|w| (w.1, w.2)), costs, now);
            let (id, _, work) = waiting.remove(next);
            now += Duration::from_secs_f64(costs.expected(work));
            order.push(id);
        }
        order
    }

    #[test]
    fn a_quick_request_passes_a_long_one_and_a_long_wait_passes_a_short_one() {
        let (route, reach) = (work("route", 1), work("reach", 1));
        let mut costs = Costs::default();
        assert_eq!(
            order(&[(0, reach), (90, route), (99, route)], &costs),
            [1, 2, 0]
        );
        // A detailed Matrix takes its turn by what it takes, not by its pairs.
        let detailed =
            |pairs| Work::new("matrix", [("includeJourneys", "true")].into_iter(), pairs);
        costs.learn(detailed(100), Duration::from_millis(400));
        costs.learn(work("matrix", 100), Duration::from_millis(8));
        costs.learn(route, Duration::from_millis(5));
        let waiting = [(0, detailed(100)), (50, route), (60, work("matrix", 100))];
        assert_eq!(order(&waiting, &costs), [1, 2, 0]);
        // Waiting ten times as long as it takes comes before waiting twice.
        costs.learn(reach, Duration::from_millis(20));
        assert_eq!(order(&[(0, reach), (190, route)], &costs), [0, 1]);
    }

    #[test]
    fn requests_of_one_kind_keep_their_order() {
        let waiting: Vec<_> = (0..40).map(|at| (at, work("reach", 1))).collect();
        let expected: Vec<_> = (0..40).collect();
        assert_eq!(order(&waiting, &Costs::default()), expected);
    }

    #[test]
    fn a_stream_of_quick_requests_holds_the_oldest_up_only_so_long() {
        let mut costs = Costs::default();
        let (route, reach) = (work("route", 1), work("reach", 1));
        let mut waiting = vec![(0, reach)];
        waiting.extend((10..110).map(|_| (10, route)));
        waiting.push((20, route));
        costs.learn(route, Duration::from_millis(1));
        assert_eq!(order(&waiting, &costs)[PASSING], 0);
        let mut costs = Costs::default();
        costs.learn(route, Duration::from_millis(50));
        assert_eq!(order(&waiting, &costs)[5], 0);
    }

    #[test]
    fn expected_time_follows_what_like_requests_took() {
        let mut costs = Costs::default();
        assert_eq!(costs.expected(work("reach", 1)), 1.);
        costs.learn(work("matrix", 64), Duration::from_millis(64));
        assert!((costs.expected(work("matrix", 256)) - 0.256).abs() < 1e-9);
        costs.learn(work("matrix", 64), Duration::from_millis(32));
        assert!((costs.expected(work("matrix", 65)) - 0.048).abs() < 1e-9);
        // An option that is off is as good as none.
        let off = Work::new("matrix", [("includeJourneys", "false")].into_iter(), 64);
        assert!((costs.expected(off) - 0.048).abs() < 1e-9);
        for i in 0..2 * Costs::KEPT {
            let mode = format!("\"{i}\"");
            let work = Work::new("route", [("mode", mode.as_str())].into_iter(), 1);
            costs.learn(work, Duration::from_millis(1));
        }
        assert_eq!(costs.0.len(), Costs::KEPT);
    }
}
