//! The graph as a file: toolchains, environments and compile configs are shared by thousands of nodes, so each is stored once and referred to by index.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{
    dependents_of, Args, CompileCfg, DepStyle, Edge, Graph, Header, Node, NodeKind, PkgInfo,
    Target, ToolEnv, UnityRole,
};
use crate::config::Crt;
use crate::toolchain::{SourceLang, Toolchain};
use crate::util::Map;

struct RefInterner<'a, T> {
    ids: Map<*const T, u32>,
    items: Vec<&'a T>,
}

impl<'a, T> RefInterner<'a, T> {
    fn new() -> Self {
        Self {
            ids: Map::default(),
            items: Vec::new(),
        }
    }

    fn id(&mut self, item: &'a Arc<T>) -> u32 {
        *self.ids.entry(Arc::as_ptr(item)).or_insert_with(|| {
            self.items.push(item.as_ref());
            (self.items.len() - 1) as u32
        })
    }
}

struct PathRefInterner<'a> {
    ids: Map<&'a Path, u32>,
    items: Vec<&'a Path>,
}

impl<'a> PathRefInterner<'a> {
    fn new() -> Self {
        Self {
            ids: Map::default(),
            items: Vec::new(),
        }
    }

    fn id(&mut self, path: &'a Path) -> u32 {
        *self.ids.entry(path).or_insert_with(|| {
            self.items.push(path);
            (self.items.len() - 1) as u32
        })
    }
}

#[derive(Deserialize)]
struct CfgFile {
    tc: u32,
    std: String,
    includes: Vec<PathBuf>,
    defines: Vec<String>,
    flags: Vec<String>,
    release: bool,
    crt: Crt,
    pch: Option<(String, PathBuf)>,
    hash: u64,
}

#[derive(Serialize)]
struct CfgFileRef<'a> {
    tc: u32,
    std: &'a str,
    includes: &'a [PathBuf],
    defines: &'a [String],
    flags: &'a [String],
    release: bool,
    crt: Crt,
    pch: &'a Option<(String, PathBuf)>,
    hash: u64,
}

#[derive(Deserialize)]
enum ArgsFile {
    Fixed(Vec<String>),
    Compile { cfg: u32, lang: SourceLang },
}

#[derive(Serialize)]
enum ArgsFileRef<'a> {
    Fixed(&'a [String]),
    Compile { cfg: u32, lang: SourceLang },
}

#[derive(Deserialize)]
struct NodeFile {
    kind: NodeKind,
    pkg: u32,
    desc: String,
    program: u32,
    args: ArgsFile,
    cwd: u32,
    env: Option<u32>,
    inputs: Vec<PathBuf>,
    outputs: Vec<PathBuf>,
    deps: Vec<Edge>,
    dep_style: DepStyle,
    rm_outputs: bool,
    cutoff: bool,
    unity: Option<UnityRole>,
    hash: u64,
}

#[derive(Serialize)]
struct NodeFileRef<'a> {
    kind: NodeKind,
    pkg: u32,
    desc: &'a str,
    program: u32,
    args: ArgsFileRef<'a>,
    cwd: u32,
    env: Option<u32>,
    inputs: &'a [PathBuf],
    outputs: &'a [PathBuf],
    deps: &'a [Edge],
    dep_style: &'a DepStyle,
    rm_outputs: bool,
    cutoff: bool,
    unity: &'a Option<UnityRole>,
    hash: u64,
}

#[derive(Deserialize)]
struct HeaderFile {
    path: PathBuf,
    cfg: u32,
    obj: PathBuf,
}

#[derive(Serialize)]
struct HeaderFileRef<'a> {
    path: &'a Path,
    cfg: u32,
    obj: &'a Path,
}

#[derive(Deserialize)]
pub struct GraphFile {
    pkgs: Vec<PkgInfo>,
    toolchains: Vec<Toolchain>,
    envs: Vec<ToolEnv>,
    paths: Vec<PathBuf>,
    cfgs: Vec<CfgFile>,
    nodes: Vec<NodeFile>,
    headers: Vec<HeaderFile>,
    root_dir: PathBuf,
    targets: Vec<Target>,
}

#[derive(Serialize)]
pub struct GraphFileRef<'a> {
    pkgs: &'a [PkgInfo],
    toolchains: Vec<&'a Toolchain>,
    envs: Vec<&'a ToolEnv>,
    paths: Vec<&'a Path>,
    cfgs: Vec<CfgFileRef<'a>>,
    nodes: Vec<NodeFileRef<'a>>,
    headers: Vec<HeaderFileRef<'a>>,
    root_dir: &'a Path,
    targets: &'a [Target],
}

