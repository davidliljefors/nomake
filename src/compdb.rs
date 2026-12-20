//! `compile_commands.json` for clangd and friends.

use std::fs;
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;

use crate::dag::{Args, CompileCfg, DepStyle, Graph, Header, Node, NodeKind, UnityRole};
use crate::toolchain::SourceLang;
use crate::track::{self, Dep};
use crate::util::{self, Map};
use crate::Result;

const FILE: &str = "compile_commands.json";
const CACHE_MAGIC: &[u8; 8] = b"NOMKCD01";
const CACHE_HEADER: usize = 8 + 8 + 8 + 8;

fn push_json_str_inner(out: &mut String, text: &str) {
    let bytes = text.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\\' || b == b'"' {
            out.push_str(&text[start..i]);
            out.push('\\');
            out.push(b as char);
            start = i + 1;
        }
    }
    out.push_str(&text[start..]);
}

fn push_json_str(out: &mut String, text: &str) {
    out.push('"');
    push_json_str_inner(out, text);
    out.push('"');
}

fn push_json_path(out: &mut String, path: &Path) {
    push_json_str(out, &path.to_string_lossy());
}

/// Everything the file depends on; node hashes already cover each compile command line.
pub fn fingerprint(graph: &Graph) -> u64 {
    let mut h = util::hasher();
    for node in graph
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Compile)
    {
        h.write(&node.hash.to_le_bytes());
        h.write(node.outputs[0].as_os_str().as_encoded_bytes());
        if let Some(UnityRole::Bucket { members, .. }) = &node.unity {
            for member in members {
                h.write(member.as_os_str().as_encoded_bytes());
            }
        }
    }
    for header in &graph.headers {
        h.write(&header.hash().to_le_bytes());
        h.write(header.path.as_os_str().as_encoded_bytes());
    }
    h.finish()
}

fn entry_count(graph: &Graph) -> usize {
    let sources: usize = graph
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Compile)
        .map(|node| match &node.unity {
            Some(UnityRole::Bucket { members, .. }) => members.len(),
            _ => 1,
        })
        .sum();
    sources + graph.headers.len()
}

struct ArgTemplate {
    before_src: String,
    after_file: String,
    msvc: bool,
}

impl ArgTemplate {
    fn build(program: &Path, cfg: &CompileCfg, lang: SourceLang, is_header: bool) -> Self {
        let (prefix, suffix, msvc) = cfg.compdb_parts(lang, is_header);
        let mut before_src = String::with_capacity(64 + prefix.len() * 16);
        before_src.push_str(", \"arguments\": [");
        push_json_path(&mut before_src, program);
        for arg in &prefix {
            before_src.push_str(", ");
            push_json_str(&mut before_src, arg);
        }
        before_src.push_str(", ");

        let mut after_file = String::with_capacity(16 + suffix.len() * 48);
        for arg in &suffix {
            after_file.push_str(", ");
            push_json_str(&mut after_file, arg);
        }
        after_file.push_str("]}");

        Self {
            before_src,
            after_file,
            msvc,
        }
    }
}

enum EntryRef<'a> {
    Source { node: &'a Node, src: &'a Path },
    Header(&'a Header),
}

fn push_template_args_body(
    out: &mut String,
    tmpl: &ArgTemplate,
    src: &Path,
    obj: &Path,
    depfile: &Path,
) {
    out.push_str(&tmpl.before_src);
    push_json_path(out, src);
    if tmpl.msvc {
        out.push_str(", \"/Fo:");
        push_json_str_inner(out, &obj.to_string_lossy());
        out.push('"');
    } else {
        out.push_str(", \"-o\", ");
        push_json_path(out, obj);
        out.push_str(", \"-MMD\", \"-MP\", \"-MF\", ");
        push_json_path(out, depfile);
    }
    out.push_str(&tmpl.after_file);
}

