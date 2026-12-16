//! `compile_commands.json` for clangd and friends.

use std::fs;
use std::path::Path;

use crate::dag::{Graph, NodeKind, UnityRole};
use crate::util;
use crate::Result;

const FILE: &str = "compile_commands.json";

fn json(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Everything the file depends on; node hashes already cover each compile command line.
pub fn fingerprint(graph: &Graph) -> u64 {
    let mut bytes = Vec::new();
    for node in graph
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Compile)
    {
        bytes.extend(node.hash.to_le_bytes());
        bytes.extend(node.outputs[0].as_os_str().as_encoded_bytes());
        if let Some(UnityRole::Bucket { members, .. }) = &node.unity {
            for member in members {
                bytes.extend(member.as_os_str().as_encoded_bytes());
            }
        }
    }
    for header in &graph.headers {
        bytes.extend(header.hash().to_le_bytes());
        bytes.extend(header.path.as_os_str().as_encoded_bytes());
    }
    util::hash(&bytes)
}

fn entry(graph: &Graph, file: &Path, program: &Path, args: &[String]) -> String {
    let args: Vec<String> = std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .map(|arg| json(&arg))
        .collect();
    format!(
        "  {{\"directory\": {}, \"file\": {}, \"arguments\": [{}]}}",
        json(&graph.root_dir.to_string_lossy()),
        json(&file.to_string_lossy()),
        args.join(", ")
    )
}

/// One JSON object per compiled source and per header, so clangd never has to guess a header's flags.
pub fn entries(graph: &Graph) -> Vec<String> {
    let mut sources = Vec::new();
    for node in graph
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Compile)
    {
        if let Some(UnityRole::Bucket { members, .. }) = &node.unity {
            for member in members {
                sources.push(entry(
                    graph,
                    member,
                    &node.program,
                    &node.compile_args_for(member),
                ));
            }
        } else {
            sources.push(entry(graph, &node.inputs[0], &node.program, &node.args()));
        }
    }
    let headers = graph
        .headers
        .iter()
        .map(|header| entry(graph, &header.path, header.program(), &header.args()));
    sources.into_iter().chain(headers).collect()
}

/// Writes `compile_commands.json` into `dir`, leaving the file alone when nothing changed.
pub fn write(dir: &Path, entries: &[String]) -> Result<()> {
    let text = format!("[\n{}\n]\n", entries.join(",\n"));
    let path = dir.join(FILE);
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        fs::write(path, text)?;
    }
    Ok(())
}

/// Writes the database and records its fingerprint in `stamp`; returns the number of entries.
pub fn generate(graph: &Graph, stamp: &Path) -> Result<usize> {
    let entries = entries(graph);
    write(&graph.root_dir, &entries)?;
    fs::create_dir_all(stamp.parent().unwrap())?;
    fs::write(stamp, fingerprint(graph).to_string())?;
    Ok(entries.len())
}

pub fn stamp_matches(stamp: &Path, fp: u64) -> bool {
    fs::read_to_string(stamp).ok().as_deref() == Some(fp.to_string().as_str())
}

/// Keeps an existing database current; projects that never generated one are left alone.
pub fn refresh(graph: &Graph, stamp: &Path) -> Result<()> {
    if !graph.root_dir.join(FILE).is_file() {
        return Ok(());
    }
    if !stamp_matches(stamp, fingerprint(graph)) {
        generate(graph, stamp)?;
    }
    Ok(())
}
