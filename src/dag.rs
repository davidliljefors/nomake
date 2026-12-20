use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::config::{Crt, Generate, Kind};
use crate::scanner::{Pkg, Workspace};
use crate::toolchain::{CompileSpec, Family, Launch, LinkSpec, Pch, SourceLang, Toolchain};
use crate::unity::UnityState;
use crate::util::{self, rel_str};
use crate::Result;

mod cache;

pub use cache::{GraphFile, GraphFileRef};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    Generate,
    Compile,
    Resource,
    Archive,
    Link,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum DepStyle {
    None,
    /// Makefile-style depfile written by `-MMD -MF`.
    Gcc(PathBuf),
    /// `/showIncludes` on stdout.
    Msvc,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Edge {
    pub node: usize,
    /// Must finish first, but does not by itself make this node dirty.
    pub order_only: bool,
}

/// What every compile in a package shares; the per-file command line is only assembled when the compile runs.
pub struct CompileCfg {
    tc: Arc<Toolchain>,
    std: String,
    includes: Vec<PathBuf>,
    defines: Vec<String>,
    flags: Vec<String>,
    release: bool,
    /// How the C runtime is linked.
    crt: Crt,
    /// (header name as included, precompiled output) that C++ sources use.
    pch: Option<(String, PathBuf)>,
    /// Hash of the command line with the per-file parts blanked out.
    hash: u64,
}

impl CompileCfg {
    fn spec<'a>(
        &'a self,
        src: &'a Path,
        obj: &'a Path,
        depfile: &'a Path,
        lang: SourceLang,
    ) -> CompileSpec<'a> {
        CompileSpec {
            src,
            obj,
            depfile,
            lang,
            std: &self.std,
            includes: &self.includes,
            defines: &self.defines,
            flags: &self.flags,
            release: self.release,
            crt: self.crt,
            pch: match &self.pch {
                Some((name, file)) if lang == SourceLang::Cxx => Pch::Use { name, file },
                _ => Pch::None,
            },
        }
    }

    pub(crate) fn compdb_parts(
        &self,
        lang: SourceLang,
        is_header: bool,
    ) -> (Vec<String>, Vec<String>, bool) {
        let msvc = self.tc.msvc_style();
        let spec = self.spec(Path::new(""), Path::new(""), Path::new(""), lang);
        let mut prefix = Vec::new();
        if is_header {
            if msvc {
                prefix.push("/TP".into());
            } else {
                prefix.push("-x".into());
                prefix.push("c++-header".into());
            }
        }
        self.tc.compile_args_prefix(&spec, &mut prefix);
        let mut suffix = Vec::new();
        self.tc.compile_args_suffix(&spec, &mut suffix);
        (prefix, suffix, msvc)
    }
}