/// Renders `compile_commands.json` and returns `(json, entry_count)`.
pub(crate) fn render(graph: &Graph) -> (String, usize) {
    let mut dir_prefix = String::with_capacity(128);
    dir_prefix.push_str("  {\"directory\": ");
    push_json_path(&mut dir_prefix, &graph.root_dir);
    dir_prefix.push_str(", \"file\": ");

    let mut template_jobs: Vec<((usize, u8, bool), &Path, &CompileCfg, SourceLang, bool)> =
        Vec::new();
    let mut seen_keys: Map<(usize, u8, bool), usize> = Map::default();
    let mut items: Vec<EntryRef<'_>> =
        Vec::with_capacity(graph.nodes.len() + graph.headers.len());

    for node in &graph.nodes {
        if node.kind != NodeKind::Compile {
            continue;
        }
        if let Args::Compile { cfg, lang } = &node.args {
            let key = (Arc::as_ptr(cfg) as usize, *lang as u8, false);
            if !seen_keys.contains_key(&key) {
                seen_keys.insert(key, template_jobs.len());
                template_jobs.push((key, &node.program, cfg, *lang, false));
            }
        }
        if let Some(UnityRole::Bucket { members, .. }) = &node.unity {
            for member in members {
                items.push(EntryRef::Source { node, src: member });
            }
        } else {
            items.push(EntryRef::Source {
                node,
                src: &node.inputs[0],
            });
        }
    }

    for header in &graph.headers {
        let cfg = header.cfg();
        let key = (Arc::as_ptr(cfg) as usize, SourceLang::Cxx as u8, true);
        if !seen_keys.contains_key(&key) {
            seen_keys.insert(key, template_jobs.len());
            template_jobs.push((key, header.program(), cfg, SourceLang::Cxx, true));
        }
        items.push(EntryRef::Header(header));
    }

    let templates: Vec<((usize, u8, bool), ArgTemplate)> = template_jobs
        .into_par_iter()
        .map(|(key, program, cfg, lang, is_header)| {
            (key, ArgTemplate::build(program, cfg, lang, is_header))
        })
        .collect();
    let template_map: Map<(usize, u8, bool), ArgTemplate> = templates.into_iter().collect();

    let chunks: Vec<String> = items
        .par_chunks(256)
        .map(|chunk| {
            let mut buf = String::with_capacity(chunk.len() * 900);
            for (idx, item) in chunk.iter().enumerate() {
                if idx > 0 {
                    buf.push_str(",\n");
                }
                match item {
                    EntryRef::Source { node, src } => {
                        buf.push_str(&dir_prefix);
                        push_json_path(&mut buf, src);
                        match &node.args {
                            Args::Compile { cfg, lang } => {
                                let key = (Arc::as_ptr(cfg) as usize, *lang as u8, false);
                                let tmpl = &template_map[&key];
                                let depfile = match &node.dep_style {
                                    DepStyle::Gcc(path) => path.as_path(),
                                    _ => Path::new(""),
                                };
                                push_template_args_body(
                                    &mut buf,
                                    tmpl,
                                    src,
                                    &node.outputs[0],
                                    depfile,
                                );
                            }
                            Args::Fixed(args) => {
                                buf.push_str(", \"arguments\": [");
                                push_json_path(&mut buf, &node.program);
                                for arg in args {
                                    buf.push_str(", ");
                                    push_json_str(&mut buf, arg);
                                }
                                buf.push_str("]}");
                            }
                        }
                    }
                    EntryRef::Header(header) => {
                        buf.push_str(&dir_prefix);
                        push_json_path(&mut buf, &header.path);
                        let key = (
                            Arc::as_ptr(header.cfg()) as usize,
                            SourceLang::Cxx as u8,
                            true,
                        );
                        let tmpl = &template_map[&key];
                        let depfile = header.obj().with_extension("d");
                        push_template_args_body(
                            &mut buf,
                            tmpl,
                            &header.path,
                            header.obj(),
                            &depfile,
                        );
                    }
                }
            }
            buf
        })
        .collect();

    let total = 5
        + chunks.iter().map(String::len).sum::<usize>()
        + chunks.len().saturating_sub(1) * 2;
    let mut out = String::with_capacity(total);
    out.push_str("[\n");
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx > 0 {
            out.push_str(",\n");
        }
        out.push_str(chunk);
    }
    out.push_str("\n]\n");
    (out, items.len())
}

