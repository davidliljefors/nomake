//! Records every file and folder planning looked at, so a saved plan can be checked by stat alone.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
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
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Stamp {
    mtime: u64,
    len: u64,
}

const ZERO: Stamp = Stamp { mtime: 0, len: 0 };
const LIST_MIN: usize = if cfg!(windows) { 2 } else { 16 };

pub type Dep = (PathBuf, Stamp);

static LOG: Mutex<Option<Map<PathBuf, Stamp>>> = Mutex::new(None);

fn stamp_from_metadata(metadata: &fs::Metadata) -> Stamp {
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

#[cfg(not(test))]
fn stamp_of(path: &Path) -> Stamp {
    match fs::metadata(path) {
        Ok(metadata) => stamp_from_metadata(&metadata),
        Err(_) => ZERO,
    }
}

#[cfg(test)]
pub(crate) fn stamp_of(path: &Path) -> Stamp {
    match fs::metadata(path) {
        Ok(metadata) => stamp_from_metadata(&metadata),
        Err(_) => ZERO,
    }
}

fn fold(name: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        if name.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
            Cow::Borrowed(name)
        } else {
            Cow::Owned(name.to_lowercase())
        }
    } else {
        Cow::Borrowed(name)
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

enum Slot {
    One(usize),
    Many(Vec<usize>),
}

fn dir_unchanged(dir: &Path, items: &[(&Path, &OsStr, Stamp)]) -> bool {
    if items.len() < LIST_MIN {
        return items
            .iter()
            .all(|&(path, _, expected)| stamp_of(path) == expected);
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return items.iter().all(|&(_, _, expected)| expected == ZERO);
    };
    let mut wanted: Map<String, Slot> =
        Map::with_capacity_and_hasher(items.len(), Default::default());
    for (idx, &(_, name, _)) in items.iter().enumerate() {
        let key = fold(&name.to_string_lossy()).into_owned();
        match wanted.entry(key) {
            Entry::Vacant(e) => {
                e.insert(Slot::One(idx));
            }
            Entry::Occupied(mut e) => match e.get_mut() {
                Slot::One(first) => {
                    let prev = *first;
                    *e.get_mut() = Slot::Many(vec![prev, idx]);
                }
                Slot::Many(list) => list.push(idx),
            },
        }
    }
    let mut seen = vec![false; items.len()];
    for entry in entries.flatten() {
        if let Some(slot) = wanted.get(&*fold(&entry.file_name().to_string_lossy())) {
            let actual = match entry.file_type() {
                Ok(kind) if kind.is_file() => entry
                    .metadata()
                    .map_or(ZERO, |metadata| stamp_from_metadata(&metadata)),
                _ => stamp_of(&entry.path()),
            };
            match slot {
                Slot::One(idx) => {
                    if actual != items[*idx].2 {
                        return false;
                    }
                    seen[*idx] = true;
                }
                Slot::Many(idxs) => {
                    for &idx in idxs {
                        if actual != items[idx].2 {
                            return false;
                        }
                        seen[idx] = true;
                    }
                }
            }
        }
    }
    seen.iter()
        .zip(items)
        .all(|(&was_seen, &(_, _, expected))| was_seen || expected == ZERO)
}

pub fn unchanged(deps: &[Dep]) -> bool {
    let mut by_dir: Map<&Path, Vec<(&Path, &OsStr, Stamp)>> = Map::default();
    let mut direct: Vec<(&Path, Stamp)> = Vec::new();
    for (path, stamp) in deps {
        match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => {
                by_dir.entry(dir).or_default().push((path, name, *stamp));
            }
            _ => direct.push((path, *stamp)),
        }
    }
    if !direct
        .par_iter()
        .all(|&(path, expected)| stamp_of(path) == expected)
    {
        return false;
    }
    let groups: Vec<(&Path, Vec<(&Path, &OsStr, Stamp)>)> = by_dir.into_iter().collect();
    groups
        .par_iter()
        .all(|(dir, items)| dir_unchanged(dir, items))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_detects_file_and_dir_changes() {
        let root = std::env::temp_dir().join(format!("nomake_track_unchanged_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        let f1 = root.join("src/a.c");
        let f2 = root.join("src/b.c");
        let f3 = root.join("src/c.c");
        let missing = root.join("src/missing.c");
        let dir = root.join("src");
        fs::write(&f1, "int a = 1;\n").unwrap();
        fs::write(&f2, "int b = 2;\n").unwrap();
        fs::write(&f3, "int c = 3;\n").unwrap();

        start();
        assert!(is_file(&f1));
        assert!(is_file(&f2));
        assert!(is_file(&f3));
        assert!(!is_file(&missing));
        let deps = finish();
        assert!(unchanged(&deps));

        // 1. Modify an existing file's size/mtime.
        fs::write(&f2, "int b = 2222;\n").unwrap();
        assert!(!unchanged(&deps));
        start();
        assert!(is_file(&f1));
        assert!(is_file(&f2));
        assert!(is_file(&f3));
        assert!(!is_file(&missing));
        let deps = finish();
        assert!(unchanged(&deps));

        // 2. Missing file suddenly appears.
        fs::write(&missing, "int m = 0;\n").unwrap();
        assert!(!unchanged(&deps));
        fs::remove_file(&missing).unwrap();
        assert!(unchanged(&deps));

        // 3. Existing file disappears.
        fs::remove_file(&f3).unwrap();
        assert!(!unchanged(&deps));

        // 4. Directory entry addition invalidates tracked read_dir directory even when parent has >= LIST_MIN tracked entries.
        let other = root.join("other.toml");
        fs::write(&other, "").unwrap();
        start();
        let _ = read_dir(&dir);
        assert!(is_file(&other));
        let dir_deps = finish();
        assert!(unchanged(&dir_deps));
        fs::write(dir.join("added.c"), "int d = 4;\n").unwrap();
        assert!(!unchanged(&dir_deps));

        let _ = fs::remove_dir_all(&root);
    }
}
