use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::hash_map::Entry as MapEntry;
use std::collections::BinaryHeap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{Arc, Condvar, Mutex};
use std::time::UNIX_EPOCH;

use rayon::prelude::*;

use crate::dag::{DepStyle, Graph, Node, NodeKind, UnityRole};
use crate::progress::{self, Progress};
use crate::state::{Content, Entry, State};
use crate::util::{self, Map};
use crate::Result;

pub struct UnityEdit {
    pub pkg: String,
    pub max_standalone: usize,
    pub files: Vec<PathBuf>,
}

pub struct Summary {
    pub ok: bool,
    pub ran: usize,
    /// Cold unity-bucket member files modified since the last build that should be ejected to standalone.
    pub ejected: Vec<UnityEdit>,
    /// Already-standalone files modified in this build, used to bump their LRU recency.
    pub touched_standalone: Vec<UnityEdit>,
}

fn nanos(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos() as u64)
}

/// Nanoseconds since the epoch; 0 means the file does not exist.
fn stat(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |metadata| nanos(&metadata))
}

/// Directories holding at least this many wanted files are listed instead of stat'ing each file. A listing carries
/// every entry's mtime without opening the files, which on Windows is much cheaper than a stat even for a few files.
const LIST_MIN: usize = if cfg!(windows) { 1 } else { 16 };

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

enum Slot {
    One(usize),
    Many(Vec<usize>),
}

/// mtimes by path id, read once up front; a node refreshes its outputs' entries when it finishes.
struct Stats {
    paths: Vec<Arc<str>>,
    mtimes: Vec<AtomicU64>,
    /// When a product's content last changed; 0 means "same as its mtime".
    stamps: Vec<AtomicU64>,
}

impl Stats {
    /// A directory listing carries every entry's mtime, which is far cheaper than one stat per file.
    fn scan(paths: Vec<Arc<str>>, contents: Vec<(u32, Content)>) -> Stats {
        let mtimes: Vec<AtomicU64> = (0..paths.len()).map(|_| AtomicU64::new(0)).collect();
        let mut by_dir: Map<&str, Vec<(usize, &str)>> = Map::default();
        for (id, path) in paths.iter().enumerate() {
            let path: &str = path.as_ref();
            let (dir, name) = path.rsplit_once(['\\', '/']).unwrap_or((".", path));
            by_dir.entry(dir).or_default().push((id, name));
        }
        let dirs: Vec<(&str, Vec<(usize, &str)>)> = by_dir.into_iter().collect();
        dirs.par_iter().for_each(|(dir, files)| {
            if files.len() < LIST_MIN {
                for &(id, _) in files {
                    mtimes[id].store(stat(Path::new(paths[id].as_ref())), Relaxed);
                }
                return;
            }
            let mut wanted: Map<Cow<str>, Slot> =
                Map::with_capacity_and_hasher(files.len(), Default::default());
            for &(id, name) in files {
                match wanted.entry(fold(name)) {
                    MapEntry::Vacant(e) => {
                        e.insert(Slot::One(id));
                    }
                    MapEntry::Occupied(mut e) => match e.get_mut() {
                        Slot::One(prev) => {
                            let first = *prev;
                            *e.get_mut() = Slot::Many(vec![first, id]);
                        }
                        Slot::Many(list) => list.push(id),
                    },
                }
            }
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                if let Some(slot) = wanted.get(&*fold(&entry.file_name().to_string_lossy())) {
                    let mtime = match entry.file_type() {
                        // A listing reports a link's own time; builds care about its target's.
                        Ok(kind) if kind.is_symlink() => stat(&entry.path()),
                        _ => entry.metadata().map_or(0, |metadata| nanos(&metadata)),
                    };
                    match slot {
                        Slot::One(id) => mtimes[*id].store(mtime, Relaxed),
                        Slot::Many(ids) => {
                            for &id in ids {
                                mtimes[id].store(mtime, Relaxed);
                            }
                        }
                    }
                }
            }
        });
        drop(dirs);
        let stamps: Vec<AtomicU64> = (0..paths.len()).map(|_| AtomicU64::new(0)).collect();
        for (id, content) in contents {
            if mtimes[id as usize].load(Relaxed) == content.mtime {
                stamps[id as usize].store(content.stamp, Relaxed);
            }
        }
        Stats {
            paths,
            mtimes,
            stamps,
        }
    }

    fn mtime(&self, id: u32) -> u64 {
        self.mtimes[id as usize].load(Acquire)
    }

    fn stamp(&self, id: u32) -> u64 {
        match self.stamps[id as usize].load(Acquire) {
            0 => self.mtime(id),
            stamp => stamp,
        }
    }
}