fn generate_with_fp(graph: &Graph, stamp: &Path, fp: u64) -> Result<usize> {
    let path = graph.root_dir.join(FILE);
    let existed = path.is_file();
    if existed && stamp_matches(stamp, fp) {
        return Ok(entry_count(graph));
    }
    let (text, count) = render(graph);
    if !existed || fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
        fs::write(&path, &text)?;
    }
    fs::create_dir_all(stamp.parent().unwrap())?;
    fs::write(stamp, fp.to_string())?;
    Ok(count)
}

/// Writes the database and records its fingerprint in `stamp`; returns `(entry_count, fingerprint)`.
pub fn generate_tracked(graph: &Graph, stamp: &Path) -> Result<(usize, u64)> {
    let fp = fingerprint(graph);
    let count = generate_with_fp(graph, stamp, fp)?;
    Ok((count, fp))
}

fn cache_file(out_dir: &Path) -> PathBuf {
    out_dir.join(".nomake_compdb_cache")
}

/// Returns cached entry count when `key`, `stamp`, and all tracked manifest/source/header stats still match.
pub fn load_cached(out_dir: &Path, key: u64, stamp: &Path) -> Option<usize> {
    let bytes = fs::read(cache_file(out_dir)).ok()?;
    if bytes.get(..8)? != CACHE_MAGIC {
        return None;
    }
    let saved_key = u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?);
    if saved_key != key {
        return None;
    }
    let fp = u64::from_le_bytes(bytes.get(16..24)?.try_into().ok()?);
    let count = usize::try_from(u64::from_le_bytes(bytes.get(24..CACHE_HEADER)?.try_into().ok()?)).ok()?;
    if !stamp_matches(stamp, fp) {
        return None;
    }
    let deps: Vec<Dep> = postcard::from_bytes(bytes.get(CACHE_HEADER..)?).ok()?;
    if !track::unchanged(&deps) {
        return None;
    }
    Some(count)
}

/// Saves the tracked stat dependency list for `compdb`; errors are ignored like `plan_cache::save`.
pub fn save_cache(out_dir: &Path, key: u64, fp: u64, count: usize, deps: &[Dep]) {
    let Ok(deps) = postcard::to_stdvec(deps) else {
        return;
    };
    if fs::create_dir_all(out_dir).is_err() {
        return;
    }
    let mut bytes = Vec::with_capacity(CACHE_HEADER + deps.len());
    bytes.extend(CACHE_MAGIC);
    bytes.extend(key.to_le_bytes());
    bytes.extend(fp.to_le_bytes());
    bytes.extend((count as u64).to_le_bytes());
    bytes.extend(deps);
    let path = cache_file(out_dir);
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&temp, bytes).is_err() || fs::rename(&temp, &path).is_err() {
        let _ = fs::remove_file(&temp);
    }
}

pub fn stamp_matches(stamp: &Path, fp: u64) -> bool {
    fs::read_to_string(stamp).ok().as_deref() == Some(fp.to_string().as_str())
}

