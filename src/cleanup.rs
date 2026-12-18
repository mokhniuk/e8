//! Files a run must not leave behind when it does not finish.
//!
//! An archive is written to a temporary file and renamed when it is complete; repair
//! data is appended to an archive in place; extracted files are written where they
//! belong. If the run fails, panics or is interrupted in between, the temporary file is
//! removed, the archive is cut back to the length it had, and files not yet complete
//! are removed. Errors and panics are covered by dropping a [`Pending`]; Ctrl-C, `kill` and
//! a closed terminal by a thread that waits for the signal ([`on_interrupt`], which the
//! program starts, never the library). `kill -9` and a power cut are covered by neither.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};

enum Undo {
    Remove(PathBuf),
    Truncate(PathBuf, u64),
}

impl Undo {
    fn run(&self) {
        match self {
            Undo::Remove(p) => {
                let _ = std::fs::remove_file(p);
            }
            Undo::Truncate(p, len) => {
                if let Ok(f) = OpenOptions::new().write(true).open(p) {
                    let _ = f.set_len(*len);
                }
            }
        }
    }
}

static PENDING: Mutex<Vec<(u64, Undo)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
/// Held shared by work in progress on a file that an interrupt cuts back, exclusively by
/// the interrupt while it undoes: nothing grows the file again after it is cut.
static WRITING: RwLock<()> = RwLock::new(());
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Do `work` on a file that an interrupt may cut back (writing past its old end, or
/// reading what was written there): an interrupt waits until it is done, and once one
/// has come no more work starts. Keep it short.
pub fn guarded<T, E: From<std::io::Error>>(work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let _shared = WRITING.read().unwrap_or_else(|e| e.into_inner());
    if STOPPING.load(Ordering::SeqCst) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "interrupted").into());
    }
    work()
}

/// Make a new file at `path` with `make`, which creates it (and never opens a file that
/// was already there), and have it removed unless the work finishes. Making the file and
/// putting it on the list happen together, before an interrupt or after it: no file
/// made here outlives an interrupt.
pub fn create<T>(path: &Path, make: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<(T, Pending)> {
    guarded(|| {
        let made = make()?;
        Ok((made, Pending::remove(path)))
    })
}

/// When an interrupt is being handled, wait for it to end the program; otherwise
/// return. For the program to call before it exits on an error: work that an interrupt
/// stopped fails, and exiting then would cut the cleanup short.
pub fn wait_if_interrupted() {
    if STOPPING.load(Ordering::SeqCst) {
        loop {
            std::thread::park();
        }
    }
}

fn pending() -> MutexGuard<'static, Vec<(u64, Undo)>> {
    // a panic while the list was locked leaves the list itself intact
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Unfinished work on a file. Dropping it undoes the work; [`Pending::finish`] keeps it.
pub struct Pending(u64);

impl Pending {
    /// `path` is being written and is to be removed unless the work finishes.
    pub fn remove(path: &Path) -> Pending {
        Self::new(Undo::Remove(absolute(path)))
    }

    /// `path` is being extended and is to be cut back to `len` bytes unless the work
    /// finishes.
    pub fn truncate(path: &Path, len: u64) -> Pending {
        Self::new(Undo::Truncate(absolute(path), len))
    }

    fn new(undo: Undo) -> Pending {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        pending().push((id, undo));
        Pending(id)
    }

    /// Take the file off the list without undoing anything (it was never this run's to
    /// undo, or the work on it is complete).
    pub fn keep(self) {
        pending().retain(|(id, _)| *id != self.0);
        std::mem::forget(self);
    }

    /// Run the last step of the work (renaming the temporary file into place, say) and,
    /// if it succeeds, keep the file. An interrupt comes before the step or after it,
    /// never between the step and the file being taken off the list; it waits for the
    /// step, which must therefore be short.
    pub fn finish<T, E>(self, last: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let mut list = pending();
        let done = last()?; // on failure `self` is dropped, which undoes the work
        list.retain(|(id, _)| *id != self.0);
        Ok(done)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut list = pending();
        if let Some(i) = list.iter().position(|(id, _)| *id == self.0) {
            list.swap_remove(i).1.run();
        }
    }
}

/// The path as it is now, whatever the working directory is later.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// From now on SIGINT (Ctrl-C), SIGTERM and SIGHUP undo all unfinished work and end the
/// program by that signal, as if it had not been caught (so a shell stops a loop on
/// Ctrl-C, and sees status 128 + signal). Call it first thing in `main`: the
/// signals are blocked in the calling thread and in every thread started after it, and
/// one thread waits for them. Waiting in a thread, rather than in a signal handler,
/// lets the cleanup take the lock and call anything it needs.
pub fn on_interrupt() {
    // SAFETY: libc calls on a signal set that lives in this function; the set is plain
    // data and is copied into the thread.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut set, sig);
        }
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return;
        }
        let waiter = std::thread::Builder::new().name("signals".into()).spawn(move || {
            let mut sig = 0;
            if libc::sigwait(&set, &mut sig) != 0 {
                return;
            }
            // No work on a file starts from now on, and the work under way ends first.
            STOPPING.store(true, Ordering::SeqCst);
            let _alone = WRITING.write().unwrap_or_else(|e| e.into_inner());
            // Holding the lock to the end: a finish() under way completes first, and
            // nothing can be put on the list after it has been undone.
            let list = pending();
            for (_, undo) in list.iter() {
                undo.run();
            }
            // die of the signal itself: its usual action, delivered to this thread
            libc::signal(sig, libc::SIG_DFL);
            let mut one: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut one);
            libc::sigaddset(&mut one, sig);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &one, std::ptr::null_mut());
            libc::raise(sig);
            std::process::exit(128 + sig);
        });
        if waiter.is_err() {
            // nobody would ever take the signals: give them their usual meaning back
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn unfinished_work_is_undone_and_finished_work_kept() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, c) = (t.path().join("a"), t.path().join("b"), t.path().join("c"));
        for p in [&a, &b, &c] {
            fs::write(p, b"0123456789").unwrap();
        }

        drop(Pending::remove(&a));
        assert!(!a.exists());

        let grown = Pending::truncate(&b, 4);
        fs::write(&b, b"0123456789 and more").unwrap();
        drop(grown);
        assert_eq!(fs::read(&b).unwrap(), b"0123");

        // finished: kept; a last step that fails: undone
        Pending::remove(&c).finish(|| Ok::<_, ()>(())).unwrap();
        assert!(c.exists());
        assert!(Pending::remove(&c).finish(|| Err::<(), _>("rename failed")).is_err());
        assert!(!c.exists());

        // kept: taken off the list as it is, and nothing later undoes it
        fs::write(&c, b"someone else's").unwrap();
        Pending::remove(&c).keep();
        drop(Pending::remove(&a));
        assert_eq!(fs::read(&c).unwrap(), b"someone else's");
        assert!(!pending().iter().any(|(_, u)| matches!(u, Undo::Remove(p) if p.ends_with("c"))));
    }

    #[test]
    fn a_panic_undoes_the_work() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        let r = std::panic::catch_unwind(|| {
            let _p = Pending::remove(&a);
            fs::write(&a, b"half").unwrap();
            panic!("worker died");
        });
        assert!(r.is_err() && !a.exists());
    }
}
