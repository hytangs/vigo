//! How an interrupted build worker ends.
//!
//! `vigo build` compiles in a worker process (see `supervise`). A termination
//! signal or the end of its supervisor interrupts the worker: it waits for a
//! City that is moving into place to be published or put back, then ends at
//! once, with the signal or with status 1. Its supervisor then removes what it
//! left, when no thread of the worker can still write. A worker interrupted
//! after its result is published finishes normally, so exit 0 always means
//! the City was published.
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The interruption state of one build. The process has one; tests make
/// their own.
pub(crate) struct Termination {
    /// Held while a City moves into place.
    publication: Mutex<()>,
    interrupted: AtomicBool,
    published: AtomicBool,
    #[cfg(test)]
    interrupt_before_commit: AtomicBool,
}

pub(crate) static PROCESS: Termination = Termination::new();

/// The build was interrupted before its City was published.
#[derive(Debug)]
pub(crate) struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The build was interrupted.")
    }
}

impl std::error::Error for Interrupted {}

fn lock(mutex: &Mutex<()>) -> MutexGuard<'_, ()> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Termination {
    pub(crate) const fn new() -> Self {
        Self {
            publication: Mutex::new(()),
            interrupted: AtomicBool::new(false),
            published: AtomicBool::new(false),
            #[cfg(test)]
            interrupt_before_commit: AtomicBool::new(false),
        }
    }

    /// Start moving a City into place. Fails once the build is interrupted;
    /// an interruption that arrives later waits until the City is published
    /// or put back.
    pub(crate) fn publication(&self) -> Result<Publication<'_>, Interrupted> {
        let publication = Publication {
            termination: self,
            _held: lock(&self.publication),
        };
        publication.check()?;
        Ok(publication)
    }

    pub(crate) fn interrupt(&self) {
        self.interrupted.store(true, SeqCst);
    }

    /// Interrupted, and the City is not published: the process is ending.
    fn ending(&self) -> bool {
        self.interrupted.load(SeqCst) && !self.published.load(SeqCst)
    }

    /// After an interruption, wait until no City is moving. True when the
    /// process must end now; false when the build's result was published
    /// first, and that build finishes normally. The lock stays held, so no
    /// later publication starts before the process ends.
    fn finish(&self) -> bool {
        let held = lock(&self.publication);
        if self.published.load(SeqCst) {
            return false;
        }
        std::mem::forget(held);
        true
    }

    #[cfg(test)]
    pub(crate) fn interrupt_before_commit(&self) {
        self.interrupt_before_commit.store(true, SeqCst);
    }
}

/// A City moving into place; see [`Termination::publication`].
pub(crate) struct Publication<'a> {
    termination: &'a Termination,
    _held: MutexGuard<'a, ()>,
}

impl Publication<'_> {
    /// Fails once the build is interrupted; the caller then puts back what it moved.
    pub(crate) fn check(&self) -> Result<(), Interrupted> {
        if self.termination.interrupted.load(SeqCst) {
            Err(Interrupted)
        } else {
            Ok(())
        }
    }

    /// Publish the build's result. From here an interruption no longer stops
    /// the build. Fails once the build is interrupted, and the caller keeps
    /// this publication until it has put back what it moved.
    pub(crate) fn commit(&self) -> Result<(), Interrupted> {
        #[cfg(test)]
        if self.termination.interrupt_before_commit.load(SeqCst) {
            self.termination.interrupt();
        }
        self.check()?;
        self.termination.published.store(true, SeqCst);
        Ok(())
    }
}

/// After an interruption, let the process end the way it was interrupted. A
/// step that failed because of the interruption must not exit first.
pub(crate) fn await_termination() {
    if PROCESS.ending() {
        loop {
            std::thread::park();
        }
    }
}

/// End the process with the VIGO process that started it, which keeps our
/// standard input open and never writes to it.
pub(crate) fn watch_parent() {
    std::thread::spawn(|| {
        use std::io::Read;
        let mut sink = [0u8; 64];
        let mut input = std::io::stdin().lock();
        loop {
            match input.read(&mut sink) {
                Ok(n) if n > 0 => {}
                // A termination signal interrupts this read; its watcher ends the process.
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
        PROCESS.interrupt();
        if PROCESS.finish() {
            std::process::exit(1);
        }
    });
}

/// Handle termination signals as interruptions. Elsewhere a signal ends the
/// process at once.
pub(crate) fn install() {
    #[cfg(unix)]
    unix::install();
}

#[cfg(unix)]
mod unix {
    use super::PROCESS;
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, Ordering};

    static WRITE: AtomicI32 = AtomicI32::new(-1);
    static INSTALL: Once = Once::new();
    const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

    extern "C" fn notify(signal: libc::c_int) {
        PROCESS.interrupt();
        let byte = signal as u8;
        // SAFETY: write(2) is async-signal-safe; the descriptor stays open.
        unsafe {
            libc::write(
                WRITE.load(Ordering::Relaxed),
                (&byte as *const u8).cast(),
                1,
            );
        }
    }

    /// The handler only records the signal; a watcher thread ends the process.
    pub(super) fn install() {
        INSTALL.call_once(|| {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: fds has room for both descriptors.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return;
            }
            WRITE.store(fds[1], Ordering::Relaxed);
            let read = fds[0];
            std::thread::spawn(move || {
                let mut byte = 0u8;
                // SAFETY: reads one byte into a valid buffer.
                while unsafe { libc::read(read, (&mut byte as *mut u8).cast(), 1) } != 1 {}
                if !PROCESS.finish() {
                    return;
                }
                let signal = libc::c_int::from(byte);
                // SAFETY: restoring the default action and re-raising ends
                // the process with the signal that interrupted it.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
                std::process::exit(128 + signal);
            });
            for signal in SIGNALS {
                // SAFETY: the handler is async-signal-safe.
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction =
                        notify as extern "C" fn(libc::c_int) as libc::sighandler_t;
                    libc::sigemptyset(&mut action.sa_mask);
                    // Blocking reads and writes elsewhere resume after the
                    // handler instead of failing with EINTR.
                    action.sa_flags = libc::SA_RESTART;
                    libc::sigaction(signal, &action, std::ptr::null_mut());
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interruption_waits_for_publication_and_spares_a_published_city() {
        // Interrupted while a City moves: the process ends only once it is put back.
        let termination: &'static Termination = Box::leak(Box::new(Termination::new()));
        let publication = termination.publication().unwrap();
        termination.interrupt();
        let watcher = std::thread::spawn(move || termination.finish());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !watcher.is_finished(),
            "the watcher waits for the publication"
        );
        assert!(publication.check().is_err());
        assert!(
            publication.commit().is_err(),
            "nothing is published once interrupted"
        );
        drop(publication);
        assert!(watcher.join().unwrap(), "an unpublished build ends");
        assert!(termination.ending());
        assert!(
            termination.publication.try_lock().is_err(),
            "no publication starts once the process is ending"
        );

        // Interrupted once published: the build finishes.
        let termination = Termination::new();
        termination.publication().unwrap().commit().unwrap();
        termination.interrupt();
        assert!(!termination.ending());
        assert!(!termination.finish());
        assert!(termination.publication().is_err());
    }
}
