//! Equal times retain walking, node, seed and witness order through
//! LabelQueueEntry's secondary ordering.
use super::LabelQueueEntry;
use crate::radix_queue::{Priority, RadixQueue};

pub(super) type SurfaceQueue = RadixQueue<LabelQueueEntry>;

impl Priority for LabelQueueEntry {
    fn priority(self) -> f64 {
        self.duration_minutes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BinaryHeap;
    #[test]
    fn matches_heap_for_monotone_float_priorities_and_all_ties() {
        let mut queue = SurfaceQueue::new();
        let mut reference = BinaryHeap::new();
        let mut random = 731_u64;
        let mut time = 0.;
        for index in 0..40_000 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let entry = LabelQueueEntry {
                label_index: index,
                duration_minutes: time + (random % 100) as f64 / 13.,
                walk_distance_m: (random % 17) as f64,
                node: (random % 11) as u32,
                seed_index: (random % 5) as u32,
            };
            queue.push(entry);
            reference.push(entry);
            if index % 3 != 0 {
                let expected = reference.pop().unwrap();
                let actual = queue.pop().unwrap();
                assert_eq!(actual.label_index, expected.label_index);
                time = expected.duration_minutes;
            }
        }
        while let Some(expected) = reference.pop() {
            assert_eq!(queue.pop().unwrap().label_index, expected.label_index);
        }
        assert!(queue.pop().is_none());
        assert!(queue.is_monotone());
    }
    #[test]
    fn preserves_heap_order_after_nonmonotone_input() {
        let mut queue = SurfaceQueue::new();
        let entry = |time, index| LabelQueueEntry {
            duration_minutes: time,
            label_index: index,
            walk_distance_m: 0.,
            node: 0,
            seed_index: 0,
        };
        queue.push(entry(3., 0));
        queue.push(entry(8., 1));
        assert_eq!(queue.pop().unwrap().label_index, 0);
        queue.push(entry(2., 2));
        queue.push(entry(9., 3));
        for index in [2, 1, 3] {
            assert_eq!(queue.pop().unwrap().label_index, index);
        }
        assert!(queue.pop().is_none());
    }
}