struct Queue {
    ready: BinaryHeap<(u32, Reverse<usize>)>,
    in_flight: usize,
}

struct Ctx<'a> {
    graph: &'a Graph,
    state: &'a State,
    stats: Stats,
    ins: Vec<Vec<u32>>,
    outs: Vec<Vec<u32>>,
    initial_stale: Vec<bool>,
    candidate: Vec<bool>,
    est: Vec<bool>,
    priority: Vec<u32>,
    remaining: Vec<AtomicUsize>,
    queue: Mutex<Queue>,
    wake: Condvar,
    created_dirs: Mutex<util::Set<PathBuf>>,
    active_links: AtomicUsize,
    jobs: usize,
    candidate_links: usize,
    rebuilt: Vec<AtomicBool>,
    failed: AtomicBool,
    started: AtomicUsize,
    progress: &'a Progress<'a>,
}

/// Diagnostics behind `-d`.
#[derive(Clone, Copy, Default)]
pub struct Debug {
    /// Print why each step is out of date.
    pub explain: bool,
    /// Print how long each phase of the run took.
    pub stats: bool,
}

pub fn run(
    graph: &Graph,
    state: &State,
    jobs: usize,
    verbose: bool,
    debug: Debug,
    allow_eject: bool,
) -> Result<Summary> {
    let Debug {
        explain,
        stats: show_stats,
    } = debug;
    let clock = std::time::Instant::now();
    let lap = |what: &str| {
        if show_stats {
            println!("nomake: stats: {what} at {:.1?}", clock.elapsed());
        }
    };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?;

    let paths_of = |list: fn(&Node) -> &[PathBuf]| {
        let lists: Vec<&[PathBuf]> = graph.nodes.iter().map(list).collect();
        pool.install(|| state.intern_lists(&lists))
    };
    let ins = paths_of(|node| &node.inputs);
    let outs = paths_of(|node| &node.outputs);
    let unity_members: Vec<Vec<u32>> = {
        let lists: Vec<&[PathBuf]> = graph
            .nodes
            .iter()
            .map(|node| match &node.unity {
                Some(UnityRole::Bucket { members, .. }) => members.as_slice(),
                _ => &[],
            })
            .collect();
        pool.install(|| state.intern_lists(&lists))
    };
    lap("paths interned");
    let stats = pool.install(|| Stats::scan(state.paths(), state.contents()));
    lap(&format!("{} files stat'ed", stats.paths.len()));

    // Detect edited source files inside previously-built unity buckets so they can be ejected before compiling.
    let mut ejected_by_pkg: std::collections::BTreeMap<String, (usize, Vec<PathBuf>)> =
        std::collections::BTreeMap::new();
    let mut touched_by_pkg: std::collections::BTreeMap<String, (usize, Vec<PathBuf>)> =
        std::collections::BTreeMap::new();
    state.with_entries(|entries| {
        for (idx, node) in graph.nodes.iter().enumerate() {
            match &node.unity {
                Some(UnityRole::Bucket {
                    pkg,
                    max_standalone,
                    members,
                }) if allow_eject && *max_standalone > 0 => {
                    if let Some(entry) = entries.get(&outs[idx][0]) {
                        for (member, &member_id) in members.iter().zip(&unity_members[idx]) {
                            if stats.stamp(member_id) > entry.inputs
                                && entry.deps.contains(&member_id)
                            {
                                ejected_by_pkg
                                    .entry(pkg.clone())
                                    .or_insert_with(|| (*max_standalone, Vec::new()))
                                    .1
                                    .push(member.clone());
                            }
                        }
                    }
                }
                Some(UnityRole::Standalone {
                    pkg,
                    max_standalone,
                }) if *max_standalone > 0 => {
                    if let Some(entry) = entries.get(&outs[idx][0]) {
                        if stats.stamp(ins[idx][0]) > entry.inputs {
                            touched_by_pkg
                                .entry(pkg.clone())
                                .or_insert_with(|| (*max_standalone, Vec::new()))
                                .1
                                .push(node.inputs[0].clone());
                        }
                    }
                }
                _ => {}
            }
        }
    });
    if !ejected_by_pkg.is_empty() {
        let ejected = ejected_by_pkg
            .into_iter()
            .map(|(pkg, (max_standalone, files))| UnityEdit {
                pkg,
                max_standalone,
                files,
            })
            .collect();
        return Ok(Summary {
            ok: true,
            ran: 0,
            ejected,
            touched_standalone: Vec::new(),
        });
    }
    let touched_standalone: Vec<UnityEdit> = touched_by_pkg
        .into_iter()
        .map(|(pkg, (max_standalone, files))| UnityEdit {
            pkg,
            max_standalone,
            files,
        })
        .collect();

    let count = graph.nodes.len();
    let initial_stale: Vec<bool> = state.with_entries(|entries| {
        if explain {
            (0..count)
                .map(|idx| {
                    let reason = stale_reason_in(graph, &stats, &ins, &outs, idx, entries);
                    if let Some(reason) = &reason {
                        println!(
                            "nomake: explain: {}: {reason}",
                            graph.nodes[idx].outputs[0].display()
                        );
                    }
                    reason.is_some()
                })
                .collect()
        } else {
            pool.install(|| {
                (0..count)
                    .into_par_iter()
                    .map(|idx| is_stale_fast(graph, &stats, &ins, &outs, idx, entries))
                    .collect()
            })
        }
    });

    // Estimate the work up front so progress reads [n/total], and mark the dirty/reachable candidate subgraph.
    let mut est = vec![false; count];
    let mut candidate = vec![false; count];
    state.with_entries(|entries| {
        for idx in 0..count {
            let self_stale = initial_stale[idx];
            est[idx] = self_stale
                || graph.nodes[idx].deps.iter().any(|edge| {
                    est[edge.node]
                        && (!edge.order_only || consumes_in(&outs, idx, edge.node, entries))
                });
            candidate[idx] =
                self_stale || graph.nodes[idx].deps.iter().any(|edge| candidate[edge.node]);
        }
    });
    let est_total = est.iter().filter(|&&stale| stale).count();
    lap("staleness checked");
    if est_total == 0 {
        return Ok(Summary {
            ok: true,
            ran: 0,
            ejected: Vec::new(),
            touched_standalone,
        });
    }

    let candidate_count = candidate.iter().filter(|&&c| c).count();
    let candidate_links = candidate
        .iter()
        .enumerate()
        .filter(|&(i, &c)| c && graph.nodes[i].kind == NodeKind::Link)
        .count();
    let priority = compute_priorities(graph, &candidate);

    let remaining: Vec<AtomicUsize> = (0..count)
        .map(|idx| {
            if candidate[idx] {
                let active_deps = graph.nodes[idx]
                    .deps
                    .iter()
                    .filter(|edge| candidate[edge.node])
                    .count();
                AtomicUsize::new(active_deps)
            } else {
                AtomicUsize::new(0)
            }
        })
        .collect();
    let mut ready = BinaryHeap::new();
    for idx in 0..count {
        if candidate[idx] && remaining[idx].load(Relaxed) == 0 {
            ready.push((priority[idx], Reverse(idx)));
        }
    }

    let mode = progress::Mode::detect(verbose);
    let progress = Progress::new(graph, est_total, mode);

    let ctx = Ctx {
        graph,
        state,
        stats,
        ins,
        outs,
        initial_stale,
        candidate,
        est,
        priority,
        remaining,
        queue: Mutex::new(Queue {
            ready,
            in_flight: 0,
        }),
        wake: Condvar::new(),
        created_dirs: Mutex::new(util::Set::default()),
        active_links: AtomicUsize::new(0),
        jobs,
        candidate_links,
        rebuilt: (0..count).map(|_| AtomicBool::new(false)).collect(),
        failed: AtomicBool::new(false),
        started: AtomicUsize::new(0),
        progress: &progress,
    };

    let ctx = &ctx;
    let workers = jobs.min(candidate_count.max(1));
    pool.scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|_| loop {
                let idx = {
                    let mut q = ctx.queue.lock().unwrap();
                    loop {
                        if ctx.failed.load(Acquire) {
                            return;
                        }
                        if let Some((_, Reverse(idx))) = q.ready.pop() {
                            q.in_flight += 1;
                            break idx;
                        }
                        if q.in_flight == 0 {
                            return;
                        }
                        q = ctx.wake.wait(q).unwrap();
                    }
                };
                ctx.run_node(idx);
            });
        }
    });
    progress.finish();
    state.flush();

    Ok(Summary {
        ok: !ctx.failed.load(Acquire),
        ran: ctx.started.load(Acquire),
        ejected: Vec::new(),
        touched_standalone,
    })
}

