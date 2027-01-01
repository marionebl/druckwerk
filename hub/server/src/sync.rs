//! Small thread helpers: a clock that never jumps, an event flag and a child process that several threads may watch.
use std::io;
use std::process::{Child, ExitStatus};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Seconds on a monotonic clock. It starts high, so 0.0 reads as "long ago".
pub fn now() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    1e6 + START.elapsed().as_secs_f64()
}

pub fn sleep(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds.max(0.0)));
}

/// A panic in one request must not poison the state for all later ones.
pub trait Locked<T> {
    fn get(&self) -> MutexGuard<'_, T>;
}

impl<T> Locked<T> for Mutex<T> {
    fn get(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
pub struct Event {
    flag: Mutex<bool>,
    changed: Condvar,
}

impl Event {
    pub fn set(&self) {
        *self.flag.get() = true;
        self.changed.notify_all();
    }

    pub fn clear(&self) {
        *self.flag.get() = false;
    }

    pub fn is_set(&self) -> bool {
        *self.flag.get()
    }

    /// True when the flag is set before the time is over.
    pub fn wait(&self, seconds: f64) -> bool {
        let limit = Duration::from_secs_f64(seconds.max(0.0));
        let (flag, _) = self.changed.wait_timeout_while(self.flag.get(), limit, |set| !*set).unwrap_or_else(|e| e.into_inner());
        *flag
    }
}

/// The child stays behind a lock until it is reaped, so a signal never reaches a reused pid.
pub struct Proc {
    pub pid: u32,
    child: Mutex<Child>,
}

impl Proc {
    pub fn new(child: Child) -> Self {
        Proc { pid: child.id(), child: Mutex::new(child) }
    }

    pub fn running(&self) -> bool {
        matches!(self.child.get().try_wait(), Ok(None))
    }

    pub fn kill(&self) {
        let _ = self.child.get().kill();
    }

    pub fn terminate(&self) {
        let mut child = self.child.get();
        if matches!(child.try_wait(), Ok(None)) {
            // SAFETY: a plain signal to our own child, which is not reaped yet.
            unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGTERM) };
        }
    }

    /// None when the process still runs after `seconds`.
    pub fn wait(&self, seconds: f64) -> io::Result<Option<ExitStatus>> {
        let end = now() + seconds;
        loop {
            if let Some(status) = self.child.get().try_wait()? {
                return Ok(Some(status));
            }
            if now() >= end {
                return Ok(None);
            }
            sleep(0.02);
        }
    }

    /// Kill and wait: a killed child stays defunct until it is waited for. False when it did not end.
    pub fn reap(&self) -> bool {
        self.kill();
        !matches!(self.wait(5.0), Ok(None))
    }
}
