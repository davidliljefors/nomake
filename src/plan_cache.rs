//! A saved plan: the graph a build would execute, reusable until something planning read has changed.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::dag::{Graph, GraphFile, GraphFileRef};
use crate::track::{self, Dep};

const MAGIC: &[u8; 8] = b"NOMKPL08";

/// Header: magic, key, fast_key (0 if none), and byte length of the dependency list that follows.
const HEADER: usize = 8 + 8 + 8 + 8;

pub struct Plan {
    pub title: String,
    pub compiler: String,
    pub graph: Graph,
    pub compdb: Option<u64>,
}

#[derive(Deserialize)]
struct Body {
    title: String,
    compiler: String,
    graph: GraphFile,
    compdb: Option<u64>,
}

#[derive(Serialize)]
struct BodyRef<'a> {
    title: &'a str,
    compiler: &'a str,
    graph: GraphFileRef<'a>,
    compdb: Option<u64>,
}

fn file(out_dir: &Path) -> PathBuf {
    out_dir.join(".nomake_plan")
}

pub fn has_plan(out_dir: &Path) -> bool {
    file(out_dir).is_file()
}

fn load_matching(out_dir: &Path, matches: impl FnOnce(u64, u64) -> bool) -> Option<Plan> {
    let bytes = fs::read(file(out_dir)).ok()?;
    if bytes.get(..8)? != MAGIC {
        return None;
    }
    let key = u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?);
    let fast_key = u64::from_le_bytes(bytes.get(16..24)?.try_into().ok()?);
    if !matches(key, fast_key) {
        return None;
    }
    let deps_len =
        usize::try_from(u64::from_le_bytes(bytes.get(24..HEADER)?.try_into().ok()?)).ok()?;
    let body_start = HEADER.checked_add(deps_len)?;
    let deps: Vec<Dep> = postcard::from_bytes(bytes.get(HEADER..body_start)?).ok()?;
    if !track::unchanged(&deps) {
        return None;
    }
    let body: Body = postcard::from_bytes(bytes.get(body_start..)?).ok()?;
    Some(Plan {
        title: body.title,
        compiler: body.compiler,
        graph: body.graph.into_graph()?,
        compdb: body.compdb,
    })
}

/// The plan saved for `key`, if everything it was made from is still as it was.
pub fn load(out_dir: &Path, key: u64) -> Option<Plan> {
    load_matching(out_dir, |k, _| k == key)
}

/// The plan saved for `fast_key`, checked without full workspace member discovery.
pub fn load_fast(out_dir: &Path, fast_key: u64) -> Option<Plan> {
    if fast_key == 0 {
        return None;
    }
    load_matching(out_dir, |_, fk| fk == fast_key)
}

/// A plan that cannot be saved only costs the next run a replan, so failures are ignored.
pub fn save(out_dir: &Path, key: u64, fast_key: Option<u64>, deps: &[Dep], plan: &Plan) {
    let Ok(deps) = postcard::to_stdvec(deps) else {
        return;
    };
    let body = BodyRef {
        title: &plan.title,
        compiler: &plan.compiler,
        graph: GraphFileRef::new(&plan.graph),
        compdb: plan.compdb,
    };
    let Ok(body) = postcard::to_stdvec(&body) else {
        return;
    };
    let mut bytes = Vec::with_capacity(HEADER + deps.len() + body.len());
    bytes.extend(MAGIC);
    bytes.extend(key.to_le_bytes());
    bytes.extend(fast_key.unwrap_or(0).to_le_bytes());
    bytes.extend((deps.len() as u64).to_le_bytes());
    bytes.extend(deps);
    bytes.extend(body);
    let path = file(out_dir);
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&temp, bytes).is_err() || fs::rename(&temp, &path).is_err() {
        let _ = fs::remove_file(&temp);
    }
}