fn compute_priorities(graph: &Graph, candidate: &[bool]) -> Vec<u32> {
    let count = graph.nodes.len();
    let mut priority = vec![0u32; count];
    for idx in (0..count).rev() {
        if !candidate[idx] {
            continue;
        }
        let base = match graph.nodes[idx].kind {
            NodeKind::Generate => 8,
            NodeKind::Link => 6,
            NodeKind::Compile => 4,
            NodeKind::Archive => 3,
            NodeKind::Resource => 2,
        };
        let mut max_child = 0u32;
        let mut fanout = 0u32;
        for &dep in &graph.dependents[idx] {
            if candidate[dep] {
                max_child = max_child.max(priority[dep]);
                fanout += 1;
            }
        }
        priority[idx] = base + max_child + fanout.min(32);
    }
    priority
}

fn is_lld_link(program: &Path) -> bool {
    program
        .file_stem()
        .is_some_and(|stem| stem.to_string_lossy().to_ascii_lowercase().contains("lld-link"))
}

struct ActiveGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AcqRel);
    }
}

fn consumes_in(
    outs: &[Vec<u32>],
    idx: usize,
    dep: usize,
    entries: &Map<u32, Arc<Entry>>,
) -> bool {
    entries.get(&outs[idx][0]).is_some_and(|entry| {
        entry
            .deps
            .iter()
            .any(|dep_id| outs[dep].contains(dep_id))
    })
}

