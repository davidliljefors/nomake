//! The graph as a file: toolchains, environments and compile configs are shared by thousands of nodes, so each is stored once and referred to by index.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{
    dependents_of, Args, CompileCfg, DepStyle, Edge, Graph, Header, Node, NodeKind, Target,
    ToolEnv, UnityRole,
};
use crate::config::Crt;
use crate::toolchain::Toolchain;

struct Interner<T> {
    ids: HashMap<*const T, u32>,
    items: Vec<Arc<T>>,
}

impl<T> Interner<T> {
    fn new() -> Interner<T> {
        Interner {
            ids: HashMap::new(),
            items: Vec::new(),
        }
    }

    fn id(&mut self, item: &Arc<T>) -> u32 {
        *self.ids.entry(Arc::as_ptr(item)).or_insert_with(|| {
            self.items.push(item.clone());
            (self.items.len() - 1) as u32
        })
    }
}

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
enum ArgsFile {
    Fixed(Vec<String>),
    Compile { cfg: u32, lang: crate::toolchain::SourceLang },
}

#[derive(Serialize, Deserialize)]
struct NodeFile {
    kind: NodeKind,
    desc: String,
    program: PathBuf,
    args: ArgsFile,
    cwd: PathBuf,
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

#[derive(Serialize, Deserialize)]
struct HeaderFile {
    path: PathBuf,
    cfg: u32,
    obj: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub struct GraphFile {
    toolchains: Vec<Toolchain>,
    envs: Vec<ToolEnv>,
    cfgs: Vec<CfgFile>,
    nodes: Vec<NodeFile>,
    headers: Vec<HeaderFile>,
    root_dir: PathBuf,
    targets: Vec<Target>,
}

impl GraphFile {
    pub fn new(graph: &Graph) -> GraphFile {
        let mut toolchains = Interner::new();
        let mut envs = Interner::new();
        let mut cfgs = Interner::new();
        let nodes = graph
            .nodes
            .iter()
            .map(|node| NodeFile {
                kind: node.kind,
                desc: node.desc.clone(),
                program: node.program.clone(),
                args: match &node.args {
                    Args::Fixed(args) => ArgsFile::Fixed(args.clone()),
                    Args::Compile { cfg, lang } => ArgsFile::Compile {
                        cfg: cfgs.id(cfg),
                        lang: *lang,
                    },
                },
                cwd: node.cwd.clone(),
                env: node.env.as_ref().map(|env| envs.id(env)),
                inputs: node.inputs.clone(),
                outputs: node.outputs.clone(),
                deps: node.deps.clone(),
                dep_style: node.dep_style.clone(),
                rm_outputs: node.rm_outputs,
                cutoff: node.cutoff,
                unity: node.unity.clone(),
                hash: node.hash,
            })
            .collect();
        let headers = graph
            .headers
            .iter()
            .map(|header| HeaderFile {
                path: header.path.clone(),
                cfg: cfgs.id(&header.cfg),
                obj: header.obj.clone(),
            })
            .collect();
        let cfg_files = cfgs
            .items
            .iter()
            .map(|cfg| CfgFile {
                tc: toolchains.id(&cfg.tc),
                std: cfg.std.clone(),
                includes: cfg.includes.clone(),
                defines: cfg.defines.clone(),
                flags: cfg.flags.clone(),
                release: cfg.release,
                crt: cfg.crt,
                pch: cfg.pch.clone(),
                hash: cfg.hash,
            })
            .collect();
        GraphFile {
            toolchains: toolchains.items.iter().map(|tc| (**tc).clone()).collect(),
            envs: envs.items.iter().map(|env| (**env).clone()).collect(),
            cfgs: cfg_files,
            nodes,
            headers,
            root_dir: graph.root_dir.clone(),
            targets: graph.targets.clone(),
        }
    }

    pub fn into_graph(self) -> Option<Graph> {
        let toolchains: Vec<Arc<Toolchain>> = self.toolchains.into_iter().map(Arc::new).collect();
        let envs: Vec<Arc<ToolEnv>> = self.envs.into_iter().map(Arc::new).collect();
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
                    desc: node.desc,
                    program: node.program,
                    args,
                    cwd: node.cwd,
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
            nodes,
            headers,
            root_dir: self.root_dir,
            targets: self.targets,
        })
    }
}