pub enum Args {
    Fixed(Vec<String>),
    Compile { cfg: Arc<CompileCfg>, lang: SourceLang },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolEnv {
    pub vars: Vec<(String, String)>,
    pub sys_includes: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum UnityRole {
    /// A generated unity translation unit combining `members`.
    Bucket {
        pkg: String,
        max_standalone: usize,
        members: Vec<PathBuf>,
    },
    /// A source file compiled standalone while unity is enabled for `pkg` (tracks LRU recency).
    Standalone {
        pkg: String,
        max_standalone: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkgInfo {
    pub name: String,
    pub version: String,
    pub host: bool,
}

pub struct Node {
    pub kind: NodeKind,
    pub pkg: u32,
    pub desc: String,
    pub program: PathBuf,
    pub args: Args,
    pub cwd: PathBuf,
    pub env: Option<Arc<ToolEnv>>,
    pub inputs: Vec<PathBuf>,
    /// The first output is the key in the state file.
    pub outputs: Vec<PathBuf>,
    pub deps: Vec<Edge>,
    pub dep_style: DepStyle,
    pub rm_outputs: bool,
    /// Dependents compare the first output by content: rewriting identical bytes does not dirty them.
    pub cutoff: bool,
    pub unity: Option<UnityRole>,
    pub hash: u64,
}

impl Node {
    pub fn compile_args_for(&self, src: &Path) -> Cow<'_, [String]> {
        match &self.args {
            Args::Fixed(args) => Cow::Borrowed(args),
            Args::Compile { cfg, lang } => {
                let depfile = match &self.dep_style {
                    DepStyle::Gcc(path) => path.as_path(),
                    _ => Path::new(""),
                };
                Cow::Owned(cfg.tc.compile_args(&cfg.spec(
                    src,
                    &self.outputs[0],
                    depfile,
                    *lang,
                )))
            }
        }
    }

    pub fn args(&self) -> Cow<'_, [String]> {
        self.compile_args_for(&self.inputs[0])
    }

    pub fn command_line(&self) -> String {
        let quote = |arg: &str| {
            if arg.contains(' ') {
                format!("\"{arg}\"")
            } else {
                arg.to_string()
            }
        };
        let mut parts = vec![quote(&self.program.to_string_lossy())];
        parts.extend(self.args().iter().map(|arg| quote(arg)));
        parts.join(" ")
    }
}

/// A header with the flags of the package that owns it; only the compile database uses it.
pub struct Header {
    pub path: PathBuf,
    cfg: Arc<CompileCfg>,
    obj: PathBuf,
}

impl Header {
    pub fn program(&self) -> &Path {
        &self.cfg.tc.cxx
    }

    pub fn hash(&self) -> u64 {
        self.cfg.hash
    }

    pub(crate) fn cfg(&self) -> &Arc<CompileCfg> {
        &self.cfg
    }

    pub(crate) fn obj(&self) -> &Path {
        &self.obj
    }

    #[cfg(test)]
    pub fn args(&self) -> Vec<String> {
        let depfile = self.obj.with_extension("d");
        let mut args = self.cfg.tc.compile_args(&self.cfg.spec(
            &self.path,
            &self.obj,
            &depfile,
            SourceLang::Cxx,
        ));
        // The extension alone would make `.h` a C header.
        let lang: &[&str] = if self.cfg.tc.msvc_style() {
            &["/TP"]
        } else {
            &["-x", "c++-header"]
        };
        args.splice(0..0, lang.iter().map(|arg| arg.to_string()));
        args
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Target {
    pub pkg_dir: PathBuf,
    pub artifact: PathBuf,
    pub launch: Option<Launch>,
}

/// Nodes are ordered so every edge points to a lower index.
pub struct Graph {
    pub pkgs: Vec<PkgInfo>,
    pub nodes: Vec<Node>,
    pub headers: Vec<Header>,
    pub dependents: Vec<Vec<usize>>,
    pub root_dir: PathBuf,
    /// Each root package's built target, in the order the roots were given.
    pub targets: Vec<Target>,
}

#[derive(Default, Clone)]
struct Built {
    gens: Vec<usize>,
    /// (producing node, path to hand to the linker)
    artifact: Option<(usize, PathBuf)>,
    /// `(compile_node, obj_path)` pairs for internal static libs linked lazily via `lld-link /start-lib`.
    objs: Vec<(usize, PathBuf)>,
    launch: Option<Launch>,
}

type HostTools = HashMap<PathBuf, Built>;

/// Package folders of every executable dependency used as a `[[generate]] tool` in `ws`.
pub fn tool_roots(ws: &Workspace) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for pkg in &ws.pkgs {
        for step in &pkg.generate {
            let Some(name) = &step.tool else { continue };
            if let Some(&dep) = pkg
                .deps
                .iter()
                .find(|&&dep| ws.pkgs[dep].name == *name && ws.pkgs[dep].kind == Kind::Executable)
            {
                let dir = ws.pkgs[dep].root.clone();
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

/// Directory where package `pkg` writes its artifact and side outputs inside `out_dir`.
pub fn pkg_out_dir(out_dir: &Path, output_subdir: Option<&str>) -> PathBuf {
    match output_subdir {
        Some(sub) if !sub.is_empty() => out_dir.join(sub),
        _ => out_dir.to_path_buf(),
    }
}

/// Packages needed for the target build when host generator tools are built in a separate host pass.
fn target_reachable(ws: &Workspace) -> Vec<bool> {
    let mut reachable = vec![false; ws.pkgs.len()];
    let mut stack: Vec<usize> = ws.roots.clone();
    for &root in &stack {
        reachable[root] = true;
    }
    while let Some(idx) = stack.pop() {
        for &dep in ws.pkgs[idx].deps.iter().chain(&ws.pkgs[idx].peers) {
            if ws.pkgs[dep].kind == Kind::Executable
                && !ws.roots.contains(&dep)
                && !ws.pkgs[idx].unlinked_deps.contains(&dep)
            {
                continue;
            }
            if !reachable[dep] {
                reachable[dep] = true;
                stack.push(dep);
            }
        }
    }
    reachable
}

/// Packages linked into `pkg_idx`. A shared library carries its own dependencies, so the search stops there;
/// a program or unlinked (`link = false` / `[test] runtime_deps`) dependency is never linked.
fn closure(ws: &Workspace, pkg_idx: usize) -> Vec<usize> {
    let mut seen = vec![false; ws.pkgs.len()];
    let mut stack = vec![pkg_idx];
    let mut list = Vec::new();
    while let Some(current) = stack.pop() {
        for &dep in &ws.pkgs[current].deps {
            if ws.pkgs[dep].kind.is_program() || ws.pkgs[current].unlinked_deps.contains(&dep) {
                continue;
            }
            if !seen[dep] {
                seen[dep] = true;
                list.push(dep);
                if ws.pkgs[dep].kind != Kind::Shared {
                    stack.push(dep);
                }
            }
        }
    }
    by_name(ws, list)
}

/// Packages whose headers and defines `pkg_idx` sees: its direct dependencies and peers plus whatever those re-export.
pub(crate) fn visible(ws: &Workspace, pkg_idx: usize) -> Vec<usize> {
    let mut seen = vec![false; ws.pkgs.len()];
    let mut list = Vec::new();
    let mut stack: Vec<usize> = ws.pkgs[pkg_idx]
        .deps
        .iter()
        .copied()
        .filter(|dep| !ws.pkgs[pkg_idx].unlinked_deps.contains(dep))
        .collect();
    stack.extend(&ws.pkgs[pkg_idx].peers);
    while let Some(current) = stack.pop() {
        if !seen[current] {
            seen[current] = true;
            list.push(current);
            stack.extend(&ws.pkgs[current].reexports);
        }
    }
    by_name(ws, list)
}

fn by_name(ws: &Workspace, mut list: Vec<usize>) -> Vec<usize> {
    list.sort_by(|&a, &b| ws.pkgs[a].name.cmp(&ws.pkgs[b].name));
    list
}

fn hashed(mut node: Node) -> Node {
    node.hash = match &node.args {
        Args::Fixed(args) => {
            let mut h = util::hasher();
            h.write(node.program.as_os_str().as_encoded_bytes());
            for arg in args {
                h.write(b"\0");
                h.write(arg.as_bytes());
            }
            h.finish()
        }
        Args::Compile { cfg, lang } => util::hash_seeded(
            node.inputs[0].as_os_str().as_encoded_bytes(),
            cfg.hash + *lang as u64,
        ),
    };
    node
}

fn push(nodes: &mut Vec<Node>, node: Node) -> usize {
    nodes.push(hashed(node));
    nodes.len() - 1
}

fn edges(
    real: impl IntoIterator<Item = usize>,
    order_only: impl IntoIterator<Item = usize>,
) -> Vec<Edge> {
    let mut list: Vec<Edge> = real
        .into_iter()
        .map(|node| Edge {
            node,
            order_only: false,
        })
        .chain(order_only.into_iter().map(|node| Edge {
            node,
            order_only: true,
        }))
        .collect();
    list.sort_by_key(|edge| (edge.node, edge.order_only));
    list.dedup_by_key(|edge| edge.node);
    list
}

struct GenOutput {
    path: PathBuf,
    /// Relative to the package's gen dir; this is what later steps' input globs match.
    rel: String,
    node: usize,
}

#[derive(Default)]
struct GraphAcc {
    pkgs: Vec<PkgInfo>,
    nodes: Vec<Node>,
    headers: Vec<Header>,
    seen_headers: util::Set<PathBuf>,
}

struct Pass<'a> {
    ws: &'a Workspace,
    tc: &'a Toolchain,
    release: bool,
    root_dir: &'a Path,
    out_dir: &'a Path,
    tag: &'a str,
    reachable: &'a [bool],
    host_tools: Option<&'a HostTools>,
    unity: &'a UnityState,
    no_unity: bool,
    compile_only: bool,
}

/// Expands each `[[generate]]` step into one node per matched input. Steps may consume outputs of earlier steps.
fn generate_nodes(
    pass: &Pass,
    pkg_idx: usize,
    pkg_id: u32,
    built: &[Built],
    includes: &[PathBuf],
    nodes: &mut Vec<Node>,
) -> Result<Vec<GenOutput>> {
    let pkg = &pass.ws.pkgs[pkg_idx];
    let gen_dir = pass.out_dir.join("gen").join(&pkg.name);
    let mut produced: Vec<GenOutput> = Vec::new();
    for step in &pkg.generate {
        let tool = match &step.tool {
            Some(name) => {
                let Some(&dep) = pkg.deps.iter().find(|&&dep| {
                    pass.ws.pkgs[dep].name == *name && pass.ws.pkgs[dep].kind == Kind::Executable
                }) else {
                    bail!(
                        "[[generate]] in '{}': tool '{name}' must be an executable in [dependencies]",
                        pkg.name
                    );
                };
                let resolved = match pass.host_tools {
                    Some(map) => map.get(&pass.ws.pkgs[dep].root),
                    None => built.get(dep),
                };
                let Some((node, artifact, launch)) = resolved.and_then(|entry| {
                    let (node, path) = entry.artifact.as_ref()?;
                    Some((*node, path.clone(), entry.launch.clone()))
                }) else {
                    bail!(
                        "[[generate]] in '{}': tool '{name}' produced no executable",
                        pkg.name
                    );
                };
                if !matches!(launch, Some(Launch::Native(_))) {
                    bail!(
                        "[[generate]] '{}' in '{}': tool '{name}' ({}) cannot run on the host",
                        step.label(),
                        pkg.name,
                        artifact.display()
                    );
                }
                Some((node, artifact))
            }
            None => None,
        };
        let mut inputs: Vec<(Option<PathBuf>, Option<usize>)> = Vec::new();
        if step.inputs.is_empty() {
            inputs.push((None, None));
        }
        for pattern in &step.inputs {
            inputs.extend(
                util::glob(&pkg.root, pattern)
                    .into_iter()
                    .map(|path| (Some(path), None)),
            );
            inputs.extend(
                produced
                    .iter()
                    .filter(|output| util::matches(pattern, &output.rel))
                    .map(|output| (Some(output.path.clone()), Some(output.node))),
            );
        }
        if inputs.is_empty() {
            bail!(
                "[[generate]] '{}' in '{}' matched no inputs",
                step.label(),
                pkg.name
            );
        }
        inputs.sort();
        inputs.dedup();

        // A batch step runs once for all matched inputs; {input} is the first.
        let runs: Vec<Vec<(Option<PathBuf>, Option<usize>)>> = if step.batch {
            vec![inputs]
        } else {
            inputs.into_iter().map(|input| vec![input]).collect()
        };

        let mut step_outputs = Vec::new();
        for run in runs {
            let node = step_node(
                pkg,
                pkg_id,
                step,
                &gen_dir,
                pass.tag,
                run,
                tool.as_ref(),
                includes,
            );
            for out in &node.outputs {
                step_outputs.push((out.clone(), rel_str(&gen_dir, out)));
            }
            let idx = push(nodes, node);
            for (path, rel) in step_outputs.drain(..) {
                produced.push(GenOutput {
                    path,
                    rel,
                    node: idx,
                });
            }
        }
    }
    Ok(produced)
}

fn step_node(
    pkg: &Pkg,
    pkg_id: u32,
    step: &Generate,
    gen_dir: &Path,
    tag: &str,
    run: Vec<(Option<PathBuf>, Option<usize>)>,
    tool: Option<&(usize, PathBuf)>,
    includes: &[PathBuf],
) -> Node {
    let input = run.first().and_then(|(path, _)| path.clone());
    let mut producers: Vec<usize> = run.iter().filter_map(|(_, producer)| *producer).collect();
    let mut all_inputs: Vec<PathBuf> = run.into_iter().filter_map(|(path, _)| path).collect();
    let stem = match &input {
        Some(path) => path.file_stem().unwrap().to_string_lossy().into_owned(),
        None => step.label().to_string(),
    };
    let outputs: Vec<PathBuf> = step
        .outputs
        .iter()
        .map(|output| util::absolute(&gen_dir.join(output.replace("{stem}", &stem))))
        .collect();
    let input_str = input
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let depfile = gen_dir.join(format!("{stem}.{}.d", step.label()));
    let subst = |arg: &String| {
        arg.replace("{input}", &input_str)
            .replace("{output}", &outputs[0].to_string_lossy())
            .replace("{out_dir}", &gen_dir.to_string_lossy())
            .replace("{stem}", &stem)
            .replace("{depfile}", &depfile.to_string_lossy())
    };
    let (program, args, dep_style) = match tool {
        Some((node, path)) => {
            producers.push(*node);
            all_inputs.push(path.clone());
            let mut args = vec![
                "--out-dir".to_string(),
                gen_dir.to_string_lossy().into_owned(),
                "--depfile".to_string(),
                depfile.to_string_lossy().into_owned(),
            ];
            args.extend(includes.iter().map(|dir| format!("-I{}", dir.display())));
            args.push(input_str.clone());
            (path.clone(), args, DepStyle::Gcc(depfile))
        }
        None => {
            let uses_depfile = step.command.iter().any(|arg| arg.contains("{depfile}"));
            (
                PathBuf::from(&step.command[0]),
                step.command[1..].iter().map(subst).collect(),
                if uses_depfile {
                    DepStyle::Gcc(depfile)
                } else {
                    DepStyle::None
                },
            )
        }
    };
    Node {
        kind: NodeKind::Generate,
        pkg: pkg_id,
        desc: format!(
            "GEN {tag}{} {}",
            step.label(),
            input
                .as_ref()
                .map_or(String::new(), |path| rel_str(&pkg.root, path))
        ),
        program,
        args: Args::Fixed(args),
        cwd: pkg.root.clone(),
        env: None,
        inputs: all_inputs,
        outputs,
        deps: edges(producers, []),
        dep_style,
        rm_outputs: false,
        cutoff: true,
        unity: None,
        hash: 0,
    }
}

const TESTS_H: &str = include_str!("testsupport/tests.h");
const TEST_RUNNER_C: &str = include_str!("testsupport/runner.c");

/// Writes the test runner next to the package's generated files and returns the path of its source.
/// Files are only rewritten when their content changes so they don't invalidate the build.
pub(crate) fn write_test_support(gen_dir: &Path) -> Result<PathBuf> {
    let dir = gen_dir.join("nomake");
    std::fs::create_dir_all(&dir)?;
    for (name, text) in [("tests.h", TESTS_H), ("runner.c", TEST_RUNNER_C)] {
        let path = dir.join(name);
        if crate::track::read_to_string(&path).map_or(true, |old| old != text) {
            std::fs::write(&path, text)?;
            crate::track::refresh(&path);
        }
    }
    Ok(util::absolute(&dir.join("runner.c")))
}

/// Include directories and defines every compile of package `pkg_idx` sees; `gen_root` holds each package's generated files.
pub fn compile_scope(
    ws: &Workspace,
    pkg_idx: usize,
    gen_root: &Path,
) -> (Vec<PathBuf>, Vec<String>) {
    compile_scope_with_visible(ws, pkg_idx, gen_root, &visible(ws, pkg_idx))
}

pub(crate) fn compile_scope_with_visible(
    ws: &Workspace,
    pkg_idx: usize,
    gen_root: &Path,
    vis: &[usize],
) -> (Vec<PathBuf>, Vec<String>) {
    let gen_dir = |pkg: &Pkg| {
        (!pkg.generate.is_empty() || pkg.kind == Kind::Test).then(|| gen_root.join(&pkg.name))
    };
    let pkg = &ws.pkgs[pkg_idx];
    let mut includes: Vec<PathBuf> = pkg
        .include_private
        .iter()
        .chain(&pkg.include_public)
        .cloned()
        .collect();
    includes.extend(gen_dir(pkg));
    let mut defines: Vec<String> = pkg
        .defines
        .iter()
        .chain(&pkg.public_defines)
        .cloned()
        .collect();
    for &dep in vis {
        includes.extend(ws.pkgs[dep].include_public.iter().cloned());
        includes.extend(gen_dir(&ws.pkgs[dep]));
        defines.extend(ws.pkgs[dep].public_defines.iter().cloned());
    }
    (includes, defines)
}

#[cfg(test)]
pub fn build(
    ws: &Workspace,
    tc: &Toolchain,
    release: bool,
    root_dir: &Path,
    out_dir: &Path,
) -> Result<Graph> {
    build_with_host(ws, tc, None, release, root_dir, out_dir, &UnityState::default(), false)
}

#[allow(clippy::too_many_arguments)]
pub fn build_with_host(
    ws: &Workspace,
    tc: &Toolchain,
    host: Option<(&Workspace, &Toolchain)>,
    release: bool,
    root_dir: &Path,
    out_dir: &Path,
    unity: &UnityState,
    no_unity: bool,
) -> Result<Graph> {
    build_graph(
        ws, tc, host, release, root_dir, out_dir, unity, no_unity, false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_for_compdb(
    ws: &Workspace,
    tc: &Toolchain,
    host: Option<(&Workspace, &Toolchain)>,
    release: bool,
    root_dir: &Path,
    out_dir: &Path,
    unity: &UnityState,
    no_unity: bool,
) -> Result<Graph> {
    build_graph(
        ws, tc, host, release, root_dir, out_dir, unity, no_unity, true,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_graph(
    ws: &Workspace,
    tc: &Toolchain,
    host: Option<(&Workspace, &Toolchain)>,
    release: bool,
    root_dir: &Path,
    out_dir: &Path,
    unity: &UnityState,
    no_unity: bool,
    compile_only: bool,
) -> Result<Graph> {
    let mut acc = GraphAcc::default();

    let (host_map, reachable) = match host {
        Some((host_ws, host_tc)) => {
            let all = vec![true; host_ws.pkgs.len()];
            let host_out = out_dir.join("host");
            let host_built = emit_workspace(
                &Pass {
                    ws: host_ws,
                    tc: host_tc,
                    release,
                    root_dir,
                    out_dir: &host_out,
                    tag: "[host] ",
                    reachable: &all,
                    host_tools: None,
                    unity,
                    no_unity,
                    compile_only: false,
                },
                &mut acc,
            )?;
            let map: HostTools = host_ws
                .pkgs
                .iter()
                .zip(host_built)
                .map(|(pkg, built)| (pkg.root.clone(), built))
                .collect();
            (Some(map), target_reachable(ws))
        }
        None => (None, vec![true; ws.pkgs.len()]),
    };

    let built = emit_workspace(
        &Pass {
            ws,
            tc,
            release,
            root_dir,
            out_dir,
            tag: "",
            reachable: &reachable,
            host_tools: host_map.as_ref(),
            unity,
            no_unity,
            compile_only,
        },
        &mut acc,
    )?;

    let targets = if compile_only {
        Vec::new()
    } else {
        ws.roots
            .iter()
            .map(|&idx| {
                let pkg = &ws.pkgs[idx];
                Ok(Target {
                    pkg_dir: pkg.root.clone(),
                    artifact: pkg_out_dir(out_dir, pkg.output_subdir.as_deref())
                        .join(tc.artifact(pkg.kind, &pkg.name)?.0),
                    launch: built[idx].launch.clone(),
                })
            })
            .collect::<Result<_>>()?
    };

    Ok(Graph {
        dependents: if compile_only {
            Vec::new()
        } else {
            dependents_of(&acc.nodes).expect("graph edges point to earlier nodes")
        },
        pkgs: acc.pkgs,
        nodes: acc.nodes,
        headers: acc.headers,
        root_dir: root_dir.to_path_buf(),
        targets,
    })
}

fn rc_referenced_files(rc_path: &Path) -> Vec<PathBuf> {
    let Ok(text) = crate::track::read_to_string(rc_path) else {
        return Vec::new();
    };
    let Some(base_dir) = rc_path.parent() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some(start) = rest.find('"') {
            rest = &rest[start + 1..];
            let Some(end) = rest.find('"') else { break };
            let candidate = &rest[..end];
            rest = &rest[end + 1..];
            if !candidate.is_empty() {
                let path = util::absolute(&base_dir.join(candidate));
                if crate::track::is_file(&path) && !files.contains(&path) {
                    files.push(path);
                }
            }
        }
    }
    files
}

fn dependents_of(nodes: &[Node]) -> Option<Vec<Vec<usize>>> {
    let mut dependents = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate() {
        for edge in &node.deps {
            if edge.node >= idx {
                return None;
            }
            dependents.get_mut(edge.node)?.push(idx);
        }
    }
    Some(dependents)
}

struct PkgCompileOut {
    nodes: Vec<Node>,
    objs: Vec<PathBuf>,
    obj_nodes: Vec<usize>,
    cfg: Arc<CompileCfg>,
    headers: BTreeSet<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
fn emit_pkg_compile(
    pass: &Pass,
    pkg_idx: usize,
    pkg_id: u32,
    vis: &[usize],
    produced: &[GenOutput],
    order_only: &[usize],
    mut found: BTreeSet<PathBuf>,
    tc_arc: &Arc<Toolchain>,
    tc_env: Option<&Arc<ToolEnv>>,
    crt: Crt,
    obj_ext: &str,
    base_node_idx: usize,
    parallel_units: bool,
) -> Result<PkgCompileOut> {
    let Pass {
        ws,
        tc,
        release,
        root_dir,
        out_dir,
        tag,
        unity: unity_state,
        no_unity,
        ..
    } = *pass;
    let pkg = &ws.pkgs[pkg_idx];
    let gen_root = out_dir.join("gen");
    let gen_dir = gen_root.join(&pkg.name);
    let (mut includes, defines) = compile_scope_with_visible(ws, pkg_idx, &gen_root, vis);

    let mut sources: Vec<(PathBuf, Option<usize>)> = pkg
        .sources
        .iter()
        .map(|path| (path.clone(), None))
        .collect();
    for output in produced {
        if crate::scanner::is_source(&output.path)
            && !sources.iter().any(|(path, _)| path == &output.path)
        {
            sources.push((output.path.clone(), Some(output.node)));
        }
    }

    if pkg.kind == Kind::Test {
        sources.push((write_test_support(&gen_dir)?, None));
    }

    let pch = match &pkg.pch {
        Some(header) => {
            if tc.family == Family::Gcc {
                bail!("package '{}': pch is not supported with g++ yet", pkg.name);
            }
            if !crate::track::is_file(header) {
                bail!(
                    "package '{}': pch header {} not found",
                    pkg.name,
                    header.display()
                );
            }
            let name = header.file_name().unwrap().to_string_lossy().into_owned();
            let file = out_dir
                .join("obj")
                .join(&pkg.name)
                .join(format!("{name}.pch"));
            if tc.msvc_style() {
                // /Yc and /Yu match the header by the name written in the #include, so it is found through -I.
                includes.push(header.parent().unwrap().to_path_buf());
            }
            Some((name, file))
        }
        None => None,
    };

    let mut cfg = CompileCfg {
        tc: tc_arc.clone(),
        std: pkg.std.clone(),
        includes,
        defines,
        flags: pkg.flags.clone(),
        release,
        crt,
        pch: pch.clone(),
        hash: 0,
    };
    let probe = tc.compile_args(&cfg.spec(
        Path::new(""),
        Path::new(""),
        Path::new(""),
        SourceLang::Cxx,
    ));
    let mut cfg_hasher = util::hasher();
    cfg_hasher.write(tc.cxx.as_os_str().as_encoded_bytes());
    for arg in &probe {
        cfg_hasher.write(b"\0");
        cfg_hasher.write(arg.as_bytes());
    }
    cfg.hash = cfg_hasher.finish();
    let cfg = Arc::new(cfg);

    if !produced.is_empty() {
        found.extend(
            produced
                .iter()
                .filter(|output| crate::scanner::is_header(&output.path))
                .map(|output| output.path.clone()),
        );
    }
    if pkg.kind == Kind::Test {
        if let Some(dir) = sources.last().and_then(|(src, _)| src.parent()) {
            crate::scanner::collect_headers(dir, false, &mut found);
        }
    }

    let mut pkg_nodes = Vec::new();
    let mut pch_node = None;
    let mut pch_obj = None;
    if let (Some(header), Some((name, file))) = (&pkg.pch, &pch) {
        let pch_dir = file.parent().unwrap();
        let (src, obj, outputs, dep_style) = if tc.msvc_style() {
            // cl can only create a PCH while compiling a source file, so a stub includes the header.
            let stub = pch_dir.join(format!("{name}.cpp"));
            let text = format!("#include \"{name}\"\n");
            if crate::track::read_to_string(&stub).map_or(true, |old| old != text) {
                std::fs::create_dir_all(pch_dir)?;
                std::fs::write(&stub, text)?;
                crate::track::refresh(&stub);
            }
            let obj = pch_dir.join(format!("{name}.obj"));
            (stub, obj.clone(), vec![file.clone(), obj], DepStyle::Msvc)
        } else {
            (
                header.clone(),
                file.clone(),
                vec![file.clone()],
                DepStyle::Gcc(file.with_extension("pch.d")),
            )
        };
        let depfile = file.with_extension("pch.d");
        let mut spec = cfg.spec(&src, &obj, &depfile, SourceLang::Cxx);
        spec.pch = Pch::Build { name, file };
        let node = Node {
            kind: NodeKind::Compile,
            pkg: pkg_id,
            desc: format!("PCH {tag}{}", rel_str(root_dir, header)),
            program: tc.cxx.clone(),
            args: Args::Fixed(tc.compile_args(&spec)),
            cwd: root_dir.to_path_buf(),
            env: tc_env.cloned(),
            inputs: vec![src],
            outputs,
            deps: edges([], order_only.iter().copied()),
            dep_style,
            rm_outputs: false,
            cutoff: true,
            unity: None,
            hash: 0,
        };
        pch_node = Some(base_node_idx + push(&mut pkg_nodes, node));
        // With /Z7 the PCH's debug types live in its object, so it is linked like any other.
        pch_obj = tc.msvc_style().then_some(obj);
    }

    struct CompileUnit {
        src: PathBuf,
        obj: PathBuf,
        lang: SourceLang,
        desc: String,
        producer: Option<usize>,
        unity: Option<UnityRole>,
    }

    let lang_info = |lang: SourceLang| -> (usize, &'static str, &'static str, &'static str) {
        match lang {
            SourceLang::C => (0, "CC", "c", "c"),
            SourceLang::Cxx => (1, "CXX", "cxx", "cpp"),
            SourceLang::ObjC => (2, "OBJC", "objc", "m"),
            SourceLang::ObjCxx => (3, "OBJCXX", "objcxx", "mm"),
        }
    };

    let pkg_obj_dir = out_dir.join("obj").join(&pkg.name);
    let dep_ext = format!("{obj_ext}.d");
    let compile_only = pass.compile_only;
    let msvc_style = tc.msvc_style();

    let make_direct_unit = |src: &Path, producer: Option<usize>, unity: Option<UnityRole>| -> CompileUnit {
        let rel = if producer.is_some() || src.starts_with(&gen_dir) {
            format!("gen/{}", rel_str(&gen_dir, src))
        } else {
            rel_str(&pkg.root, src)
        };
        let mut obj = if src.extension().is_some() {
            let mut sub = String::with_capacity(rel.len() + 1 + obj_ext.len());
            if std::path::MAIN_SEPARATOR == '\\' {
                for ch in rel.chars() {
                    sub.push(if ch == '/' { '\\' } else { ch });
                }
            } else {
                sub.push_str(&rel);
            }
            sub.push('.');
            sub.push_str(obj_ext);
            pkg_obj_dir.join(sub)
        } else {
            let mut obj = pkg_obj_dir.clone();
            obj.extend(rel.split('/'));
            obj
        };
        if src.extension().is_none() {
            obj.set_extension(obj_ext);
        }
        let lang = SourceLang::from_path(src);
        let desc = if compile_only {
            String::new()
        } else {
            let (_, label, _, _) = lang_info(lang);
            format!("{label} {tag}{}", rel_str(root_dir, src))
        };
        CompileUnit {
            src: src.to_path_buf(),
            obj,
            lang,
            desc,
            producer,
            unity,
        }
    };

    let build_compile_node = |unit: CompileUnit| -> (Node, PathBuf) {
        let obj = unit.obj;
        let dep_style = if msvc_style {
            DepStyle::Msvc
        } else {
            DepStyle::Gcc(obj.with_extension(&dep_ext))
        };
        let deps = if compile_only {
            Vec::new()
        } else {
            edges(
                unit.producer
                    .iter()
                    .copied()
                    .chain(pch_node.filter(|_| unit.lang == SourceLang::Cxx)),
                order_only
                    .iter()
                    .copied()
                    .filter(|gen| Some(*gen) != unit.producer),
            )
        };
        let node = Node {
            kind: NodeKind::Compile,
            pkg: pkg_id,
            desc: unit.desc,
            program: tc.cxx.clone(),
            args: Args::Compile {
                cfg: cfg.clone(),
                lang: unit.lang,
            },
            cwd: if compile_only {
                PathBuf::new()
            } else {
                root_dir.to_path_buf()
            },
            env: tc_env.cloned(),
            inputs: vec![unit.src],
            outputs: vec![obj.clone()],
            deps,
            dep_style,
            rm_outputs: false,
            cutoff: true,
            unity: unit.unity,
            hash: 0,
        };
        (hashed(node), obj)
    };

    let compiled: Vec<(Node, PathBuf)> = if pkg.unity.enabled && !no_unity {
        let mut units: Vec<CompileUnit> = Vec::with_capacity(sources.len());
        let mut total_by_lang = [0usize; 4];
        let mut cold_by_lang: [Vec<(PathBuf, String)>; 4] = Default::default();
        let standalone_set: Option<util::Set<&Path>> = unity_state
            .standalone
            .get(&pkg.name)
            .filter(|list| !list.is_empty())
            .map(|list| list.iter().map(PathBuf::as_path).collect());
        for (src, producer) in &sources {
            if producer.is_some() || src.starts_with(&gen_dir) {
                units.push(make_direct_unit(src, *producer, None));
                continue;
            }
            let rel = rel_str(&pkg.root, src);
            if !pkg.unity.exclude.is_empty()
                && pkg
                    .unity
                    .exclude
                    .iter()
                    .any(|pattern| util::matches(pattern, &rel))
            {
                units.push(make_direct_unit(src, None, None));
                continue;
            }
            let lang = SourceLang::from_path(src);
            let (li, _, _, _) = lang_info(lang);
            total_by_lang[li] += 1;
            if standalone_set
                .as_ref()
                .is_some_and(|set| set.contains(src.as_path()))
            {
                units.push(make_direct_unit(
                    src,
                    None,
                    Some(UnityRole::Standalone {
                        pkg: pkg.name.clone(),
                        max_standalone: pkg.unity.max_standalone,
                    }),
                ));
            } else {
                cold_by_lang[li].push((src.clone(), rel));
            }
        }
        let langs = [
            SourceLang::C,
            SourceLang::Cxx,
            SourceLang::ObjC,
            SourceLang::ObjCxx,
        ];
        let unity_dir = out_dir.join("unity").join(&pkg.name);
        let mut bucket_jobs: Vec<(SourceLang, &'static str, &'static str, String, Vec<PathBuf>)> =
            Vec::new();
        for (li, cold) in cold_by_lang.into_iter().enumerate() {
            if cold.is_empty() {
                continue;
            }
            if total_by_lang[li] < 2 {
                for (src, _) in cold {
                    units.push(make_direct_unit(&src, None, None));
                }
                continue;
            }
            let lang = langs[li];
            let (_, label, lang_tag, ext) = lang_info(lang);
            let num_buckets = total_by_lang[li].div_ceil(pkg.unity.batch_size.max(1));
            let mut buckets: Vec<Vec<PathBuf>> = vec![Vec::new(); num_buckets];
            for (src, rel) in cold {
                let bucket = (util::hash(rel.as_bytes()) as usize) % num_buckets;
                buckets[bucket].push(src);
            }
            for (k, mut members) in buckets.into_iter().enumerate() {
                if members.is_empty() {
                    continue;
                }
                members.sort();
                let name = format!("unity_{lang_tag}_{k}.{ext}");
                bucket_jobs.push((lang, label, "", name, members));
            }
        }
        if !bucket_jobs.is_empty() {
            std::fs::create_dir_all(&unity_dir)?;
            let emit_bucket =
                |(lang, label, _, name, members): (
                    SourceLang,
                    &'static str,
                    &'static str,
                    String,
                    Vec<PathBuf>,
                )|
                 -> Result<CompileUnit> {
                    let unity_file = unity_dir.join(&name);
                    let est = 56 + members.len() * 80;
                    let mut text = String::with_capacity(est);
                    text.push_str("// Auto-generated unity translation unit by nomake.\n");
                    for member in &members {
                        let escaped = member
                            .to_string_lossy()
                            .replace('\\', "/")
                            .replace('"', "\\\"");
                        text.push_str("#include \"");
                        text.push_str(&escaped);
                        text.push_str("\"\n");
                    }
                    if crate::track::read_to_string(&unity_file).map_or(true, |old| old != text) {
                        std::fs::write(&unity_file, &text)?;
                        crate::track::refresh(&unity_file);
                    }
                    let obj = out_dir
                        .join("obj")
                        .join(&pkg.name)
                        .join("unity")
                        .join(format!("{name}.{obj_ext}"));
                    Ok(CompileUnit {
                        src: unity_file,
                        obj,
                        lang,
                        desc: format!(
                            "{label} {tag}{}/{name} ({} files)",
                            pkg.name,
                            members.len()
                        ),
                        producer: None,
                        unity: Some(UnityRole::Bucket {
                            pkg: pkg.name.clone(),
                            max_standalone: pkg.unity.max_standalone,
                            members,
                        }),
                    })
                };
            let bucket_units: Vec<CompileUnit> = if parallel_units {
                bucket_jobs
                    .into_par_iter()
                    .map(emit_bucket)
                    .collect::<Result<Vec<_>>>()?
            } else {
                bucket_jobs
                    .into_iter()
                    .map(emit_bucket)
                    .collect::<Result<Vec<_>>>()?
            };
            units.extend(bucket_units);
        }
        if parallel_units {
            units.into_par_iter().map(build_compile_node).collect()
        } else {
            units.into_iter().map(build_compile_node).collect()
        }
    } else if parallel_units {
        sources
            .par_iter()
            .map(|(src, producer)| build_compile_node(make_direct_unit(src, *producer, None)))
            .collect()
    } else {
        sources
            .iter()
            .map(|(src, producer)| build_compile_node(make_direct_unit(src, *producer, None)))
            .collect()
    };

    let mut objs = Vec::with_capacity(usize::from(pch_obj.is_some()) + compiled.len());
    let mut obj_nodes = Vec::with_capacity(objs.capacity());
    if let (Some(node), Some(obj)) = (pch_node, pch_obj) {
        obj_nodes.push(node);
        objs.push(obj);
    }
    for (node, obj) in compiled {
        let idx = base_node_idx + pkg_nodes.len();
        pkg_nodes.push(node);
        obj_nodes.push(idx);
        objs.push(obj);
    }

    if pkg.kind.is_program() && objs.is_empty() {
        bail!("package '{}' has no source files", pkg.name);
    }

    Ok(PkgCompileOut {
        nodes: pkg_nodes,
        objs,
        obj_nodes,
        cfg,
        headers: found,
    })
}

fn push_pkg_headers(
    found: BTreeSet<PathBuf>,
    seen_headers: &mut util::Set<PathBuf>,
    headers: &mut Vec<Header>,
    out_dir: &Path,
    pkg_name: &str,
    obj_ext: &str,
    cfg: &Arc<CompileCfg>,
) {
    let mut obj_base = None;
    for path in found {
        if seen_headers.insert(path.clone()) {
            let base = obj_base.get_or_insert_with(|| out_dir.join("obj").join(pkg_name));
            let name = path.file_name().unwrap().to_string_lossy();
            let obj = base.join(format!("{name}.{obj_ext}"));
            headers.push(Header {
                path,
                cfg: cfg.clone(),
                obj,
            });
        }
    }
}

fn emit_workspace(pass: &Pass, acc: &mut GraphAcc) -> Result<Vec<Built>> {
    let Pass {
        ws,
        tc,
        release,
        root_dir,
        out_dir,
        tag,
        reachable,
        compile_only,
        ..
    } = *pass;
    let GraphAcc {
        pkgs,
        nodes,
        headers,
        seen_headers,
    } = acc;
    let mut built: Vec<Built> = Vec::new();
    let tc_arc = Arc::new(tc.clone());
    let tc_env = (!compile_only).then(|| {
        Arc::new(ToolEnv {
            vars: tc.env.clone(),
            sys_includes: tc.system_includes(),
        })
    });
    let obj_ext = if tc.msvc_style() { "obj" } else { "o" };
    let crt = ws.crt()?;
    let gen_root = out_dir.join("gen");
    let start_lib = tc.supports_start_lib();
    let mut is_root = vec![false; ws.pkgs.len()];
    for &r in &ws.roots {
        is_root[r] = true;
    }

    let (scopes, precomputed_headers): (Vec<(Vec<usize>, Vec<usize>)>, Vec<BTreeSet<PathBuf>>) =
        rayon::join(
            || {
                ws.pkgs
                    .par_iter()
                    .enumerate()
                    .map(|(pkg_idx, _)| {
                        if !reachable[pkg_idx] {
                            (Vec::new(), Vec::new())
                        } else if compile_only {
                            (Vec::new(), visible(ws, pkg_idx))
                        } else {
                            (closure(ws, pkg_idx), visible(ws, pkg_idx))
                        }
                    })
                    .collect()
            },
            || {
                ws.pkgs
                    .par_iter()
                    .enumerate()
                    .map(|(pkg_idx, pkg)| {
                        if !reachable[pkg_idx] {
                            return BTreeSet::new();
                        }
                        let mut found = BTreeSet::new();
                        let mut scanned = util::Set::default();
                        let mut rec_dirs: Vec<&Path> = Vec::new();
                        for dir in pkg.include_public.iter().chain(&pkg.include_private) {
                            if scanned.insert(dir.as_path()) {
                                rec_dirs.push(dir.as_path());
                                crate::scanner::collect_headers(dir, true, &mut found);
                            }
                        }
                        for src in &pkg.sources {
                            if let Some(dir) = src.parent() {
                                if !rec_dirs.iter().any(|rec| dir.starts_with(rec))
                                    && scanned.insert(dir)
                                {
                                    crate::scanner::collect_headers(dir, false, &mut found);
                                }
                            }
                        }
                        found
                    })
                    .collect()
            },
        );

    let has_generate = ws
        .pkgs
        .iter()
        .enumerate()
        .any(|(i, p)| reachable[i] && !p.generate.is_empty());

    if compile_only && !has_generate {
        let pkg_outputs: Vec<Option<PkgCompileOut>> = precomputed_headers
            .into_par_iter()
            .enumerate()
            .map(|(pkg_idx, found)| -> Result<Option<PkgCompileOut>> {
                if !reachable[pkg_idx] {
                    return Ok(None);
                }
                let (_, vis) = &scopes[pkg_idx];
                emit_pkg_compile(
                    pass,
                    pkg_idx,
                    0,
                    vis,
                    &[],
                    &[],
                    found,
                    &tc_arc,
                    tc_env.as_ref(),
                    crt,
                    obj_ext,
                    0,
                    false,
                )
                .map(Some)
            })
            .collect::<Result<Vec<_>>>()?;

        for (pkg_idx, maybe_out) in pkg_outputs.into_iter().enumerate() {
            let Some(out) = maybe_out else { continue };
            let pkg_id = pkgs.len() as u32;
            let pkg = &ws.pkgs[pkg_idx];
            pkgs.push(PkgInfo {
                name: pkg.name.clone(),
                version: pkg.version.clone(),
                host: !tag.is_empty(),
            });
            let base = nodes.len();
            for mut node in out.nodes {
                node.pkg = pkg_id;
                for edge in &mut node.deps {
                    edge.node += base;
                }
                nodes.push(node);
            }
            push_pkg_headers(
                out.headers,
                seen_headers,
                headers,
                out_dir,
                &ws.pkgs[pkg_idx].name,
                obj_ext,
                &out.cfg,
            );
        }
        return Ok(vec![Built::default(); ws.pkgs.len()]);
    }

    let mut linked_by_non_static = vec![false; ws.pkgs.len()];
    if !compile_only && start_lib {
        for (p, pkg) in ws.pkgs.iter().enumerate() {
            if reachable[p] && pkg.kind != Kind::Static {
                for &dep in &scopes[p].0 {
                    linked_by_non_static[dep] = true;
                }
            }
        }
    }

    let mut tool_pkgs = vec![false; ws.pkgs.len()];
    if compile_only {
        for (idx, pkg) in ws.pkgs.iter().enumerate() {
            if !reachable[idx] {
                continue;
            }
            for step in &pkg.generate {
                let Some(name) = &step.tool else { continue };
                if let Some(&dep) = pkg.deps.iter().find(|&&dep| {
                    ws.pkgs[dep].name == *name && ws.pkgs[dep].kind == Kind::Executable
                }) {
                    tool_pkgs[dep] = true;
                }
            }
        }
    }

    for ((pkg_idx, pkg), pre_headers) in ws
        .pkgs
        .iter()
        .enumerate()
        .zip(precomputed_headers.into_iter())
    {
        if !reachable[pkg_idx] {
            built.push(Built::default());
            continue;
        }
        let pkg_id = pkgs.len() as u32;
        pkgs.push(PkgInfo {
            name: pkg.name.clone(),
            version: pkg.version.clone(),
            host: !tag.is_empty(),
        });
        let (deps, vis) = &scopes[pkg_idx];
        let (gen_includes, _) = compile_scope_with_visible(ws, pkg_idx, &gen_root, vis);
        let produced = generate_nodes(pass, pkg_idx, pkg_id, &built, &gen_includes, nodes)?;
        let mut gens: Vec<usize> = produced.iter().map(|output| output.node).collect();
        gens.dedup();

        // Everything a compile can see: own gens and the gens of every visible dependency (their headers are exported).
        let order_only: Vec<usize> = gens
            .iter()
            .copied()
            .chain(vis.iter().flat_map(|&dep| built[dep].gens.clone()))
            .collect();

        let pkg_out = emit_pkg_compile(
            pass,
            pkg_idx,
            pkg_id,
            vis,
            &produced,
            &order_only,
            pre_headers,
            &tc_arc,
            tc_env.as_ref(),
            crt,
            obj_ext,
            nodes.len(),
            true,
        )?;
        nodes.extend(pkg_out.nodes);
        push_pkg_headers(
            pkg_out.headers,
            seen_headers,
            headers,
            out_dir,
            &pkg.name,
            obj_ext,
            &pkg_out.cfg,
        );

        let mut objs = pkg_out.objs;
        let mut obj_nodes = pkg_out.obj_nodes;
        let cfg = pkg_out.cfg;

        if compile_only {
            let mut artifact = None;
            let mut launch = None;
            if tool_pkgs[pkg_idx] && !objs.is_empty() {
                let (file, link_file) = tc
                    .artifact(pkg.kind, &pkg.name)
                    .map_err(|e| format!("package '{}': {e}", pkg.name))?;
                let artifact_dir = pkg_out_dir(out_dir, pkg.output_subdir.as_deref());
                let out = artifact_dir.join(&file);
                let link_out = artifact_dir.join(&link_file);
                let mut flags = tc.rebase_link_flags(&pkg.link_flags, &pkg.root, root_dir);
                for &dep in deps {
                    flags.extend(tc.rebase_link_flags(
                        &ws.pkgs[dep].link_flags,
                        &ws.pkgs[dep].root,
                        root_dir,
                    ));
                }
                tc.default_shell(pkg.kind, &mut flags, out_dir, root_dir)?;
                launch = tc.launch(pkg.kind, &out, &flags);
                artifact = Some((0, link_out));
            }
            built.push(Built {
                gens,
                artifact,
                objs: Vec::new(),
                launch,
            });
            continue;
        }

        let rc_env = tc_env
            .as_ref()
            .expect("full builds always build a tool environment");
        if tc.os == crate::config::Os::Windows && pkg.kind != Kind::Static && !pkg.resources.is_empty() {
            let Some(rc_prog) = &tc.rc else {
                bail!(
                    "package '{}': no Windows resource compiler found (tried llvm-rc, rc)",
                    pkg.name
                );
            };
            for rc_path in &pkg.resources {
                if !crate::track::is_file(rc_path) {
                    bail!(
                        "package '{}': resource file {} not found",
                        pkg.name,
                        rc_path.display()
                    );
                }
                let rel = rel_str(&pkg.root, rc_path);
                let mut res = out_dir.join("obj").join(&pkg.name);
                res.extend(rel.split('/'));
                res.set_extension("res");
                let mut inputs = vec![rc_path.clone()];
                inputs.extend(rc_referenced_files(rc_path));
                let node = Node {
                    kind: NodeKind::Resource,
                    pkg: pkg_id,
                    desc: format!("RC {tag}{}", rel_str(root_dir, rc_path)),
                    program: rc_prog.clone(),
                    args: Args::Fixed(tc.rc_args(rc_path, &res, &cfg.includes, &cfg.defines)),
                    cwd: rc_path.parent().unwrap_or(&pkg.root).to_path_buf(),
                    env: Some(rc_env.clone()),
                    inputs,
                    outputs: vec![res.clone()],
                    deps: edges([], order_only.iter().copied()),
                    dep_style: DepStyle::None,
                    rm_outputs: false,
                    cutoff: true,
                    unity: None,
                    hash: 0,
                };
                let idx = push(nodes, node);
                obj_nodes.push(idx);
                objs.push(res);
            }
        }

        let mut artifact = None;
        let mut launch = None;
        let mut built_objs = Vec::new();
        if !objs.is_empty() {
            let (file, link_file) = tc
                .artifact(pkg.kind, &pkg.name)
                .map_err(|e| format!("package '{}': {e}", pkg.name))?;
            let artifact_dir = pkg_out_dir(out_dir, pkg.output_subdir.as_deref());
            let out = artifact_dir.join(&file);
            let link_out = artifact_dir.join(&link_file);
            if pkg.kind == Kind::Static {
                built_objs = obj_nodes.iter().copied().zip(objs.iter().cloned()).collect();
                let skip_archive = start_lib
                    && (!is_root[pkg_idx] || (ws.roots.len() > 1 && linked_by_non_static[pkg_idx]));
                if !skip_archive {
                    let node = Node {
                        kind: NodeKind::Archive,
                        pkg: pkg_id,
                        desc: format!("AR {tag}{}", pkg.name),
                        program: tc.ar.clone(),
                        args: Args::Fixed(tc.archive_args(&out, &objs)),
                        cwd: root_dir.to_path_buf(),
                        env: Some(rc_env.clone()),
                        inputs: objs,
                        outputs: vec![out],
                        deps: edges(obj_nodes.iter().copied(), []),
                        dep_style: DepStyle::None,
                        cutoff: true,
                        rm_outputs: true,
                        unity: None,
                        hash: 0,
                    };
                    let idx = push(nodes, node);
                    artifact = Some((idx, link_out));
                }
            } else {
                // Dependents before dependencies so static archives/groups resolve left to right.
                let linked: Vec<usize> = deps
                    .iter()
                    .rev()
                    .copied()
                    .filter(|&dep| {
                        built[dep].artifact.is_some()
                            || (start_lib
                                && ws.pkgs[dep].kind == Kind::Static
                                && !built[dep].objs.is_empty())
                    })
                    .collect();
                let mut lib_args: Vec<PathBuf> = Vec::new();
                let mut direct_obj_groups: Vec<Vec<PathBuf>> = Vec::new();
                let mut link_dep_nodes: Vec<usize> = Vec::new();
                let mut inputs = objs.clone();
                for &dep in &linked {
                    if start_lib
                        && ws.pkgs[dep].kind == Kind::Static
                        && !built[dep].objs.is_empty()
                    {
                        let mut group = Vec::with_capacity(built[dep].objs.len());
                        for (node_idx, obj_path) in &built[dep].objs {
                            link_dep_nodes.push(*node_idx);
                            inputs.push(obj_path.clone());
                            group.push(obj_path.clone());
                        }
                        direct_obj_groups.push(group);
                    } else if let Some((node_idx, lib_path)) = &built[dep].artifact {
                        link_dep_nodes.push(*node_idx);
                        inputs.push(lib_path.clone());
                        lib_args.push(lib_path.clone());
                    }
                }
                let obj_group_refs: Vec<&[PathBuf]> =
                    direct_obj_groups.iter().map(Vec::as_slice).collect();
                let mut sys_libs = pkg.libs.clone();
                let mut flags = tc.rebase_link_flags(&pkg.link_flags, &pkg.root, root_dir);
                for &dep in deps {
                    sys_libs.extend(ws.pkgs[dep].libs.iter().cloned());
                    flags.extend(tc.rebase_link_flags(
                        &ws.pkgs[dep].link_flags,
                        &ws.pkgs[dep].root,
                        root_dir,
                    ));
                }
                tc.default_shell(pkg.kind, &mut flags, out_dir, root_dir)?;
                inputs.extend(tc.link_inputs(&flags, root_dir));
                launch = tc.launch(pkg.kind, &out, &flags);
                // A separate import library is what dependents consume, and it only changes when the exports do.
                let implib = pkg.kind == Kind::Shared && tc.linker.is_some();
                let mut outputs = if implib {
                    vec![link_out.clone(), out.clone()]
                } else {
                    vec![out.clone()]
                };
                outputs.extend(
                    tc.side_outputs(pkg.kind, &pkg.name, &flags)
                        .into_iter()
                        .map(|file| artifact_dir.join(file)),
                );
                let node = Node {
                    kind: NodeKind::Link,
                    pkg: pkg_id,
                    desc: format!("LINK {tag}{}", pkg.name),
                    program: tc.link_program().to_path_buf(),
                    args: Args::Fixed(tc.link_args(&LinkSpec {
                        kind: pkg.kind,
                        out: &out,
                        objs: &objs,
                        obj_groups: &obj_group_refs,
                        libs: &lib_args,
                        sys_libs: &sys_libs,
                        flags: &flags,
                        release,
                        crt,
                        subsystem: pkg.subsystem.as_deref(),
                    })),
                    cwd: root_dir.to_path_buf(),
                    env: Some(rc_env.clone()),
                    inputs,
                    outputs,
                    deps: edges(
                        obj_nodes.iter().copied().chain(link_dep_nodes),
                        [],
                    ),
                    dep_style: DepStyle::None,
                    rm_outputs: false,
                    cutoff: implib,
                    unity: None,
                    hash: 0,
                };
                let idx = push(nodes, node);
                artifact = Some((idx, link_out));
            }
        }

        built.push(Built {
            gens,
            artifact,
            objs: built_objs,
            launch,
        });
    }

    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Os;
    use std::fs;

    fn lib(root: &Path, name: &str, deps: &str) {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("include")).unwrap();
        let kind = if name == "app" {
            "executable"
        } else {
            "static"
        };
        let manifest = format!("[package]\nname = \"{name}\"\ntype = \"{kind}\"\n[include]\npublic = [\"include\"]\n[dependencies]\n{deps}");
        fs::write(dir.join("nomake.toml"), manifest).unwrap();
    }

    #[test]
    fn only_direct_and_reexported_dependencies_are_visible() {
        let root = std::env::temp_dir().join(format!("nomake_scope_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        lib(&root, "hidden", "");
        lib(&root, "shown", "");
        lib(
            &root,
            "mid",
            "hidden = { path = \"../hidden\" }\nshown = { path = \"../shown\", public = true }",
        );
        lib(&root, "app", "mid = { path = \"../mid\" }");
        let ws = crate::scanner::load(&root.join("app"), Os::host()).unwrap();
        let app = ws.pkgs.len() - 1;
        let (includes, _) = compile_scope(&ws, app, &root.join("gen"));
        let has = |name: &str| {
            includes
                .iter()
                .any(|path| path.ends_with(Path::new(name).join("include")))
        };
        assert!(has("mid") && has("shown") && !has("hidden"));
        assert_eq!(
            closure(&ws, app).len(),
            3,
            "linking still sees every dependency"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scope_does_not_depend_on_which_roots_were_loaded() {
        let root = std::env::temp_dir().join(format!("nomake_order_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        lib(&root, "alpha", "");
        lib(&root, "zed", "");
        lib(
            &root,
            "app",
            "alpha = { path = \"../alpha\" }\nzed = { path = \"../zed\" }",
        );
        let scope = |ws: &Workspace| {
            let app = ws.pkgs.iter().position(|pkg| pkg.name == "app").unwrap();
            let (includes, _) = compile_scope(ws, app, &root.join("gen"));
            let linked: Vec<&str> = closure(ws, app)
                .into_iter()
                .map(|dep| ws.pkgs[dep].name.as_str())
                .collect();
            (includes, linked.join(" "))
        };
        let alone = crate::scanner::load(&root.join("app"), Os::host()).unwrap();
        // Loading zed first gives it the lower package index.
        let both = [root.join("zed"), root.join("app")];
        let with_zed_first =
            crate::scanner::load_project(&root, &both, &both, false, None, Os::host()).unwrap();
        assert_eq!(scope(&alone), scope(&with_zed_first));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_resources_compile_and_link() {
        let root = std::env::temp_dir().join(format!("nomake_rc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("src/main.cpp"), "int main() { return 0; }\n").unwrap();
        fs::write(root.join("assets/app.ico"), [0u8; 4]).unwrap();
        fs::write(root.join("assets/app.rc"), "1 ICON \"app.ico\"\n").unwrap();
        fs::write(
            root.join("nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n[target.windows]\nbuild.resources = [\"assets/app.rc\"]\n",
        )
        .unwrap();

        let ws = crate::scanner::load(&root, Os::Windows).unwrap();
        let tc = Toolchain::for_tests_on(Family::Clang, Os::Windows);
        let graph = build(&ws, &tc, false, &root, &root.join("out")).unwrap();
        let rc_node = graph
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Resource)
            .expect("expected RC node on Windows");
        assert!(rc_node.inputs.iter().any(|p| p.ends_with("app.rc")));
        assert!(rc_node.inputs.iter().any(|p| p.ends_with("app.ico")));
        assert!(rc_node.outputs[0].extension().is_some_and(|e| e == "res"));

        let link_node = graph
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Link)
            .expect("expected Link node");
        assert!(link_node.inputs.contains(&rc_node.outputs[0]));

        let ws_linux = crate::scanner::load(&root, Os::Linux).unwrap();
        let tc_linux = Toolchain::for_tests_on(Family::Clang, Os::Linux);
        let graph_linux = build(&ws_linux, &tc_linux, false, &root, &root.join("out")).unwrap();
        assert!(!graph_linux.nodes.iter().any(|n| n.kind == NodeKind::Resource));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tool_steps_run_the_built_tool_per_input_and_are_not_linked() {
        let root = std::env::temp_dir().join(format!("nomake_tool_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["tool", "app/data"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("tool/nomake.toml"),
            "[package]\nname = \"tool\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("tool/main.cpp"), "").unwrap();
        fs::write(
            root.join("app/nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n\
             [dependencies]\ntool = { path = \"../tool\" }\n\
             [[generate]]\ntool = \"tool\"\ninputs = [\"data/*.x\"]\noutputs = [\"{stem}.gen.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("app/main.cpp"), "").unwrap();
        fs::write(root.join("app/data/a.x"), "").unwrap();
        fs::write(root.join("app/data/b.x"), "").unwrap();

        let ws = crate::scanner::load(&root.join("app"), Os::host()).unwrap();
        let clang = Toolchain::for_tests(Family::Clang);
        let graph = build(&ws, &clang, false, &root, &root.join("build")).unwrap();

        let gens: Vec<&Node> = graph
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Generate)
            .collect();
        assert_eq!(gens.len(), 2, "one run per matched input");
        let tool_link = graph
            .nodes
            .iter()
            .position(|node| node.desc == "LINK tool")
            .unwrap();
        for node in &gens {
            let args = node.args().join(" ");
            assert!(args.contains("--out-dir") && args.contains("--depfile"));
            assert!(node.deps.iter().any(|edge| edge.node == tool_link));
            assert!(matches!(node.dep_style, DepStyle::Gcc(_)));
        }
        assert!(graph
            .nodes
            .iter()
            .any(|node| node.desc.starts_with("CXX") && node.desc.ends_with("b.gen.cpp")));
        let link = graph
            .nodes
            .iter()
            .find(|node| node.desc == "LINK app")
            .unwrap();
        assert!(link
            .inputs
            .iter()
            .all(|input| !input.to_string_lossy().contains("tool.exe")
                && input.file_stem().unwrap() != "tool"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wasm_builds_generator_tools_for_the_host_in_one_graph() {
        let root = std::env::temp_dir().join(format!("nomake_wasm_tool_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["hostonly", "tool", "app/data"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("hostonly/nomake.toml"),
            "[package]\nname = \"hostonly\"\ntype = \"shared\"\n[sources]\nfiles = [\"lib.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("hostonly/lib.cpp"), "").unwrap();
        fs::write(
            root.join("tool/nomake.toml"),
            "[package]\nname = \"tool\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n\
             [dependencies]\nhostonly = { path = \"../hostonly\" }\n",
        )
        .unwrap();
        fs::write(root.join("tool/main.cpp"), "").unwrap();
        fs::write(
            root.join("app/nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n\
             [dependencies]\ntool = { path = \"../tool\" }\n\
             [[generate]]\ntool = \"tool\"\ninputs = [\"data/*.x\"]\noutputs = [\"{stem}.gen.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("app/main.cpp"), "").unwrap();
        fs::write(root.join("app/data/a.x"), "").unwrap();

        let ws = crate::scanner::load(&root.join("app"), Os::Emscripten).unwrap();
        let tools = tool_roots(&ws);
        assert_eq!(tools.len(), 1);
        let host_ws = crate::scanner::load_host_tools(&root, &tools).unwrap();
        let host_tc = Toolchain::for_tests(Family::Clang);
        let wasm_tc = Toolchain::for_tests(Family::Emscripten);
        let graph = build_with_host(
            &ws,
            &wasm_tc,
            Some((&host_ws, &host_tc)),
            false,
            &root,
            &root.join("build"),
            &UnityState::default(),
            false,
        )
        .unwrap();

        let host_link = graph
            .nodes
            .iter()
            .position(|node| node.desc == "LINK [host] tool")
            .unwrap();
        let gen = graph
            .nodes
            .iter()
            .find(|node| node.desc.starts_with("GEN tool"))
            .unwrap();
        assert!(gen.deps.iter().any(|edge| edge.node == host_link));
        assert!(gen.program.starts_with(root.join("build/host")));
        assert!(
            !graph.nodes.iter().any(|node| node.desc == "LINK tool"),
            "the generator tool and its shared host library must not be built for wasm"
        );

        // Without a host pass, a non-native tool artifact is still rejected safely.
        fs::write(
            root.join("tool/nomake.toml"),
            "[package]\nname = \"tool\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n",
        )
        .unwrap();
        let ws = crate::scanner::load(&root.join("app"), Os::Emscripten).unwrap();
        let error = build(&ws, &wasm_tc, false, &root, &root.join("build"))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("cannot run on the host"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_target_keeps_test_runtime_deps_on_target_and_generators_on_host() {
        let root = std::env::temp_dir().join(format!("nomake_rt_dep_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["gen", "helper", "plugin", "suite/data"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("gen/nomake.toml"),
            "[package]\nname = \"gen\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("gen/main.cpp"), "").unwrap();
        fs::write(
            root.join("helper/nomake.toml"),
            "[package]\nname = \"helper\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("helper/main.cpp"), "").unwrap();
        fs::write(
            root.join("plugin/nomake.toml"),
            "[package]\nname = \"plugin\"\ntype = \"shared\"\n[sources]\nfiles = [\"plugin.cpp\"]\n\
             [build]\npublic_defines = [\"PLUGIN_LEAK=1\"]\n",
        )
        .unwrap();
        fs::write(root.join("plugin/plugin.cpp"), "").unwrap();
        fs::write(
            root.join("suite/nomake.toml"),
            "[package]\nname = \"suite\"\ntype = \"test\"\n[sources]\nfiles = [\"test.cpp\"]\n\
             [dependencies]\ngen = { path = \"../gen\" }\nhelper = { path = \"../helper\" }\n\
             [[generate]]\ntool = \"gen\"\ninputs = [\"data/*.x\"]\noutputs = [\"{stem}.gen.cpp\"]\n\
             [test]\nruntime_deps = [\"helper\"]\n",
        )
        .unwrap();
        fs::write(root.join("suite/test.cpp"), "").unwrap();
        fs::write(root.join("suite/data/a.x"), "").unwrap();

        let ws = crate::scanner::load(&root.join("suite"), Os::Emscripten).unwrap();
        let tools = tool_roots(&ws);
        assert_eq!(tools, vec![crate::util::absolute(&root.join("gen"))]);
        let host_ws = crate::scanner::load_host_tools(&root, &tools).unwrap();
        let host_tc = Toolchain::for_tests(Family::Clang);
        let wasm_tc = Toolchain::for_tests(Family::Emscripten);
        let graph = build_with_host(
            &ws,
            &wasm_tc,
            Some((&host_ws, &host_tc)),
            false,
            &root,
            &root.join("build"),
            &UnityState::default(),
            false,
        )
        .unwrap();

        assert!(graph.nodes.iter().any(|n| n.desc == "LINK [host] gen"));
        assert!(!graph.nodes.iter().any(|n| n.desc == "LINK gen"));
        assert!(graph.nodes.iter().any(|n| n.desc == "LINK helper"));
        assert!(!graph.nodes.iter().any(|n| n.desc == "LINK [host] helper"));

        let suite_link = graph.nodes.iter().find(|n| n.desc == "LINK suite").unwrap();
        assert!(suite_link
            .inputs
            .iter()
            .all(|input| input.file_stem().and_then(|s| s.to_str()) != Some("helper")));

        // On native targets, a shared-library runtime_dep is built without being linked or leaking defines.
        fs::write(
            root.join("suite/nomake.toml"),
            "[package]\nname = \"suite\"\ntype = \"test\"\n[sources]\nfiles = [\"test.cpp\"]\n\
             [dependencies]\nhelper = { path = \"../helper\" }\nplugin = { path = \"../plugin\" }\n\
             [test]\nruntime_deps = [\"helper\", \"plugin\"]\n",
        )
        .unwrap();
        let native_ws = crate::scanner::load(&root.join("suite"), Os::host()).unwrap();
        let native_graph = build(&native_ws, &host_tc, false, &root, &root.join("build")).unwrap();
        assert!(native_graph.nodes.iter().any(|n| n.desc == "LINK helper"));
        assert!(native_graph.nodes.iter().any(|n| n.desc == "LINK plugin"));
        let native_suite_link = native_graph
            .nodes
            .iter()
            .find(|n| n.desc == "LINK suite")
            .unwrap();
        assert!(native_suite_link.inputs.iter().all(|input| {
            let name = input.file_name().and_then(|s| s.to_str()).unwrap_or("");
            !name.contains("helper") && !name.contains("plugin")
        }));
        let suite_idx = native_ws
            .pkgs
            .iter()
            .position(|p| p.name == "suite")
            .unwrap();
        let (_, suite_defines) = compile_scope(&native_ws, suite_idx, &root.join("gen"));
        assert!(!suite_defines.iter().any(|d| d.contains("PLUGIN_LEAK")));

        // A static library runtime_dep is rejected clearly.
        fs::write(
            root.join("helper/nomake.toml"),
            "[package]\nname = \"helper\"\ntype = \"static\"\n[sources]\nfiles = [\"main.cpp\"]\n",
        )
        .unwrap();
        let err = crate::scanner::load(&root.join("suite"), Os::host())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("runtime_deps 'helper' must be an executable or shared library"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pch_is_built_first_and_only_used_by_cpp_sources() {
        let root = std::env::temp_dir().join(format!("nomake_pch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n[build]\npch = \"src/pch.h\"\n",
        )
        .unwrap();
        fs::write(root.join("src/main.cpp"), "").unwrap();
        fs::write(root.join("src/util.c"), "").unwrap();
        let ws = crate::scanner::load(&root, Os::host()).unwrap();
        let out = root.join("build");

        // A missing header is reported instead of failing inside the compiler.
        let clang = Toolchain::for_tests(Family::Clang);
        assert!(build(&ws, &clang, false, &root, &out).is_err());
        fs::write(root.join("src/pch.h"), "").unwrap();

        let graph = build(&ws, &clang, false, &root, &out).unwrap();
        let node = |desc: &str| {
            graph
                .nodes
                .iter()
                .position(|node| node.desc.ends_with(desc))
                .unwrap()
        };
        let pch = node("pch.h");
        assert!(
            graph.nodes[pch].desc.starts_with("PCH")
                && graph.nodes[pch].args().join(" ").contains("-x c++-header")
        );

        let cpp = &graph.nodes[node("main.cpp")];
        assert!(cpp.args().join(" ").contains("-include-pch"));
        assert!(
            cpp.deps
                .iter()
                .any(|edge| edge.node == pch && !edge.order_only),
            "a rebuilt pch must rebuild the sources"
        );

        let c = &graph.nodes[node("util.c")];
        assert!(
            !c.args().join(" ").contains("-include-pch")
                && c.deps.iter().all(|edge| edge.node != pch)
        );

        let gcc = Toolchain::for_tests(Family::Gcc);
        assert!(build(&ws, &gcc, false, &root, &out).is_err());

        // MSVC-style compilers precompile through a stub source and link its object.
        let msvc = Toolchain::for_tests(Family::Msvc);
        let graph = build(&ws, &msvc, false, &root, &out).unwrap();
        let pch = graph
            .nodes
            .iter()
            .position(|node| node.desc.starts_with("PCH"))
            .unwrap();
        assert!(graph.nodes[pch].args().join(" ").contains("/Ycpch.h"));
        assert!(graph.nodes[pch].outputs[1]
            .to_string_lossy()
            .ends_with("pch.h.obj"));
        let cpp = graph
            .nodes
            .iter()
            .find(|node| node.desc.ends_with("main.cpp"))
            .unwrap();
        let args = cpp.args().join(" ");
        assert!(args.contains("/Yupch.h") && args.contains("/FIpch.h"));
        let link = graph
            .nodes
            .iter()
            .find(|node| node.desc.starts_with("LINK"))
            .unwrap();
        assert!(link
            .inputs
            .iter()
            .any(|input| input.to_string_lossy().ends_with("pch.h.obj")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn emscripten_graph_tracks_side_outputs_and_rejects_shared_libs() {
        let root = std::env::temp_dir().join(format!("nomake_wasm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let app = root.join("app");
        fs::create_dir_all(app.join("src")).unwrap();
        fs::write(app.join("src/main.cpp"), "int main() { return 0; }").unwrap();
        fs::write(
            app.join("nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n\
             [target.emscripten.build]\nlink_flags = [\"-O3\", \"--preload-file\", \"assets\"]\n",
        )
        .unwrap();
        let ws = crate::scanner::load(&app, Os::Emscripten).unwrap();
        let tc = Toolchain::for_tests(Family::Emscripten);
        let graph = build(&ws, &tc, true, &app, &root.join("out")).unwrap();

        let link = graph
            .nodes
            .iter()
            .find(|n| n.desc.starts_with("LINK"))
            .unwrap();
        let names: Vec<_> = link
            .outputs
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["app.html", "app.js", "app.wasm", "app.data"]);
        let link_args = link.args();
        assert!(
            link_args.contains(&"-O3".to_string()) && link_args.contains(&"assets".to_string())
        );

        fs::write(
            app.join("nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"shared\"\n",
        )
        .unwrap();
        let ws = crate::scanner::load(&app, Os::Emscripten).unwrap();
        let error = build(&ws, &tc, false, &app, &root.join("out"))
            .err()
            .unwrap();
        assert!(error.to_string().contains("cannot build shared libraries"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn link_false_and_output_subdir_place_artifacts_without_linking_or_leaking_scope() {
        let root = std::env::temp_dir().join(format!("nomake_link_false_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["plugin/include", "helper", "app", "suite", "flat_suite"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("plugin/nomake.toml"),
            "[package]\nname = \"plugin\"\ntype = \"shared\"\n\
             [sources]\nfiles = [\"p.cpp\"]\n\
             [include]\npublic = [\"include\"]\n\
             [build]\npublic_defines = [\"PLUGIN_LEAK=1\"]\noutput_subdir = \"plugins\"\n",
        )
        .unwrap();
        fs::write(root.join("plugin/p.cpp"), "").unwrap();
        fs::write(
            root.join("helper/nomake.toml"),
            "[package]\nname = \"helper\"\ntype = \"executable\"\n\
             [sources]\nfiles = [\"h.cpp\"]\n\
             [build]\noutput_subdir = \"tools\"\n",
        )
        .unwrap();
        fs::write(root.join("helper/h.cpp"), "").unwrap();
        fs::write(
            root.join("app/nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n\
             [sources]\nfiles = [\"main.cpp\"]\n\
             [dependencies]\nplugin = { path = \"../plugin\", link = false }\nhelper = { path = \"../helper\", link = false }\n",
        )
        .unwrap();
        fs::write(root.join("app/main.cpp"), "").unwrap();
        fs::write(
            root.join("suite/nomake.toml"),
            "[package]\nname = \"suite\"\ntype = \"test\"\n[sources]\nfiles = [\"t.cpp\"]\n",
        )
        .unwrap();
        fs::write(root.join("suite/t.cpp"), "").unwrap();
        fs::write(
            root.join("flat_suite/nomake.toml"),
            "[package]\nname = \"flat_suite\"\ntype = \"test\"\n\
             [sources]\nfiles = [\"t.cpp\"]\n[build]\noutput_subdir = \"\"\n",
        )
        .unwrap();
        fs::write(root.join("flat_suite/t.cpp"), "").unwrap();

        let ws = crate::scanner::load(&root.join("app"), Os::Windows).unwrap();
        let mut tc = Toolchain::for_tests_on(Family::Clang, Os::Windows);
        tc.linker = Some(crate::toolchain::Linker {
            program: "lld-link".into(),
            prefix: Vec::new(),
        });
        let out = root.join("out");
        let graph = build(&ws, &tc, true, &root, &out).unwrap();

        let app_link = graph.nodes.iter().find(|n| n.desc == "LINK app").unwrap();
        assert!(app_link.inputs.iter().all(|p| {
            let s = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !s.contains("plugin") && !s.contains("helper")
        }));
        let app_idx = ws.pkgs.iter().position(|p| p.name == "app").unwrap();
        let (incs, defs) = compile_scope(&ws, app_idx, &out.join("gen"));
        assert!(!defs.iter().any(|d| d.contains("PLUGIN_LEAK")));
        assert!(!incs.iter().any(|i| i.ends_with("plugin/include") || i.ends_with("plugin\\include")));

        let plugin_link = graph.nodes.iter().find(|n| n.desc == "LINK plugin").unwrap();
        assert!(plugin_link.outputs.contains(&out.join("plugins/plugin.dll")));
        assert!(plugin_link.outputs.contains(&out.join("plugins/plugin.lib")));
        assert!(plugin_link.outputs.contains(&out.join("plugins/plugin.pdb")));

        let helper_link = graph.nodes.iter().find(|n| n.desc == "LINK helper").unwrap();
        assert!(helper_link.outputs.contains(&out.join("tools/helper.exe")));
        assert!(helper_link.outputs.contains(&out.join("tools/helper.pdb")));

        // Default test output_subdir is `tests`; explicit `""` keeps it at root.
        let suite_ws = crate::scanner::load(&root.join("suite"), Os::Windows).unwrap();
        let suite_graph = build(&suite_ws, &tc, false, &root, &out).unwrap();
        assert_eq!(suite_graph.targets[0].artifact, out.join("tests/suite.exe"));
        assert_eq!(
            suite_graph.targets[0].launch,
            Some(Launch::Native(out.join("tests/suite.exe")))
        );

        let flat_ws = crate::scanner::load(&root.join("flat_suite"), Os::Windows).unwrap();
        let flat_graph = build(&flat_ws, &tc, false, &root, &out).unwrap();
        assert_eq!(flat_graph.targets[0].artifact, out.join("flat_suite.exe"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn internal_static_libs_use_lld_start_lib_unless_sole_root() {
        let root = std::env::temp_dir().join(format!("nomake_start_lib_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(
            root.join("lib/nomake.toml"),
            "[package]\nname = \"lib\"\ntype = \"static\"\n[sources]\nfiles = [\"lib.c\"]\n",
        )
        .unwrap();
        fs::write(root.join("lib/lib.c"), "int lib_fn(void) { return 1; }\n").unwrap();
        fs::write(
            root.join("app/nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n[sources]\nfiles = [\"main.c\"]\n\
             [dependencies]\nlib = { path = \"../lib\" }\n",
        )
        .unwrap();
        fs::write(root.join("app/main.c"), "int lib_fn(void); int main(void) { return lib_fn(); }\n")
            .unwrap();

        let mut tc = Toolchain::for_tests_on(Family::Clang, Os::Windows);
        tc.linker = Some(crate::toolchain::Linker {
            program: "lld-link.exe".into(),
            prefix: Vec::new(),
        });
        let out = root.join("out");

        // Building app treats internal static lib lazily via `/start-lib ... /end-lib`, skipping AR.
        let app_ws = crate::scanner::load(&root.join("app"), Os::Windows).unwrap();
        let app_graph = build(&app_ws, &tc, false, &root, &out).unwrap();
        assert!(!app_graph.nodes.iter().any(|n| n.kind == NodeKind::Archive));
        let app_link = app_graph
            .nodes
            .iter()
            .find(|n| n.desc == "LINK app")
            .unwrap();
        let link_args = app_link.args();
        let start = link_args.iter().position(|a| a == "/start-lib").unwrap();
        let end = link_args.iter().position(|a| a == "/end-lib").unwrap();
        assert!(start < end);
        assert!(link_args[start + 1..end]
            .iter()
            .any(|a| a.ends_with("lib.c.o")));
        let lib_compile_idx = app_graph
            .nodes
            .iter()
            .position(|n| n.desc.contains("lib.c"))
            .unwrap();
        assert!(app_link
            .deps
            .iter()
            .any(|edge| edge.node == lib_compile_idx && !edge.order_only));

        // Building `lib` as the sole root still emits its `.lib` archive.
        let lib_ws = crate::scanner::load(&root.join("lib"), Os::Windows).unwrap();
        let lib_graph = build(&lib_ws, &tc, false, &root, &out).unwrap();
        assert!(lib_graph.nodes.iter().any(|n| n.kind == NodeKind::Archive));

        fs::remove_dir_all(root).unwrap();
    }
}
