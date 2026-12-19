//! Monotone queue for nonnegative travel costs. IEEE-754 bits preserve
//! exact order, so no duration is rounded. Current ties are either in
//! insertion order or ordered by the caller's secondary criteria.
use std::collections::{BinaryHeap, VecDeque};

pub(crate) trait Priority: Copy + Ord {
    // Use only when insertion order already agrees with Ord on ties.
    const FIFO: bool = false;
    fn priority(self) -> f64;
}

pub(crate) struct RadixQueue<T> {
    last: u64,
    buckets: Vec<Vec<T>>,
    occupied: u64,
    heap: BinaryHeap<T>,
    fifo: VecDeque<T>,
    fallback: bool,
}

impl<T: Priority> RadixQueue<T> {
    #[cfg(test)]
    pub(crate) fn is_monotone(&self) -> bool {
        !self.fallback
    }

    pub(crate) fn new() -> Self {
        Self {
            last: 0,
            buckets: Vec::new(),
            occupied: 0,
            heap: BinaryHeap::new(),
            fifo: VecDeque::new(),
            fallback: false,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.last = 0;
        self.heap.clear();
        self.fifo.clear();
        self.occupied = 0;
        self.fallback = false;
        for bucket in &mut self.buckets {
            bucket.clear();
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.heap.capacity()
            + self.fifo.capacity()
            + self.buckets.iter().map(Vec::capacity).sum::<usize>()
    }

    #[cfg(all(feature = "standalone", not(feature = "node")))]
    pub(crate) fn bytes(&self) -> usize {
        self.buckets.capacity() * size_of::<Vec<T>>() + self.capacity() * size_of::<T>()
    }

    #[inline]
    fn key(entry: &T) -> u64 {
        if entry.priority() == 0. {
            0
        } else {
            entry.priority().to_bits()
        }
    }

    #[inline]
    fn distribute(&mut self, entry: T, key: u64) {
        let difference = key ^ self.last;
        if difference == 0 {
            if T::FIFO {
                self.fifo.push_back(entry);
            } else {
                self.heap.push(entry);
            }
        } else {
            let index = 63 - difference.leading_zeros();
            if self.buckets.is_empty() {
                self.buckets.resize_with(64, Vec::new);
            }
            self.buckets[index as usize].push(entry);
            self.occupied |= 1_u64 << index;
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, entry: T) {
        if self.fallback {
            self.heap.push(entry);
            return;
        }
        let key = Self::key(&entry);
        // Defensive fallback keeps the old behavior if a caller ever supplies
        // a nonmonotone priority, including numerical cancellation at an edge.
        if key < self.last || !entry.priority().is_finite() || entry.priority() < 0. {
            self.heap.extend(self.fifo.drain(..));
            for bucket in &mut self.buckets {
                self.heap.extend(bucket.drain(..));
            }
            self.heap.push(entry);
            self.fallback = true;
        } else {
            self.distribute(entry, key);
        }
    }

    fn ready(&mut self) -> Option<T> {
        if T::FIFO && !self.fallback {
            self.fifo.pop_front()
        } else {
            self.heap.pop()
        }
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> Option<T> {
        if let Some(entry) = self.ready() {
            return Some(entry);
        }
        if self.occupied == 0 || self.fallback {
            return None;
        }
        // Exact timestamps often occupy high radix buckets. Finding the
        // next bucket must not scan dozens of empty vectors per label.
        let index = self.occupied.trailing_zeros() as usize;
        self.occupied &= !(1_u64 << index);
        let mut entries = std::mem::take(&mut self.buckets[index]);
        // Most low radix buckets hold one exact timestamp. Return its
        // sole entry directly instead of redistributing through the heap.
        if entries.len() == 1 {
            let entry = entries.pop().unwrap();
            self.last = Self::key(&entry);
            self.buckets[index] = entries;
            return Some(entry);
        }
        self.last = entries.iter().map(Self::key).min().unwrap();
        for entry in entries.drain(..) {
            self.distribute(entry, Self::key(&entry));
        }
        // Every redistributed key differs at a lower bit, so this bucket
        // is empty and its capacity can be reused on the next timestamp.
        self.buckets[index] = entries;
        self.ready()
    }
}
