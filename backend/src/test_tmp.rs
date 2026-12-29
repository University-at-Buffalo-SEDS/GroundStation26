//! Temporary directories for tests that are removed again.
//!
//! A test station (`AppState`) can outlive its test (tasks and handles keep it
//! alive), so a `Drop` on the owner of a path is not enough: the path leaked
//! into the system temporary directory on every run.
//!
//! [`dir`] makes a new, uniquely named directory that is removed when the
//! calling thread ends. Each test runs on its own thread, so that is when the
//! test ends, also when it failed or panicked. [`process_dir`] is for
//! process-wide state (a `OnceLock` path) and is removed when the process
//! exits. Whatever is still there at exit is removed then too.
//! `scripts/check_tmp_leaks.py` checks that tests leave nothing behind.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

/// Every directory made here and not yet removed.
static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

struct ThreadOwned(Vec<PathBuf>);

impl Drop for ThreadOwned {
    fn drop(&mut self) {
        for path in self.0.drain(..) {
            remove(&path);
        }
    }
}

thread_local! {
    static OWNED: RefCell<ThreadOwned> = const { RefCell::new(ThreadOwned(Vec::new())) };
}

/// Removed now, and again at exit (it stays in [`PENDING`]): a station's
/// writer that outlived its test can make the directory again.
fn remove(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

extern "C" fn remove_pending_at_exit() {
    // try_lock: a thread stopped while holding the lock must not hang the exit.
    let mut pending = match PENDING.try_lock() {
        Ok(pending) => pending,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    for path in std::mem::take(&mut *pending) {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Set for a child test process whose parent reads its files after it exited:
/// the child then keeps its [`process_dir`]s (the parent points its `TMPDIR`
/// into a [`dir`] of its own, removed when the parent's test ends).
pub(crate) const KEEP_ENV: &str = "GS_TEST_TMP_KEEP_AT_EXIT";

/// Remove `path` (a directory) when the process exits.
pub(crate) fn remove_at_exit(path: PathBuf) {
    if std::env::var_os(KEEP_ENV).is_some() {
        return;
    }
    static AT_EXIT: Once = Once::new();
    AT_EXIT.call_once(|| {
        // SAFETY: registers a plain `extern "C"` function with no arguments.
        unsafe {
            libc::atexit(remove_pending_at_exit);
        }
    });
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(path);
}

fn create(prefix: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "{prefix}-{}-{:032x}",
        std::process::id(),
        rand::random::<u128>()
    ));
    std::fs::create_dir_all(&path).expect("create test temporary directory");
    remove_at_exit(path.clone());
    path
}

/// A new, empty directory named `<prefix>-<pid>-<random>`, removed with
/// everything in it when the calling thread (the test) ends.
///
/// Only a test's own thread (named after the test) owns it so. Made on an
/// unnamed thread or a tokio worker (a blocking-pool thread can end while the
/// test still runs), it stays until the process exits.
pub(crate) fn dir(prefix: &str) -> PathBuf {
    let path = create(prefix);
    let current = std::thread::current();
    if current
        .name()
        .is_some_and(|name| !name.starts_with("tokio-"))
    {
        // A thread that is already ending keeps it until the process exits.
        let _ = OWNED.try_with(|owned| owned.borrow_mut().0.push(path.clone()));
    }
    path
}

/// `name` in a new [`dir`].
pub(crate) fn file(prefix: &str, name: &str) -> PathBuf {
    dir(prefix).join(name)
}

/// A new, empty directory removed when the process exits.
pub(crate) fn process_dir(prefix: &str) -> PathBuf {
    create(prefix)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_directory_is_removed_when_its_thread_ends_even_after_a_panic() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let joined = std::thread::Builder::new()
            .name("a_test".into())
            .spawn(move || {
                let path = super::dir("gs-test-tmp-self");
                std::fs::write(path.join("inside"), b"x").unwrap();
                sender.send(path).unwrap();
                panic!("the test failed");
            })
            .unwrap()
            .join();
        assert!(joined.is_err());
        let path = receiver.recv().unwrap();
        assert!(!path.exists(), "{} is left behind", path.display());
    }

    #[test]
    fn directories_are_unique() {
        let (first, second) = (
            super::dir("gs-test-tmp-self"),
            super::dir("gs-test-tmp-self"),
        );
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
    }
}