/// Keeps an existing database current; projects that never generated one are left alone.
pub fn refresh(graph: &Graph, stamp: &Path) -> Result<()> {
    if !graph.root_dir.join(FILE).is_file() {
        return Ok(());
    }
    let fp = fingerprint(graph);
    if !stamp_matches(stamp, fp) {
        generate_with_fp(graph, stamp, fp)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Os;
    use crate::dag;
    use crate::scanner;
    use crate::toolchain::{Family, Toolchain};
    use crate::unity::UnityState;

    fn json_ref(text: &str) -> String {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }

    fn entry_ref(graph: &Graph, file: &Path, program: &Path, args: &[String]) -> String {
        let args: Vec<String> = std::iter::once(program.to_string_lossy().into_owned())
            .chain(args.iter().cloned())
            .map(|arg| json_ref(&arg))
            .collect();
        format!(
            "  {{\"directory\": {}, \"file\": {}, \"arguments\": [{}]}}",
            json_ref(&graph.root_dir.to_string_lossy()),
            json_ref(&file.to_string_lossy()),
            args.join(", ")
        )
    }

    fn entries_ref(graph: &Graph) -> Vec<String> {
        let mut sources: Vec<String> = graph
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Compile)
            .flat_map(|node| {
                let mut list = Vec::new();
                if let Some(UnityRole::Bucket { members, .. }) = &node.unity {
                    for member in members {
                        list.push(entry_ref(
                            graph,
                            member,
                            &node.program,
                            &node.compile_args_for(member),
                        ));
                    }
                } else {
                    list.push(entry_ref(graph, &node.inputs[0], &node.program, &node.args()));
                }
                list
            })
            .collect();
        let headers: Vec<String> = graph
            .headers
            .iter()
            .map(|header| entry_ref(graph, &header.path, header.program(), &header.args()))
            .collect();
        sources.extend(headers);
        sources
    }

    fn setup_sample_workspace(root: &Path) -> Vec<std::path::PathBuf> {
        let _ = fs::remove_dir_all(root);
        let dep = root.join("dep");
        let app = root.join("app");
        let suite = root.join("suite");
        fs::create_dir_all(dep.join("include")).unwrap();
        fs::create_dir_all(dep.join("src")).unwrap();
        fs::create_dir_all(app.join("src")).unwrap();
        fs::create_dir_all(suite.join("src")).unwrap();

        fs::write(
            root.join("nomake.toml"),
            "[workspace]\nmembers = [\"dep\", \"app\", \"suite\"]\n",
        )
        .unwrap();
        fs::write(
            dep.join("nomake.toml"),
            "[package]\nname = \"dep\"\ntype = \"static\"\n\
             [include]\npublic = [\"include\"]\nprivate = [\"src\"]\n\
             [build]\ndefines = [\"PRIV=\\\"a b\\\"\"]\npublic_defines = [\"PUB=1\"]\n",
        )
        .unwrap();
        fs::write(dep.join("include/dep.h"), "#pragma once\nint dep_fn();\n").unwrap();
        fs::write(dep.join("src/dep_priv.h"), "#pragma once\n").unwrap();
        fs::write(dep.join("src/dep.c"), "int dep_fn(void) { return 1; }\n").unwrap();

        fs::write(
            app.join("nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n\
             [build]\npch = \"src/pch.h\"\nflags = [\"-DFOO=1\"]\n\
             unity = { batch_size = 2 }\n\
             [dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .unwrap();
        fs::write(app.join("src/pch.h"), "#pragma once\n#include <dep.h>\n").unwrap();
        fs::write(app.join("src/a.cpp"), "int a() { return dep_fn(); }\n").unwrap();
        fs::write(app.join("src/b.cpp"), "int b() { return 2; }\n").unwrap();
        fs::write(app.join("src/c.c"), "int c_fn(void) { return 3; }\n").unwrap();
        fs::write(
            app.join("src/main.cpp"),
            "int a(); int b(); int c_fn();\nint main() { return a() + b() + c_fn(); }\n",
        )
        .unwrap();

        fs::write(
            suite.join("nomake.toml"),
            "[package]\nname = \"suite\"\ntype = \"test\"\n\
             [dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .unwrap();
        fs::write(
            suite.join("src/t.cpp"),
            "#include <nomake/tests.h>\nTEST(ok) { TEST_CHECK(dep_fn() == 1); }\n",
        )
        .unwrap();

        vec![dep, app, suite]
    }

    #[test]
    fn render_matches_reference_entries_across_dialects_unity_and_headers() {
        let root =
            std::env::temp_dir().join(format!("nomake_compdb_render_{}", std::process::id()));
        let roots = setup_sample_workspace(&root);
        let unity = UnityState::default();

        let cases = [
            (Toolchain::for_tests(Family::Clang), Os::host(), false),
            (Toolchain::for_tests(Family::Msvc), Os::host(), true),
            (
                Toolchain::for_tests_on(Family::Clang, Os::Linux),
                Os::Linux,
                false,
            ),
        ];

        for (tc, os, release) in cases {
            let ws = scanner::load_project(&root, &roots, &roots, false, None, os).unwrap();
            let out_dir = root.join("build").join(format!("{:?}", tc.family));
            let graph = dag::build_with_host(
                &ws,
                &tc,
                None,
                release,
                &root,
                &out_dir,
                &unity,
                false,
            )
            .unwrap();
            let expected_list = entries_ref(&graph);
            let expected = format!("[\n{}\n]\n", expected_list.join(",\n"));
            let (actual, count) = render(&graph);
            assert_eq!(count, expected_list.len());
            assert_eq!(actual, expected, "mismatch for {:?}", tc.family);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_for_compdb_matches_full_graph_fingerprint_and_json() {
        let root =
            std::env::temp_dir().join(format!("nomake_compdb_fast_{}", std::process::id()));
        let roots = setup_sample_workspace(&root);
        let ws = scanner::load_project(&root, &roots, &roots, false, None, Os::host()).unwrap();
        let unity = UnityState::default();

        for family in [Family::Clang, Family::Msvc] {
            for no_unity in [false, true] {
                let tc = Toolchain::for_tests(family);
                let out_dir = root.join("build").join(format!("{family:?}_{no_unity}"));
                let full = dag::build_with_host(
                    &ws,
                    &tc,
                    None,
                    false,
                    &root,
                    &out_dir,
                    &unity,
                    no_unity,
                )
                .unwrap();
                let fast = dag::build_for_compdb(
                    &ws,
                    &tc,
                    None,
                    false,
                    &root,
                    &out_dir,
                    &unity,
                    no_unity,
                )
                .unwrap();
                assert_eq!(
                    fingerprint(&fast),
                    fingerprint(&full),
                    "fingerprint mismatch for {family:?} no_unity={no_unity}"
                );
                assert_eq!(
                    render(&fast),
                    render(&full),
                    "json mismatch for {family:?} no_unity={no_unity}"
                );
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn compdb_cache_roundtrips_and_invalidates_on_stamp_or_dep_change() {
        let root = std::env::temp_dir().join(format!("nomake_compdb_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        let out_dir = root.join("build").join("arm64-debug");
        fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("main.c");
        fs::write(&src, "int main(void) { return 0; }\n").unwrap();

        let stamp = root.join("build").join(".nomake_compdb");
        let fp = 0x1234_5678_9abc_def0u64;
        fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        fs::write(&stamp, fp.to_string()).unwrap();

        let deps = vec![(src.clone(), track::stamp_of(&src))];
        let key = 0xfeed_face_cafe_beefu64;
        save_cache(&out_dir, key, fp, 42, &deps);

        assert_eq!(load_cached(&out_dir, key, &stamp), Some(42));
        assert_eq!(load_cached(&out_dir, key + 1, &stamp), None);

        fs::write(&stamp, (fp + 1).to_string()).unwrap();
        assert_eq!(load_cached(&out_dir, key, &stamp), None);

        fs::write(&stamp, fp.to_string()).unwrap();
        assert_eq!(load_cached(&out_dir, key, &stamp), Some(42));

        fs::write(&src, "int main(void) { return 1; }\n").unwrap();
        assert_eq!(load_cached(&out_dir, key, &stamp), None);

        let _ = fs::remove_dir_all(&root);
    }
}