fn is_stale_fast(
    graph: &Graph,
    stats: &Stats,
    ins: &[Vec<u32>],
    outs: &[Vec<u32>],
    idx: usize,
    entries: &Map<u32, Arc<Entry>>,
) -> bool {
    let mut oldest_output = u64::MAX;
    for &out in &outs[idx] {
        let mtime = stats.mtime(out);
        if mtime == 0 {
            return true;
        }
        oldest_output = oldest_output.min(mtime);
    }
    let Some(entry) = entries.get(&outs[idx][0]) else {
        return true;
    };
    if entry.hash != graph.nodes[idx].hash || entry.mtime != oldest_output {
        return true;
    }
    ins[idx].iter().chain(&entry.deps).any(|&dep| {
        let stamp = stats.stamp(dep);
        stamp == 0 || stamp > entry.inputs
    })
}

fn stale_reason_in(
    graph: &Graph,
    stats: &Stats,
    ins: &[Vec<u32>],
    outs: &[Vec<u32>],
    idx: usize,
    entries: &Map<u32, Arc<Entry>>,
) -> Option<String> {
    let mut oldest_output = u64::MAX;
    for &out in &outs[idx] {
        let mtime = stats.mtime(out);
        if mtime == 0 {
            return Some(format!(
                "output {} is missing",
                stats.paths[out as usize]
            ));
        }
        oldest_output = oldest_output.min(mtime);
    }
    let Some(entry) = entries.get(&outs[idx][0]) else {
        return Some("never built".into());
    };
    if entry.hash != graph.nodes[idx].hash {
        return Some("command line changed".into());
    }
    if entry.mtime != oldest_output {
        return Some("output modified outside the build".into());
    }
    // Inputs are measured against what the last run saw, not against outputs a tool may have left alone.
    ins[idx].iter().chain(&entry.deps).find_map(|&dep| {
        let stamp = stats.stamp(dep);
        let path = || &stats.paths[dep as usize];
        if stamp == 0 {
            Some(format!("input {} is missing", path()))
        } else if stamp > entry.inputs {
            Some(format!("input {} is newer than the last run", path()))
        } else {
            None
        }
    })
}

