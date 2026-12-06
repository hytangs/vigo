//! A per-request deadline (`deadlineMs`). A process answers one request at a
//! time, so the deadline is process-wide: long searches poll [`expired`] and
//! abandon the request with [`MESSAGE`], keeping the process and every
//! resident view for the next request.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(feature = "standalone", test))]
use std::time::Duration;
use std::time::Instant;

/// Nanoseconds after [`origin`] at which the current request expires; 0 when
/// it has no deadline.
static EXPIRES: AtomicU64 = AtomicU64::new(0);

/// The error every abandoned search returns; presentation maps it to the
/// `deadline_exceeded` code.
pub(crate) const MESSAGE: &str = "Query exceeded its deadline (deadlineMs)";

fn origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

/// Starts a deadline `limit` after `started`, or clears it.
#[cfg(any(feature = "standalone", test))]
pub(crate) fn set(started: Instant, limit: Option<Duration>) {
    let expires = limit.map_or(0, |limit| {
        (started + limit)
            .saturating_duration_since(origin())
            .as_nanos()
            .clamp(1, u64::MAX as u128) as u64
    });
    EXPIRES.store(expires, Ordering::Relaxed);
}

/// Clears the deadline when dropped.
#[cfg(any(feature = "standalone", test))]
pub(crate) struct Guard;
#[cfg(any(feature = "standalone", test))]
impl Drop for Guard {
    fn drop(&mut self) {
        EXPIRES.store(0, Ordering::Relaxed);
    }
}

/// Whether the current request has passed its deadline.
#[inline]
pub(crate) fn expired() -> bool {
    let expires = EXPIRES.load(Ordering::Relaxed);
    expires != 0 && origin().elapsed().as_nanos() >= expires as u128
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_expires_and_clears() {
        set(Instant::now(), Some(Duration::from_millis(0)));
        assert!(expired());
        {
            let _guard = Guard;
            set(Instant::now(), Some(Duration::from_secs(3600)));
            assert!(!expired());
        }
        assert!(!expired());
        set(Instant::now(), None);
        assert!(!expired());
    }
}
