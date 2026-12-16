//! Persistent working set for adaptive unity (bulk) builds.
//!
//! Each package keeps an LRU queue of recently edited source files that have been ejected from
//! unity buckets so subsequent edits compile only that single file. When the queue exceeds
//! `max_standalone`, the least-recently-edited file folds back into its original bucket.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util;

pub const DEFAULT_BATCH_SIZE: usize = 8;
pub const DEFAULT_MAX_STANDALONE: usize = 16;

const MAGIC: &[u8; 8] = b"NOMKUN01";

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct UnityState {
    /// Package name -> standalone source paths ordered oldest (front) to most recently edited (back).
    pub standalone: BTreeMap<String, Vec<PathBuf>>,
}

impl UnityState {
    fn file(out_dir: &Path) -> PathBuf {
        out_dir.join(".nomake_unity")
    }

    pub fn load(out_dir: &Path) -> UnityState {
        let Ok(bytes) = fs::read(Self::file(out_dir)) else {
            return UnityState::default();
        };
        if bytes.get(..8) != Some(MAGIC.as_slice()) {
            return UnityState::default();
        }
        postcard::from_bytes(&bytes[8..]).unwrap_or_default()
    }

    pub fn save(&self, out_dir: &Path) {
        let Ok(body) = postcard::to_stdvec(self) else {
            return;
        };
        if fs::create_dir_all(out_dir).is_err() {
            return;
        }
        let mut bytes = Vec::with_capacity(MAGIC.len() + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend(body);
        let path = Self::file(out_dir);
        let temp = path.with_extension(format!("tmp{}", std::process::id()));
        if fs::write(&temp, bytes).is_err() || fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }

    pub fn is_standalone(&self, pkg: &str, src: &Path) -> bool {
        self.standalone
            .get(pkg)
            .is_some_and(|list| list.iter().any(|p| p == src))
    }

    /// Hash of the standalone *sets* (order-independent per package) so `plan_key` only invalidates
    /// when bucket membership actually changes, not when an already-standalone file bumps LRU order.
    pub fn set_fingerprint(&self) -> u64 {
        let mut bytes = Vec::new();
        for (pkg, list) in &self.standalone {
            if list.is_empty() {
                continue;
            }
            bytes.extend(pkg.as_bytes());
            bytes.push(0);
            let mut sorted: Vec<&PathBuf> = list.iter().collect();
            sorted.sort();
            for path in sorted {
                bytes.extend(path.as_os_str().as_encoded_bytes());
                bytes.push(0);
            }
        }
        util::hash(&bytes)
    }

    /// Records edited source files for `pkg` and enforces the LRU `cap`.
    /// Returns `(set_changed, order_changed)`.
    pub fn record_edited(&mut self, pkg: &str, files: &[PathBuf], cap: usize) -> (bool, bool) {
        if cap == 0 {
            let removed = self
                .standalone
                .remove(pkg)
                .is_some_and(|list| !list.is_empty());
            return (removed, removed);
        }
        let list = self.standalone.entry(pkg.to_string()).or_default();
        let mut set_changed = false;
        let mut order_changed = false;
        for file in files {
            if let Some(pos) = list.iter().position(|p| p == file) {
                if pos + 1 != list.len() {
                    let item = list.remove(pos);
                    list.push(item);
                    order_changed = true;
                }
            } else {
                list.push(file.clone());
                set_changed = true;
                order_changed = true;
            }
        }
        while list.len() > cap {
            list.remove(0);
            set_changed = true;
            order_changed = true;
        }
        if list.is_empty() {
            self.standalone.remove(pkg);
        }
        (set_changed, order_changed)
    }

    pub fn clear_pkg(&mut self, pkg: &str) -> bool {
        self.standalone.remove(pkg).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_ejects_bumps_and_evicts_at_cap() {
        let mut state = UnityState::default();
        let a = PathBuf::from("src/a.c");
        let b = PathBuf::from("src/b.c");
        let c = PathBuf::from("src/c.c");

        assert_eq!(state.record_edited("app", &[a.clone(), b.clone()], 2), (true, true));
        assert!(state.is_standalone("app", &a));
        assert!(state.is_standalone("app", &b));

        // Re-editing `a` bumps it to MRU without changing the standalone set.
        let fp_before = state.set_fingerprint();
        assert_eq!(state.record_edited("app", &[a.clone()], 2), (false, true));
        assert_eq!(state.set_fingerprint(), fp_before);

        // Editing `c` evicts `b` (now the oldest), keeping `a` and `c`.
        assert_eq!(state.record_edited("app", &[c.clone()], 2), (true, true));
        assert!(state.is_standalone("app", &a));
        assert!(!state.is_standalone("app", &b));
        assert!(state.is_standalone("app", &c));
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nomake_unity_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut state = UnityState::default();
        state.record_edited("app", &[PathBuf::from("src/a.c")], 16);
        state.save(&dir);
        let loaded = UnityState::load(&dir);
        assert_eq!(loaded, state);
        let _ = fs::remove_dir_all(&dir);
    }
}