impl<'a> Ctx<'a> {
    fn is_stale(&self, idx: usize) -> bool {
        self.state.with_entries(|entries| {
            is_stale_fast(self.graph, &self.stats, &self.ins, &self.outs, idx, entries)
        })
    }

    fn ensure_dir(&self, dir: &Path) -> std::io::Result<()> {
        if self.created_dirs.lock().unwrap().contains(dir) {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        self.created_dirs.lock().unwrap().insert(dir.to_path_buf());
        Ok(())
    }

    fn run_node(&self, idx: usize) {
        let ok = if self.failed.load(Acquire) {
            false
        } else {
            match self.execute(idx) {
                Some(rebuilt) => {
                    self.rebuilt[idx].store(rebuilt, Release);
                    true
                }
                None => {
                    self.failed.store(true, Release);
                    false
                }
            }
        };
        let mut newly_ready = Vec::new();
        if ok {
            for &dependent in &self.graph.dependents[idx] {
                if self.candidate[dependent] && self.remaining[dependent].fetch_sub(1, AcqRel) == 1
                {
                    newly_ready.push(dependent);
                }
            }
        }
        let mut q = self.queue.lock().unwrap();
        q.in_flight -= 1;
        let pushed = newly_ready.len();
        for dep in newly_ready {
            q.ready.push((self.priority[dep], Reverse(dep)));
        }
        if !ok || (q.in_flight == 0 && q.ready.is_empty()) || q.ready.len() > 1 {
            self.wake.notify_all();
        } else if pushed == 1 {
            self.wake.notify_one();
        }
    }

    /// `Some(true)` if the node ran and its product changed; `Some(false)` if it was up to date or rewrote identical bytes; `None` on failure.
    fn execute(&self, idx: usize) -> Option<bool> {
        let node = &self.graph.nodes[idx];
        let rebuilt_normal = node
            .deps
            .iter()
            .any(|edge| !edge.order_only && self.rebuilt[edge.node].load(Acquire));
        let dirty = self.initial_stale[idx]
            || rebuilt_normal
            || (node
                .deps
                .iter()
                .any(|edge| edge.order_only && self.rebuilt[edge.node].load(Acquire))
                && self.is_stale(idx));
        if !dirty {
            return Some(false);
        }
        if !self.est[idx] {
            self.progress.add_total(1);
        }
        self.started.fetch_add(1, AcqRel);
        self.progress.on_start(idx);

        for output in &node.outputs {
            if let Some(dir) = output.parent() {
                if let Err(err) = self.ensure_dir(dir) {
                    self.progress
                        .on_fail(idx, &format!("cannot create {}: {err}\n", dir.display()));
                    return None;
                }
            }
        }
        if node.rm_outputs {
            let _ = fs::remove_file(&node.outputs[0]);
        }

        let old_deps = self
            .state
            .entry(self.outs[idx][0])
            .map_or_else(Vec::new, |entry| entry.deps.clone());
        // Taken before the command runs, so an input edited meanwhile still reads as newer next time.
        let inputs_seen = self.ins[idx]
            .iter()
            .chain(&old_deps)
            .map(|&id| self.stats.stamp(id))
            .max()
            .unwrap_or(0);

        let rsp = match response_file(node) {
            Ok(rsp) => rsp,
            Err(err) => {
                self.progress
                    .on_fail(idx, &format!("cannot write response file: {err}\n"));
                return None;
            }
        };
        let mut cmd = Command::new(&node.program);
        match &rsp {
            Some(path) => cmd.arg(format!("@{}", path.display())),
            None => cmd.args(node.args().iter()),
        };
        let _link_guard = (node.kind == NodeKind::Link && is_lld_link(&node.program)).then(|| {
            let concurrent = self.active_links.fetch_add(1, AcqRel) + 1;
            let guard = ActiveGuard(&self.active_links);
            let has_threads = match &node.args {
                crate::dag::Args::Fixed(args) => args.iter().any(|a| {
                    let low = a.to_ascii_lowercase();
                    low.starts_with("/threads:") || low.starts_with("-threads:")
                }),
                _ => false,
            };
            if !has_threads && (concurrent > 1 || self.candidate_links >= (self.jobs / 2).max(2)) {
                let per_link = if concurrent >= 4 || self.candidate_links >= self.jobs {
                    1
                } else {
                    (self.jobs / concurrent.max(2)).clamp(1, 2)
                };
                cmd.arg(format!("/threads:{per_link}"));
            }
            guard
        });
        cmd.current_dir(&node.cwd);
        if let Some(env) = &node.env {
            cmd.envs(env.vars.iter().cloned());
        }
        let output = match cmd.output() {
            Ok(output) => output,
            Err(err) => {
                self.progress.on_fail(
                    idx,
                    &format!("cannot run {}: {err}\n", node.program.display()),
                );
                return None;
            }
        };
        let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(path) = rsp {
            let _ = fs::remove_file(path);
        }

        let deps: Vec<PathBuf> = match &node.dep_style {
            DepStyle::None => Vec::new(),
            DepStyle::Gcc(depfile) => {
                let deps = fs::read_to_string(depfile)
                    .map(|text| parse_depfile(&text))
                    .unwrap_or_default();
                let _ = fs::remove_file(depfile);
                deps
            }
            DepStyle::Msvc => {
                let src_name = node
                    .inputs
                    .first()
                    .and_then(|input| input.file_name())
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let sys_includes = node
                    .env
                    .as_ref()
                    .map_or(&[][..], |env| env.sys_includes.as_slice());
                let (text, deps) = split_show_includes(&stdout, sys_includes, &src_name);
                stdout = text;
                deps
            }
        };

        if !output.status.success() {
            self.progress.on_fail(idx, &format!("{stdout}{stderr}"));
            return None;
        }
        if !stdout.trim().is_empty() || !stderr.trim().is_empty() {
            self.progress.on_output(&format!("{stdout}{stderr}"));
        }

        let mut oldest_output = u64::MAX;
        for &out in &self.outs[idx] {
            let mtime = stat(Path::new(self.stats.paths[out as usize].as_ref()));
            if mtime == 0 {
                self.progress.on_fail(
                    idx,
                    &format!("missing output {}\n", self.stats.paths[out as usize]),
                );
                return None;
            }
            self.stats.mtimes[out as usize].store(mtime, Release);
            oldest_output = oldest_output.min(mtime);
        }
        let dep_ids = self.state.intern_batch(&deps);
        // Dependencies met for the first time were not measured up front.
        let mut inputs = inputs_seen;
        for (path, id) in deps.iter().zip(&dep_ids) {
            if !old_deps.contains(id) && !self.ins[idx].contains(id) {
                inputs = inputs.max(stat(path));
            }
        }
        self.state
            .record(self.outs[idx][0], oldest_output, inputs, node.hash, dep_ids);
        if !node.cutoff {
            self.progress.on_finish_ok(idx);
            return Some(true);
        }
        match self.settle(self.outs[idx][0]) {
            Ok(changed) => {
                self.progress.on_finish_ok(idx);
                Some(changed)
            }
            Err(err) => {
                self.progress.on_fail(
                    idx,
                    &format!(
                        "cannot read {}: {err}\n",
                        self.stats.paths[self.outs[idx][0] as usize]
                    ),
                );
                None
            }
        }
    }

    /// Records the product's content hash; false when the bytes match the previous run, so dependents can skip.
    fn settle(&self, id: u32) -> std::io::Result<bool> {
        let mtime = self.stats.mtime(id);
        let hash = util::hash(&fs::read(self.stats.paths[id as usize].as_ref())?);
        let same = self
            .state
            .content(id)
            .filter(|content| content.hash == hash);
        let stamp = same.map_or(mtime, |content| content.stamp);
        self.state
            .record_content(id, Content { mtime, hash, stamp });
        self.stats.stamps[id as usize].store(stamp, Release);
        Ok(same.is_none())
    }
}

/// Link and archive steps with huge object lists exceed the Windows 32k command-line limit; pass them via `@file`.
fn response_file(node: &Node) -> std::io::Result<Option<PathBuf>> {
    const LIMIT: usize = 8000;
    let args = node.args();
    if !matches!(node.kind, NodeKind::Archive | NodeKind::Link)
        || args.iter().map(|arg| arg.len() + 1).sum::<usize>() <= LIMIT
    {
        return Ok(None);
    }
    // Forward slashes on Windows: clang's response-file parser treats backslashes as escapes, the others accept both.
    let quote = |arg: &String| {
        let arg = if cfg!(windows) {
            arg.replace('\\', "/")
        } else {
            arg.replace('\\', "\\\\")
        };
        if !cfg!(windows) || arg.contains([' ', '"']) {
            format!("\"{}\"", arg.replace('"', "\\\""))
        } else {
            arg
        }
    };
    let path = node.outputs[0].with_extension("rsp");
    fs::write(&path, args.iter().map(quote).collect::<Vec<_>>().join("\n"))?;
    Ok(Some(path))
}

/// First rule of a Makefile depfile: `target: dep dep \<newline> dep`. `-MP` phantom rules follow and are ignored.
fn parse_depfile(text: &str) -> Vec<PathBuf> {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let line = joined.lines().next().unwrap_or("");
    let bytes = line.as_bytes();
    // Skip the target; a drive colon like `C:/` is not followed by whitespace.
    let Some(colon) = (0..bytes.len()).find(|&idx| {
        bytes[idx] == b':'
            && bytes
                .get(idx + 1)
                .is_none_or(|next| next.is_ascii_whitespace())
    }) else {
        return Vec::new();
    };
    let mut deps = Vec::new();
    let mut current = String::new();
    let mut chars = line[colon + 1..].chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&' ') => {
                current.push(' ');
                chars.next();
            }
            '$' if chars.peek() == Some(&'$') => {
                current.push('$');
                chars.next();
            }
            ch if ch.is_whitespace() => {
                if !current.is_empty() {
                    deps.push(PathBuf::from(std::mem::take(&mut current)));
                }
            }
            ch => current.push(ch),
        }
    }
    if !current.is_empty() {
        deps.push(PathBuf::from(current));
    }
    deps
}

