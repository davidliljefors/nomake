//! Records every file and folder planning looked at, so a saved plan can be checked by stat alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::util::Map;

/// What a stat says about a path; a path that does not exist is all zeroes.
/// A folder's mtime changes when entries are added, removed or renamed, which is all a listing depends on.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    mtime: u64,
    len: u64,
}

pub type Dep = (PathBuf, Stamp);

static LOG: Mutex<Option<Map<PathBuf, Stamp>>> = Mutex::new(None);

fn stamp_of(path: &Path) -> Stamp {
    let Ok(metadata) = fs::metadata(path) else {
        return Stamp { mtime: 0, len: 0 };
    };
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos() as u64);
    Stamp {
        mtime,
        len: metadata.len(),
    }
}

/// Starts recording; until then every call below just forwards to `std::fs`.
pub fn start() {
    *LOG.lock().unwrap() = Some(Map::default());
}

/// Stops recording and returns what was seen. Each path keeps the stamp from its first sighting,
/// so a change made while planning is noticed by the next run instead of being baked in.
pub fn finish() -> Vec<Dep> {
    let log = LOG.lock().unwrap().take().unwrap_or_default();
    let mut deps: Vec<Dep> = log.into_iter().collect();
    deps.sort_by(|a, b| a.0.cmp(&b.0));
    deps
}

pub fn note(path: &Path) {
    let seen = match LOG.lock().unwrap().as_ref() {
        Some(log) => log.contains_key(path),
        None => return,
    };
    if seen {
        return;
    }
    let stamp = stamp_of(path);
    if let Some(log) = LOG.lock().unwrap().as_mut() {
        log.entry(path.to_path_buf()).or_insert(stamp);
    }
}

/// Overwrites any recorded stamp for `path` with its current stat when tracking is active.
pub fn refresh(path: &Path) {
    if LOG.lock().unwrap().is_none() {
        return;
    }
    let stamp = stamp_of(path);
    if let Some(log) = LOG.lock().unwrap().as_mut() {
        log.insert(path.to_path_buf(), stamp);
    }
}

pub fn unchanged(deps: &[Dep]) -> bool {
    deps.par_iter()
        .all(|(path, stamp)| stamp_of(path) == *stamp)
}

pub fn read_dir(path: &Path) -> io::Result<fs::ReadDir> {
    note(path);
    fs::read_dir(path)
}

pub fn read_to_string(path: &Path) -> io::Result<String> {
    note(path);
    fs::read_to_string(path)
}

pub fn is_file(path: &Path) -> bool {
    note(path);
    path.is_file()
}

pub fn is_dir(path: &Path) -> bool {
    note(path);
    path.is_dir()
}
