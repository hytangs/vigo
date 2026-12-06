//! `vigo build` and `vigo build-scenarios` compile in a worker process.
//!
//! This process forwards termination signals to the worker and closes the
//! worker's standard input when its own parent ends. Once the worker has
//! ended without publishing, it removes what the worker left beside the
//! output: no thread of the worker can still write there. It then ends the
//! way the worker ended. Only a crash or SIGKILL of this process leaves files
//! for the next build to remove.
use super::publish;
use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

/// The hidden option that runs the build itself.
pub(crate) const WORKER: &str = "--supervised";

/// Run `command` in a worker and return this process's exit status.
pub(crate) fn run(command: &str, argv: &[String], output: &Path, parent_pipe: bool) -> i32 {
    #[cfg(unix)]
    unix::install();
    let worker = std::env::current_exe().and_then(|executable| {
        Command::new(executable)
            .arg(command)
            .args(argv)
            .arg(WORKER)
            .stdin(Stdio::piped())
            .spawn()
    });
    let mut worker = match worker {
        Ok(worker) => worker,
        Err(error) => {
            eprintln!("VIGO {command}: could not start the build: {error}");
            return 2;
        }
    };
    #[cfg(unix)]
    unix::forward_to(worker.id());
    // The worker ends when its input closes: with this process, or when this
    // process's own parent ends.
    let input = Arc::new(Mutex::new(worker.stdin.take()));
    if parent_pipe {
        let input = Arc::clone(&input);
        std::thread::spawn(move || {
            let mut sink = [0u8; 64];
            let mut stdin = std::io::stdin().lock();
            loop {
                match stdin.read(&mut sink) {
                    Ok(n) if n > 0 => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
            input.lock().unwrap_or_else(PoisonError::into_inner).take();
        });
    }
    let status = worker.wait();
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            eprintln!("VIGO {command}: lost the build: {error}");
            return 2;
        }
    };
    if !status.success()
        && let Err(error) = publish::recover_after(output, worker.id())
    {
        eprintln!(
            "VIGO could not clean up beside {}: {error}",
            output.display()
        );
    }
    drop(input);
    end_like(status)
}

fn end_like(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            unix::raise(signal);
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

#[cfg(unix)]
mod unix {
    use std::sync::atomic::{AtomicI32, Ordering};

    static WORKER: AtomicI32 = AtomicI32::new(0);
    static PENDING: AtomicI32 = AtomicI32::new(0);
    const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

    extern "C" fn forward(signal: libc::c_int) {
        PENDING.store(signal, Ordering::SeqCst);
        let worker = WORKER.load(Ordering::SeqCst);
        if worker > 0 {
            // SAFETY: kill(2) is async-signal-safe.
            unsafe { libc::kill(worker, signal) };
        }
    }

    pub(super) fn install() {
        for signal in SIGNALS {
            // SAFETY: the handler is async-signal-safe.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_flags = libc::SA_RESTART;
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    }

    /// Forward later signals to `worker`, and one that arrived before it started.
    pub(super) fn forward_to(worker: u32) {
        WORKER.store(worker as i32, Ordering::SeqCst);
        let pending = PENDING.load(Ordering::SeqCst);
        if pending != 0 {
            // SAFETY: signals a child this process started.
            unsafe { libc::kill(worker as i32, pending) };
        }
    }

    /// End this process with `signal`, as the worker ended.
    pub(super) fn raise(signal: libc::c_int) {
        // SAFETY: restoring the default action and re-raising ends the process.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
}
