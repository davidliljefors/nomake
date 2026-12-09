//! A saved plan: the graph a build would execute, reusable until something planning read has changed.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::dag::{Graph, GraphFile};
use crate::track::{self, Dep};

const MAGIC: &[u8; 8] = b"NOMKPL03";

/// Header: magic, the key the plan was made for, and the byte length of the dependency list that follows.
const HEADER: usize = 8 + 8 + 8;

pub struct Plan {
    pub title: String,
    pub compiler: String,
    pub graph: Graph,
    pub compdb: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Body {
    title: String,
    compiler: String,
    graph: GraphFile,
    compdb: Option<u64>,
}

fn file(out_dir: &Path) -> PathBuf {
    out_dir.join(".nomake_plan")
}

/// The plan saved for `key`, if everything it was made from is still as it was.
pub fn load(out_dir: &Path, key: u64) -> Option<Plan> {
    let bytes = fs::read(file(out_dir)).ok()?;
    if bytes.get(..8)? != MAGIC || u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?) != key {
        return None;
    }
    let deps_len =
        usize::try_from(u64::from_le_bytes(bytes.get(16..HEADER)?.try_into().ok()?)).ok()?;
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

/// A plan that cannot be saved only costs the next run a replan, so failures are ignored.
pub fn save(out_dir: &Path, key: u64, deps: &[Dep], plan: &Plan) {
    let Ok(deps) = postcard::to_stdvec(deps) else {
        return;
    };
    let body = Body {
        title: plan.title.clone(),
        compiler: plan.compiler.clone(),
        graph: GraphFile::new(&plan.graph),
        compdb: plan.compdb,
    };
    let Ok(body) = postcard::to_stdvec(&body) else {
        return;
    };
    let mut bytes = Vec::with_capacity(HEADER + deps.len() + body.len());
    bytes.extend(MAGIC);
    bytes.extend(key.to_le_bytes());
    bytes.extend((deps.len() as u64).to_le_bytes());
    bytes.extend(deps);
    bytes.extend(body);
    let path = file(out_dir);
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&temp, bytes).is_err() || fs::rename(&temp, &path).is_err() {
        let _ = fs::remove_file(&temp);
    }
}