impl<'a> GraphFileRef<'a> {
    pub fn new(graph: &'a Graph) -> Self {
        let mut toolchains = RefInterner::new();
        let mut envs = RefInterner::new();
        let mut paths = PathRefInterner::new();
        let mut cfgs = RefInterner::new();
        let nodes = graph
            .nodes
            .iter()
            .map(|node| NodeFileRef {
                kind: node.kind,
                pkg: node.pkg,
                desc: &node.desc,
                program: paths.id(&node.program),
                args: match &node.args {
                    Args::Fixed(args) => ArgsFileRef::Fixed(args),
                    Args::Compile { cfg, lang } => ArgsFileRef::Compile {
                        cfg: cfgs.id(cfg),
                        lang: *lang,
                    },
                },
                cwd: paths.id(&node.cwd),
                env: node.env.as_ref().map(|env| envs.id(env)),
                inputs: &node.inputs,
                outputs: &node.outputs,
                deps: &node.deps,
                dep_style: &node.dep_style,
                rm_outputs: node.rm_outputs,
                cutoff: node.cutoff,
                unity: &node.unity,
                hash: node.hash,
            })
            .collect();
        let headers = graph
            .headers
            .iter()
            .map(|header| HeaderFileRef {
                path: &header.path,
                cfg: cfgs.id(&header.cfg),
                obj: &header.obj,
            })
            .collect();
        let cfg_files = cfgs
            .items
            .into_iter()
            .map(|cfg| CfgFileRef {
                tc: toolchains.id(&cfg.tc),
                std: &cfg.std,
                includes: &cfg.includes,
                defines: &cfg.defines,
                flags: &cfg.flags,
                release: cfg.release,
                crt: cfg.crt,
                pch: &cfg.pch,
                hash: cfg.hash,
            })
            .collect();
        GraphFileRef {
            pkgs: &graph.pkgs,
            toolchains: toolchains.items,
            envs: envs.items,
            paths: paths.items,
            cfgs: cfg_files,
            nodes,
            headers,
            root_dir: &graph.root_dir,
            targets: &graph.targets,
        }
    }
}

impl GraphFile {
    pub fn into_graph(self) -> Option<Graph> {
        let toolchains: Vec<Arc<Toolchain>> = self.toolchains.into_iter().map(Arc::new).collect();
        let envs: Vec<Arc<ToolEnv>> = self.envs.into_iter().map(Arc::new).collect();
        let paths = &self.paths;
        let cfgs: Vec<Arc<CompileCfg>> = self
            .cfgs
            .into_iter()
            .map(|cfg| {
                Some(Arc::new(CompileCfg {
                    tc: toolchains.get(cfg.tc as usize)?.clone(),
                    std: cfg.std,
                    includes: cfg.includes,
                    defines: cfg.defines,
                    flags: cfg.flags,
                    release: cfg.release,
                    crt: cfg.crt,
                    pch: cfg.pch,
                    hash: cfg.hash,
                }))
            })
            .collect::<Option<_>>()?;
        let nodes: Vec<Node> = self
            .nodes
            .into_iter()
            .map(|node| {
                let args = match node.args {
                    ArgsFile::Fixed(args) => Args::Fixed(args),
                    ArgsFile::Compile { cfg, lang } => Args::Compile {
                        cfg: cfgs.get(cfg as usize)?.clone(),
                        lang,
                    },
                };
                let env = match node.env {
                    Some(env) => Some(envs.get(env as usize)?.clone()),
                    None => None,
                };
                Some(Node {
                    kind: node.kind,
                    pkg: node.pkg,
                    desc: node.desc,
                    program: paths.get(node.program as usize)?.clone(),
                    args,
                    cwd: paths.get(node.cwd as usize)?.clone(),
                    env,
                    inputs: node.inputs,
                    outputs: node.outputs,
                    deps: node.deps,
                    dep_style: node.dep_style,
                    rm_outputs: node.rm_outputs,
                    cutoff: node.cutoff,
                    unity: node.unity,
                    hash: node.hash,
                })
            })
            .collect::<Option<_>>()?;
        let headers = self
            .headers
            .into_iter()
            .map(|header| {
                Some(Header {
                    path: header.path,
                    cfg: cfgs.get(header.cfg as usize)?.clone(),
                    obj: header.obj,
                })
            })
            .collect::<Option<_>>()?;
        Some(Graph {
            dependents: dependents_of(&nodes)?,
            pkgs: self.pkgs,
            nodes,
            headers,
            root_dir: self.root_dir,
            targets: self.targets,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Os;
    use crate::dag::build_with_host;
    use crate::toolchain::{Family, Toolchain};
    use crate::unity::UnityState;
    use std::fs;

    #[test]
    fn borrowed_graph_file_roundtrips_through_postcard() {
        let root = std::env::temp_dir().join(format!("nomake_cache_rt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("include")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("include/h.h"), "#pragma once\n").unwrap();
        fs::write(root.join("src/a.cpp"), "#include \"h.h\"\nint main() { return 0; }\n").unwrap();
        fs::write(
            root.join("nomake.toml"),
            "[package]\nname = \"app\"\ntype = \"executable\"\n",
        )
        .unwrap();

        let ws = crate::scanner::load(&root, Os::host()).unwrap();
        let tc = Toolchain::for_tests(Family::Clang);
        let graph = build_with_host(&ws, &tc, None, false, &root, &root.join("out"), &UnityState::default(), false)
            .unwrap();

        let bytes = postcard::to_stdvec(&GraphFileRef::new(&graph)).unwrap();
        let decoded: GraphFile = postcard::from_bytes(&bytes).unwrap();
        assert!(decoded.paths.len() <= graph.nodes.len() * 2);
        let rebuilt = decoded.into_graph().unwrap();

        assert_eq!(rebuilt.pkgs, graph.pkgs);
        assert_eq!(rebuilt.root_dir, graph.root_dir);
        assert_eq!(rebuilt.targets.len(), graph.targets.len());
        assert_eq!(rebuilt.targets[0].artifact, graph.targets[0].artifact);
        assert_eq!(rebuilt.headers.len(), graph.headers.len());
        assert_eq!(rebuilt.nodes.len(), graph.nodes.len());
        for (a, b) in rebuilt.nodes.iter().zip(&graph.nodes) {
            assert_eq!(a.pkg, b.pkg);
            assert_eq!(a.desc, b.desc);
            assert_eq!(a.program, b.program);
            assert_eq!(a.cwd, b.cwd);
            assert_eq!(a.inputs, b.inputs);
            assert_eq!(a.outputs, b.outputs);
            assert_eq!(a.hash, b.hash);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