/// Removes `/showIncludes` noise from compiler output and returns the user-header dependencies.
fn split_show_includes(
    stdout: &str,
    sys_includes: &[String],
    src_name: &str,
) -> (String, Vec<PathBuf>) {
    const PREFIX: &str = "Note: including file:";
    let mut text = String::new();
    let mut deps = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix(PREFIX) {
            let path = rest.trim();
            let lower = path.to_lowercase();
            if !sys_includes
                .iter()
                .any(|dir| lower.starts_with(dir.as_str()))
            {
                deps.push(PathBuf::from(path));
            }
        } else if line.trim() != src_name {
            text.push_str(line);
            text.push('\n');
        }
    }
    (text, deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dag::{Args, Edge};

    fn dummy_node(kind: NodeKind, deps: &[usize]) -> Node {
        Node {
            kind,
            pkg: 0,
            desc: String::new(),
            program: PathBuf::new(),
            args: Args::Fixed(Vec::new()),
            cwd: PathBuf::new(),
            env: None,
            inputs: Vec::new(),
            outputs: vec![PathBuf::from("out")],
            deps: deps
                .iter()
                .map(|&node| Edge {
                    node,
                    order_only: false,
                })
                .collect(),
            dep_style: DepStyle::None,
            rm_outputs: false,
            cutoff: false,
            unity: None,
            hash: 0,
        }
    }

    #[test]
    fn critical_path_priority_favors_deep_upstream_chains_over_leaves() {
        // Chain: 0 (Generate) -> 1 (Compile) -> 2 (Archive) -> 3 (Link)
        // Independent short branch: 4 (Compile) -> 5 (Link)
        let nodes = vec![
            dummy_node(NodeKind::Generate, &[]),
            dummy_node(NodeKind::Compile, &[0]),
            dummy_node(NodeKind::Archive, &[1]),
            dummy_node(NodeKind::Link, &[2]),
            dummy_node(NodeKind::Compile, &[]),
            dummy_node(NodeKind::Link, &[4]),
        ];
        let graph = Graph {
            pkgs: Vec::new(),
            nodes,
            headers: Vec::new(),
            dependents: vec![vec![1], vec![2], vec![3], vec![], vec![5], vec![]],
            root_dir: PathBuf::new(),
            targets: Vec::new(),
        };
        let candidate = vec![true; 6];
        let p = compute_priorities(&graph, &candidate);
        assert!(p[0] > p[1] && p[1] > p[2] && p[2] > p[3]);
        assert!(p[0] > p[4]);
        assert!(p[1] > p[4]);
    }
}
