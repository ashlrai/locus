//! Helpers shared by the locus-core integration tests (`mod common;`).
#![allow(dead_code)] // each test binary uses only a subset

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Serializes process-env mutation inside this test binary (libtest runs the
/// tests of one binary on parallel threads). Every test that reads or writes
/// shared environment takes the lock for its whole scope.
pub static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Restores each mutated variable (including prior values) on drop, in
/// reverse order of mutation.
pub struct EnvGuard {
    _lock: Option<MutexGuard<'static, ()>>,
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    /// Take `ENV_LOCK`, then mutate away.
    pub fn acquire() -> Self {
        Self {
            _lock: Some(ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())),
            saved: Vec::new(),
        }
    }

    /// Guarded mutation without the lock — for code that already runs under
    /// `ENV_LOCK` (or a single-threaded test) and still wants restoration.
    pub fn unlocked() -> Self {
        Self {
            _lock: None,
            saved: Vec::new(),
        }
    }

    /// Builder style: `EnvGuard::acquire().and_set("A", "1").and_set("B", "2")`.
    pub fn and_set(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        self.set(key, value);
        self
    }

    pub fn set(&mut self, key: &str, value: impl AsRef<OsStr>) -> &mut Self {
        self.saved.push((key.to_string(), std::env::var_os(key)));
        std::env::set_var(key, value);
        self
    }

    pub fn remove(&mut self, key: &str) -> &mut Self {
        self.saved.push((key.to_string(), std::env::var_os(key)));
        std::env::remove_var(key);
        self
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..).rev() {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Open (creating when needed) a store under `path`.
pub fn open_store(path: &Path) -> locus_core::Store {
    locus_core::Store::open(path).unwrap()
}

/// Fresh temp `LOCUS_HOME` plus an open store inside it. Keep the `TempDir`
/// alive for the test's scope — dropping it removes the home.
pub fn store_home() -> (tempfile::TempDir, locus_core::Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(dir.path());
    (dir, store)
}
