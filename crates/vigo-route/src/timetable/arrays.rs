//! The arrays a search fills while it runs. They are as long as the timetable
//! has stops, runs or lines, however little of it the search visits. Each
//! thread keeps those of its last searches for the next one, which then asks
//! the system for no memory.
use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

/// What arrays can hold: every kind has a store of its own.
pub(super) trait Element: Copy + 'static {
    /// `None` while the thread ends.
    fn store<R>(with: impl FnOnce(&mut Vec<Vec<Self>>) -> R) -> Option<R>;
}

macro_rules! elements {
    ($($element:ty),+ $(,)?) => {
        $(impl Element for $element {
            fn store<R>(with: impl FnOnce(&mut Vec<Vec<Self>>) -> R) -> Option<R> {
                thread_local!(static STORE: RefCell<Vec<Vec<$element>>> = const { RefCell::new(Vec::new()) });
                STORE.try_with(|store| with(&mut store.borrow_mut())).ok()
            }
        })+
        /// Free the arrays this thread keeps.
        pub fn release_search_arrays() {
            $(let _ = <$element>::store(std::mem::take);)+
        }
    };
}
elements!(
    bool,
    u8,
    u32,
    u64,
    f64,
    [u32; 2],
    (u32, u32),
    [(f64, u32); 2]
);

/// An array on loan, which goes back when the search is done with it.
pub(super) struct Array<T: Element>(Vec<T>);

impl<T: Element> Array<T> {
    pub fn filled(len: usize, value: T) -> Self {
        let kept = T::store(|store| {
            // The smallest that is long enough, or else the longest.
            let best = (0..store.len()).min_by_key(|&i| {
                let capacity = store[i].capacity();
                (capacity < len, capacity.abs_diff(len))
            });
            best.map(|i| store.swap_remove(i))
        });
        let mut values = kept.flatten().unwrap_or_default();
        values.clear();
        values.resize(len, value);
        Self(values)
    }
}

impl<T: Element> Clone for Array<T> {
    fn clone(&self) -> Self {
        let Some(&first) = self.first() else {
            return Self(Vec::new());
        };
        let mut copy = Self::filled(self.len(), first);
        copy.copy_from_slice(self);
        copy
    }
}

impl<T: Element> Drop for Array<T> {
    fn drop(&mut self) {
        let values = std::mem::take(&mut self.0);
        if values.capacity() != 0 {
            let _ = T::store(|store| store.push(values));
        }
    }
}

impl<T: Element> Deref for Array<T> {
    type Target = [T];
    #[inline(always)]
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T: Element> DerefMut for Array<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrays_are_kept_for_the_next_search_and_filled_anew() {
        release_search_arrays();
        let kept = || u32::store(|store| store.iter().map(Vec::capacity).collect::<Vec<_>>());
        let mut long = Array::filled(1000, 7_u32);
        let short = Array::filled(10, 1_u32);
        long[999] = 9;
        let [first, second] = [long.as_ptr(), short.as_ptr()];
        drop((long, short));
        // Each finds the one of its length again, in whichever order.
        let short = Array::filled(10, 2_u32);
        let long = Array::filled(1000, 3_u32);
        assert_eq!([long.as_ptr(), short.as_ptr()], [first, second]);
        assert!(short.iter().all(|&v| v == 2) && long.iter().all(|&v| v == 3));
        assert_eq!((short.len(), long.len()), (10, 1000));
        drop((long, short));
        assert_eq!(kept().unwrap().len(), 2);
        release_search_arrays();
        assert_eq!(kept().unwrap(), Vec::<usize>::new());
    }
}
