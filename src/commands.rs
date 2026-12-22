use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::compdb;
use crate::config::Kind;
use crate::dag::{self, Graph, Target};
use crate::executor;
use crate::plan_cache::{self, Plan};
use crate::progress;
use crate::scanner;
use crate::state::State;
use crate::testrun::{self, Test};
use crate::toolchain::{Arch, Toolchain};
use crate::track;
use crate::unity::UnityState;
use crate::util;
use crate::workspace::{self, Member, Project};
use crate::Result;

pub struct BuildOpts {
    pub release: bool,
    pub arch: Arch,
    pub jobs: Option<usize>,
    pub verbose: bool,
    pub no_unity: bool,
    pub debug: executor::Debug,
}

pub struct Built {
    pub ok: bool,
    pub targets: Vec<Target>,
}

fn profile(release: bool) -> &'static str {
    if release {
        "release"
    } else {
        "debug"
    }
}

pub fn out_dir(root_dir: &Path, arch: Arch, release: bool) -> PathBuf {
    root_dir
        .join("build")
        .join(format!("{}-{}", arch.name(), profile(release)))
}

fn compdb_stamp(root_dir: &Path) -> PathBuf {
    root_dir.join("build").join(".nomake_compdb")
}

/// Serializes concurrent builds/cleans sharing `<root_dir>/build` so `.nomake_state` and shared libs never race.
fn lock_build(root_dir: &Path) -> Result<File> {
    let build_dir = root_dir.join("build");
    fs::create_dir_all(&build_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(build_dir.join(".lock"))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            eprintln!("nomake: waiting for build lock");
            file.lock()?;
        }
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }
    Ok(file)
}

fn plan_ws(
    project: &Project,
    ws: &scanner::Workspace,
    arch: Arch,
    release: bool,
    unity: &UnityState,
    no_unity: bool,
) -> Result<(Toolchain, Graph)> {
    let build_root = project.root_dir.join("build");
    let tc_cfg = project.effective_toolchain(&ws.root().toolchain);
    let tc = Toolchain::detect(&tc_cfg, arch, &build_root)?;
    let host = if arch != Arch::host() {
        let tools = dag::tool_roots(ws);
        if tools.is_empty() {
            None
        } else {
            let host_ws = scanner::load_host_tools(&project.root_dir, &tools)?;
            let host_tc = Toolchain::detect_host(&project.toolchain, &build_root)?;
            Some((host_ws, host_tc))
        }
    } else {
        None
    };
    let graph = dag::build_with_host(
        ws,
        &tc,
        host.as_ref().map(|(ws, tc)| (ws, tc)),
        release,
        &project.root_dir,
        &out_dir(&project.root_dir, arch, release),
        unity,
        no_unity,
    )?;
    Ok((tc, graph))
}

fn load_compdb_ws_and_tc(
    project: &Project,
    all_roots: &[PathBuf],
    arch: Arch,
) -> Result<(scanner::Workspace, Toolchain)> {
    let build_root = project.root_dir.join("build");
    let (mut ws, mut tc) = if project.is_workspace {
        let (ws_res, tc_res) = rayon::join(
            || {
                scanner::load_project(
                    &project.root_dir,
                    all_roots,
                    all_roots,
                    project.has_root_package,
                    None,
                    arch.os(),
                )
            },
            || Toolchain::detect(&project.toolchain, arch, &build_root),
        );
        (ws_res?, tc_res?)
    } else {
        let ws = scanner::load_project(
            &project.root_dir,
            all_roots,
            all_roots,
            project.has_root_package,
            None,
            arch.os(),
        )?;
        let tc_cfg = project.effective_toolchain(&ws.root().toolchain);
        let tc = Toolchain::detect(&tc_cfg, arch, &build_root)?;
        (ws, tc)
    };
    if project.is_workspace {
        let eff_tc = project.effective_toolchain(&ws.root().toolchain);
        if eff_tc.cxx != project.toolchain.cxx || eff_tc.ar != project.toolchain.ar {
            tc = Toolchain::detect(&eff_tc, arch, &build_root)?;
        }
    }
    ws.apply_workspace_unity(project.unity.as_ref(), all_roots);
    Ok((ws, tc))
}

fn plan_ws_for_compdb(
    project: &Project,
    ws: &scanner::Workspace,
    tc: &Toolchain,
    arch: Arch,
    release: bool,
    unity: &UnityState,
    no_unity: bool,
) -> Result<Graph> {
    let build_root = project.root_dir.join("build");
    let host = if arch != Arch::host() {
        let tools = dag::tool_roots(ws);
        if tools.is_empty() {
            None
        } else {
            let host_ws = scanner::load_host_tools(&project.root_dir, &tools)?;
            let host_tc = Toolchain::detect_host(&project.toolchain, &build_root)?;
            Some((host_ws, host_tc))
        }
    } else {
        None
    };
    dag::build_for_compdb(
        ws,
        tc,
        host.as_ref().map(|(ws, tc)| (ws, tc)),
        release,
        &project.root_dir,
        &out_dir(&project.root_dir, arch, release),
        unity,
        no_unity,
    )
}

fn refresh_compdb_if_present(
    project: &Project,
    all_roots: &[PathBuf],
    full_graph: Option<&Graph>,
    arch: Arch,
    release: bool,
    unity: &UnityState,
    no_unity: bool,
) -> Result<Option<u64>> {
    if !project.root_dir.join("compile_commands.json").is_file() {
        return Ok(None);
    }
    let stamp = compdb_stamp(&project.root_dir);
    if let Some(graph) = full_graph {
        compdb::refresh(graph, &stamp)?;
        return Ok(Some(compdb::fingerprint(graph)));
    }
    if all_roots.is_empty() {
        return Ok(None);
    }
    let (full_ws, tc) = load_compdb_ws_and_tc(project, all_roots, arch)?;
    let graph = plan_ws_for_compdb(project, &full_ws, &tc, arch, release, unity, no_unity)?;
    compdb::refresh(&graph, &stamp)?;
    let fp = compdb::fingerprint(&graph);
    std::thread::spawn(move || drop((full_ws, graph)));
    Ok(Some(fp))
}

fn open_state(dir: &Path) -> Result<State> {
    fs::create_dir_all(dir)?;
    State::open(&dir.join(".nomake_state"))
}

fn hash_common_inputs(
    bytes: &mut Vec<u8>,
    root_dir: &Path,
    arch: Arch,
    release: bool,
    no_unity: bool,
    unity: &UnityState,
) {
    let mut put = |text: &OsStr| {
        bytes.extend(text.as_encoded_bytes());
        bytes.push(0);
    };
    let exe = std::env::current_exe().and_then(|exe| fs::metadata(exe)?.modified());
    put(OsStr::new(&format!("{}{exe:?}", env!("CARGO_PKG_VERSION"))));
    put(OsStr::new(arch.name()));
    put(OsStr::new(&format!(
        "{release}{no_unity}{}",
        unity.set_fingerprint()
    )));
    put(root_dir.as_os_str());
    let mut vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    vars.sort();
    for (name, value) in &vars {
        put(name);
        put(value);
    }
}

fn hash_common_plan_inputs(
    bytes: &mut Vec<u8>,
    root_dir: &Path,
    opts: &BuildOpts,
    unity: &UnityState,
) {
    hash_common_inputs(
        bytes,
        root_dir,
        opts.arch,
        opts.release,
        opts.no_unity,
        unity,
    );
}

fn compdb_cache_key(root_dir: &Path, arch: Arch, release: bool, unity: &UnityState) -> u64 {
    let mut bytes = Vec::new();
    hash_common_inputs(&mut bytes, root_dir, arch, release, false, unity);
    util::hash(&bytes)
}

pub fn try_fast_compdb(cwd: &Path, arch: Arch, release: bool) -> Result<Option<usize>> {
    let Some(root_dir) = workspace::find_root_dir(cwd)? else {
        return Ok(None);
    };
    if !root_dir.join("compile_commands.json").is_file() {
        return Ok(None);
    }
    let dir = out_dir(&root_dir, arch, release);
    let unity = UnityState::load(&dir);
    let key = compdb_cache_key(&root_dir, arch, release, &unity);
    Ok(compdb::load_cached(&dir, key, &compdb_stamp(&root_dir)))
}

/// Everything a plan depends on besides the files `track` watches.
fn plan_key(
    project: &Project,
    all_roots: &[PathBuf],
    active_roots: &[PathBuf],
    opts: &BuildOpts,
    unity: &UnityState,
) -> u64 {
    let mut bytes = Vec::new();
    hash_common_plan_inputs(&mut bytes, &project.root_dir, opts, unity);
    let mut put = |text: &OsStr| {
        bytes.extend(text.as_encoded_bytes());
        bytes.push(0);
    };
    put(OsStr::new(&format!("{}", project.has_root_package)));
    for dir in all_roots {
        put(dir.as_os_str());
    }
    put(OsStr::new("active"));
    for dir in active_roots {
        put(dir.as_os_str());
    }
    util::hash(&bytes)
}

fn fast_plan_key(
    root_dir: &Path,
    cwd: &Path,
    selectors: &[String],
    workspace_flag: bool,
    opts: &BuildOpts,
    unity: &UnityState,
) -> u64 {
    let mut bytes = Vec::new();
    hash_common_plan_inputs(&mut bytes, root_dir, opts, unity);
    let mut put = |text: &OsStr| {
        bytes.extend(text.as_encoded_bytes());
        bytes.push(0);
    };
    put(cwd.as_os_str());
    put(OsStr::new(&format!("{workspace_flag}")));
    for sel in selectors {
        put(OsStr::new(sel));
    }
    let h = util::hash(&bytes);
    if h == 0 {
        1
    } else {
        h
    }
}

enum RunOutcome {
    Done(Built),
    Ejected(Vec<executor::UnityEdit>, State),
}

fn apply_unity_edits(
    dir: &Path,
    unity: &mut UnityState,
    edits: &[executor::UnityEdit],
    save_if_order_changed: bool,
) -> bool {
    let mut set_changed = false;
    let mut order_changed = false;
    for edit in edits {
        let (sc, oc) = unity.record_edited(&edit.pkg, &edit.files, edit.max_standalone);
        set_changed |= sc;
        order_changed |= oc;
    }
    if set_changed || (save_if_order_changed && order_changed) {
        unity.save(dir);
    }
    set_changed
}

fn build_plan(
    project: &Project,
    ws: &scanner::Workspace,
    active_is_full: bool,
    opts: &BuildOpts,
    unity: &UnityState,
) -> Result<Plan> {
    let (tc, graph) = plan_ws(project, ws, opts.arch, opts.release, unity, opts.no_unity)?;
    let compdb = refresh_compdb_if_present(
        project,
        &project.member_dirs(),
        active_is_full.then_some(&graph),
        opts.arch,
        opts.release,
        unity,
        opts.no_unity,
    )?;

    let root = ws.root();
    let title = if ws.roots.len() > 1 {
        format!(
            "workspace {} ({} packages)",
            project
                .root_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            ws.roots.len()
        )
    } else {
        format!("{} v{}", root.name, root.version)
    };
    Ok(Plan {
        title,
        compiler: tc.cxx.file_name().unwrap().to_string_lossy().into_owned(),
        graph,
        compdb,
    })
}

fn execute_ws(
    project: &Project,
    ws: scanner::Workspace,
    active_is_full: bool,
    opts: &BuildOpts,
    start: Instant,
    state: State,
    key: Option<u64>,
    fast_inputs: Option<(&Path, &[String], bool)>,
    mut unity: UnityState,
) -> Result<Built> {
    let dir = out_dir(&project.root_dir, opts.arch, opts.release);
    let plan = build_plan(project, &ws, active_is_full, opts, &unity)?;
    let tracked_deps = key.map(|_| track::finish());
    let fast_key = fast_inputs
        .map(|(cwd, sels, ws_flag)| fast_plan_key(&project.root_dir, cwd, sels, ws_flag, opts, &unity));
    if let (Some(key), Some(deps)) = (key, &tracked_deps) {
        plan_cache::save(&dir, key, fast_key, deps, &plan);
    }
    match run_plan(plan, state, opts, start, &dir, &mut unity, true)? {
        RunOutcome::Done(built) => {
            std::thread::spawn(move || drop(ws));
            Ok(built)
        }
        RunOutcome::Ejected(edits, state) => {
            apply_unity_edits(&dir, &mut unity, &edits, true);
            let plan = build_plan(project, &ws, active_is_full, opts, &unity)?;
            if let Some(deps) = &tracked_deps {
                let all_roots = project.member_dirs();
                let active_roots: Vec<PathBuf> = ws
                    .roots
                    .iter()
                    .map(|&idx| ws.pkgs[idx].root.clone())
                    .collect();
                let new_key = plan_key(project, &all_roots, &active_roots, opts, &unity);
                let new_fast_key = fast_inputs.map(|(cwd, sels, ws_flag)| {
                    fast_plan_key(&project.root_dir, cwd, sels, ws_flag, opts, &unity)
                });
                plan_cache::save(&dir, new_key, new_fast_key, deps, &plan);
            }
            std::thread::spawn(move || drop(ws));
            match run_plan(plan, state, opts, start, &dir, &mut unity, false)? {
                RunOutcome::Done(built) => Ok(built),
                RunOutcome::Ejected(_, state) => {
                    drop(state);
                    bail!("internal error: unity ejection looped")
                }
            }
        }
    }
}

fn run_plan(
    plan: Plan,
    state: State,
    opts: &BuildOpts,
    start: Instant,
    dir: &Path,
    unity: &mut UnityState,
    allow_eject: bool,
) -> Result<RunOutcome> {
    let jobs = opts
        .jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |count| count.get()));
    let summary = executor::run(
        &plan.graph,
        &state,
        jobs,
        opts.verbose,
        opts.debug,
        allow_eject,
    )?;
    if !summary.ejected.is_empty() {
        let count: usize = summary.ejected.iter().map(|e| e.files.len()).sum();
        if opts.verbose || opts.debug.explain {
            println!("nomake: unity: ejecting {count} edited file(s) from bulk build");
        }
        return Ok(RunOutcome::Ejected(summary.ejected, state));
    }
    let mode = progress::Mode::detect(opts.verbose);
    if !summary.touched_standalone.is_empty() {
        apply_unity_edits(dir, unity, &summary.touched_standalone, true);
    }
    if !summary.ok {
        progress::print_failed(mode);
    } else {
        progress::print_finished(
            mode,
            profile(opts.release),
            opts.arch.name(),
            &plan.compiler,
            summary.ran,
            start.elapsed(),
        );
    }
    let targets = plan.graph.targets.clone();
    // Flush and close `.nomake_state` before the caller's build lock drops.
    drop(state);
    std::thread::spawn(move || drop(plan));
    Ok(RunOutcome::Done(Built {
        ok: summary.ok,
        targets,
    }))
}

pub fn try_fast_build(
    cwd: &Path,
    selectors: &[String],
    workspace_flag: bool,
    opts: &BuildOpts,
) -> Result<Option<Built>> {
    let start = Instant::now();
    let Some(root_dir) = workspace::find_root_dir(cwd)? else {
        return Ok(None);
    };
    let dir = out_dir(&root_dir, opts.arch, opts.release);
    if !plan_cache::has_plan(&dir) {
        return Ok(None);
    }
    let _lock = lock_build(&root_dir)?;
    let mut unity = UnityState::load(&dir);
    let fk = fast_plan_key(&root_dir, cwd, selectors, workspace_flag, opts, &unity);
    let (saved, state) = rayon::join(|| plan_cache::load_fast(&dir, fk), || open_state(&dir));
    let state = state?;
    let Some(plan) = saved else {
        return Ok(None);
    };
    let compdb = root_dir.join("compile_commands.json");
    let stamp = compdb_stamp(&root_dir);
    if compdb.is_file()
        && !plan
            .compdb
            .is_some_and(|fp| compdb::stamp_matches(&stamp, fp))
    {
        return Ok(None);
    }
    match run_plan(plan, state, opts, start, &dir, &mut unity, true)? {
        RunOutcome::Done(built) => Ok(Some(built)),
        RunOutcome::Ejected(edits, returned_state) => {
            apply_unity_edits(&dir, &mut unity, &edits, true);
            drop(returned_state);
            Ok(None)
        }
    }
}

pub fn build_roots(project: &Project, active_roots: &[PathBuf], opts: &BuildOpts) -> Result<Built> {
    build_roots_with_fast_inputs(project, active_roots, opts, None)
}

fn build_roots_with_fast_inputs(
    project: &Project,
    active_roots: &[PathBuf],
    opts: &BuildOpts,
    fast_inputs: Option<(&Path, &[String], bool)>,
) -> Result<Built> {
    let start = Instant::now();
    let _lock = lock_build(&project.root_dir)?;
    let all_roots = project.member_dirs();
    let active_is_full = active_roots == all_roots.as_slice();
    let dir = out_dir(&project.root_dir, opts.arch, opts.release);
    let mut unity = UnityState::load(&dir);
    let key = plan_key(project, &all_roots, active_roots, opts, &unity);
    let (saved, state) = rayon::join(|| plan_cache::load(&dir, key), || open_state(&dir));
    let mut state = state?;
    if let Some(plan) = saved {
        let compdb = project.root_dir.join("compile_commands.json");
        let stamp = compdb_stamp(&project.root_dir);
        let current = !compdb.is_file()
            || plan
                .compdb
                .is_some_and(|fp| compdb::stamp_matches(&stamp, fp));
        if current || active_is_full {
            if !current && active_is_full {
                compdb::refresh(&plan.graph, &stamp)?;
            }
            match run_plan(plan, state, opts, start, &dir, &mut unity, true)? {
                RunOutcome::Done(built) => return Ok(built),
                RunOutcome::Ejected(edits, returned_state) => {
                    apply_unity_edits(&dir, &mut unity, &edits, true);
                    state = returned_state;
                }
            }
        }
    }
    let new_key = plan_key(project, &all_roots, active_roots, opts, &unity);
    let mut ws = scanner::load_project(
        &project.root_dir,
        &all_roots,
        active_roots,
        project.has_root_package,
        None,
        opts.arch.os(),
    )?;
    ws.apply_workspace_unity(project.unity.as_ref(), &all_roots);
    execute_ws(
        project,
        ws,
        active_is_full,
        opts,
        start,
        state,
        Some(new_key),
        fast_inputs,
        unity,
    )
}

pub fn build(
    project: &Project,
    cwd: &Path,
    selectors: &[String],
    workspace_flag: bool,
    opts: &BuildOpts,
) -> Result<Built> {
    if !selectors.is_empty() {
        match project.select(cwd, selectors) {
            Ok(members) => {
                let roots: Vec<PathBuf> = members.into_iter().map(|m| m.dir.clone()).collect();
                return build_roots_with_fast_inputs(
                    project,
                    &roots,
                    opts,
                    Some((cwd, selectors, workspace_flag)),
                );
            }
            Err(err) if err.to_string().starts_with("ambiguous package selector") => {
                return Err(err);
            }
            Err(member_err) => {
                // Allow targeting a non-member dependency (e.g. VS right-click -> Build on a `deps/` project).
                let start = Instant::now();
                let _lock = lock_build(&project.root_dir)?;
                let state = open_state(&out_dir(&project.root_dir, opts.arch, opts.release))?;
                let all_roots = project.member_dirs();
                let mut ws = scanner::load_project(
                    &project.root_dir,
                    &all_roots,
                    &all_roots,
                    project.has_root_package,
                    None,
                    opts.arch.os(),
                )?;
                ws.apply_workspace_unity(project.unity.as_ref(), &all_roots);
                let items: Vec<(&str, &Path)> = ws
                    .pkgs
                    .iter()
                    .map(|pkg| (pkg.name.as_str(), pkg.root.as_path()))
                    .collect();
                let indices = match workspace::select_items(
                    &items,
                    &project.root_dir,
                    project.is_workspace,
                    cwd,
                    selectors,
                ) {
                    Ok(indices) => indices,
                    Err(dep_err)
                        if dep_err
                            .to_string()
                            .starts_with("ambiguous package selector") =>
                    {
                        return Err(dep_err);
                    }
                    Err(_) => return Err(member_err),
                };
                let chosen: Vec<PathBuf> = indices
                    .into_iter()
                    .map(|idx| ws.pkgs[idx].root.clone())
                    .collect();
                ws.retain_roots(&chosen);
                let dir = out_dir(&project.root_dir, opts.arch, opts.release);
                let unity = UnityState::load(&dir);
                return execute_ws(project, ws, false, opts, start, state, None, None, unity);
            }
        }
    }

    let active_roots: Vec<PathBuf> = if !project.is_workspace {
        vec![project.members[0].dir.clone()]
    } else if !workspace_flag {
        if let Some(idx) = project.default_member {
            vec![project.members[idx].dir.clone()]
        } else {
            project
                .members
                .iter()
                .filter(|m| m.kind != Kind::Test)
                .map(|m| m.dir.clone())
                .collect()
        }
    } else {
        project
            .members
            .iter()
            .filter(|m| m.kind != Kind::Test)
            .map(|m| m.dir.clone())
            .collect()
    };

    if active_roots.is_empty() {
        let _lock = lock_build(&project.root_dir)?;
        let all_roots = project.member_dirs();
        scanner::load_project(
            &project.root_dir,
            &all_roots,
            &[],
            project.has_root_package,
            None,
            opts.arch.os(),
        )?;
        let dir = out_dir(&project.root_dir, opts.arch, opts.release);
        let unity = UnityState::load(&dir);
        refresh_compdb_if_present(
            project,
            &all_roots,
            None,
            opts.arch,
            opts.release,
            &unity,
            opts.no_unity,
        )?;
        println!("nomake: nothing to build, all packages are tests (use 'nomake test')");
        return Ok(Built {
            ok: true,
            targets: Vec::new(),
        });
    }
    build_roots_with_fast_inputs(
        project,
        &active_roots,
        opts,
        Some((cwd, selectors, workspace_flag)),
    )
}

pub fn test(
    project: &Project,
    cwd: &Path,
    selectors: &[String],
    workspace_flag: bool,
    opts: &BuildOpts,
    extra: &[String],
) -> Result<i32> {
    let mut tests = Vec::new();
    if !selectors.is_empty() {
        for member in project.select(cwd, selectors)? {
            let Some(config) = &member.test else {
                bail!(
                    "package '{}' is not a test (set type = \"test\")",
                    member.name
                );
            };
            tests.push(Test {
                name: member.name.clone(),
                dir: member.dir.clone(),
                config: config.clone(),
            });
        }
        return testrun::run(project, opts, &tests, extra);
    }

    if !workspace_flag {
        if let Some(idx) = project.default_member {
            let member = &project.members[idx];
            if let Some(config) = &member.test {
                tests.push(Test {
                    name: member.name.clone(),
                    dir: member.dir.clone(),
                    config: config.clone(),
                });
                return testrun::run(project, opts, &tests, extra);
            }
            if !project.is_workspace {
                bail!(
                    "package '{}' is not a test (set type = \"test\")",
                    member.name
                );
            }
            // Inside a non-test workspace member without selectors: run all workspace tests.
        }
    }
    for member in &project.members {
        if let Some(config) = &member.test {
            tests.push(Test {
                name: member.name.clone(),
                dir: member.dir.clone(),
                config: config.clone(),
            });
        }
    }
    testrun::run(project, opts, &tests, extra)
}

pub fn run(
    project: &Project,
    cwd: &Path,
    selectors: &[String],
    workspace_flag: bool,
    opts: &BuildOpts,
    args: &[String],
) -> Result<i32> {
    if selectors.len() > 1 {
        bail!("'nomake run' takes one package (program arguments go after '--')");
    }
    let member: &Member = if !selectors.is_empty() {
        let chosen = project.select(cwd, selectors)?;
        let member = chosen[0];
        if !member.kind.is_program() {
            bail!(
                "package '{}' is a {} library, not an executable",
                member.name,
                member.kind.name()
            );
        }
        member
    } else if !workspace_flag && project.default_member.is_some() {
        let member = &project.members[project.default_member.unwrap()];
        if !member.kind.is_program() {
            if project.is_workspace {
                bail!(
                    "package '{}' is a {} library, not an executable (use -p <name> or -w)",
                    member.name,
                    member.kind.name()
                );
            }
            bail!(
                "package '{}' is a {} library, not an executable",
                member.name,
                member.kind.name()
            );
        }
        member
    } else if let Some(idx) = project.primary {
        &project.members[idx]
    } else {
        let exes: Vec<&Member> = project
            .members
            .iter()
            .filter(|m| m.kind == Kind::Executable)
            .collect();
        match exes.as_slice() {
            [only] => only,
            [] => {
                if !project.is_workspace {
                    let only = &project.members[0];
                    bail!(
                        "package '{}' is a {} library, not an executable",
                        only.name,
                        only.kind.name()
                    );
                }
                bail!("no executable package in workspace");
            }
            [first, ..] => {
                let names: Vec<&str> = exes.iter().map(|m| m.name.as_str()).collect();
                bail!(
                    "multiple executables ({}), name one or set primary = \"{}\" under [workspace]",
                    names.join(", "),
                    first.name
                );
            }
        }
    };

    let built = build_roots(project, std::slice::from_ref(&member.dir), opts)?;
    if !built.ok {
        return Ok(1);
    }
    let Some(launch) = &built.targets[0].launch else {
        bail!("package '{}' is not an executable", member.name);
    };
    let mut command = launch.command()?;
    command.args(args).current_dir(&member.dir);
    let status = command.status()?;
    Ok(status.code().unwrap_or(1))
}

fn clean_pkg_in_dir(cfg_dir: &Path, name: &str, output_subdir: Option<&str>) -> Result<()> {
    for sub in ["obj", "gen", "unity"] {
        let dir = cfg_dir.join(sub).join(name);
        if dir.is_dir() {
            fs::remove_dir_all(&dir)?;
        }
    }
    let mut unity = UnityState::load(cfg_dir);
    if unity.clear_pkg(name) {
        unity.save(cfg_dir);
    }
    let candidates = [
        name.to_string(),
        format!("{name}.exe"),
        format!("{name}.pdb"),
        format!("{name}.ilk"),
        format!("{name}.exp"),
        format!("{name}.lib"),
        format!("{name}.dll"),
        format!("lib{name}.a"),
        format!("lib{name}.so"),
        format!("lib{name}.dylib"),
        format!("{name}.html"),
        format!("{name}.js"),
        format!("{name}.wasm"),
        format!("{name}.data"),
        format!("{name}.wasm.map"),
    ];
    let artifact_dir = dag::pkg_out_dir(cfg_dir, output_subdir);
    let mut dirs = vec![artifact_dir];
    if dirs[0] != cfg_dir {
        dirs.push(cfg_dir.to_path_buf());
    }
    for file in &candidates {
        for dir in &dirs {
            let path = dir.join(file);
            if path.is_file() {
                fs::remove_file(&path)?;
            }
        }
    }
    let host_dir = cfg_dir.join("host");
    if host_dir.is_dir() {
        clean_pkg_in_dir(&host_dir, name, output_subdir)?;
    }
    Ok(())
}

/// Removes one configuration's build directory, specific packages' outputs, or everything under build/ except `vs`.
pub fn clean(
    project: &Project,
    cwd: &Path,
    selectors: &[String],
    config: Option<(Arch, bool)>,
) -> Result<()> {
    let build_dir = project.root_dir.join("build");
    if !selectors.is_empty() {
        let target_os = config.map_or(crate::config::Os::host(), |(arch, _)| arch.os());
        let targets: Vec<(String, Option<String>)> = match project.select(cwd, selectors) {
            Ok(members) => members
                .into_iter()
                .map(|m| (m.name.clone(), m.output_subdir.clone()))
                .collect(),
            Err(err) if err.to_string().starts_with("ambiguous package selector") => {
                return Err(err);
            }
            Err(member_err) => {
                let all_roots = project.member_dirs();
                let ws = scanner::load_project(
                    &project.root_dir,
                    &all_roots,
                    &all_roots,
                    project.has_root_package,
                    None,
                    target_os,
                )?;
                let items: Vec<(&str, &Path)> = ws
                    .pkgs
                    .iter()
                    .map(|pkg| (pkg.name.as_str(), pkg.root.as_path()))
                    .collect();
                match workspace::select_items(
                    &items,
                    &project.root_dir,
                    project.is_workspace,
                    cwd,
                    selectors,
                ) {
                    Ok(indices) => indices
                        .into_iter()
                        .map(|idx| (ws.pkgs[idx].name.clone(), ws.pkgs[idx].output_subdir.clone()))
                        .collect(),
                    Err(dep_err)
                        if dep_err
                            .to_string()
                            .starts_with("ambiguous package selector") =>
                    {
                        return Err(dep_err);
                    }
                    Err(_) => return Err(member_err),
                }
            }
        };
        if build_dir.is_dir() {
            let _lock = lock_build(&project.root_dir)?;
            let cfg_dirs: Vec<PathBuf> = match config {
                Some((arch, release)) => vec![out_dir(&project.root_dir, arch, release)],
                None => fs::read_dir(&build_dir)?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_dir() && p.file_name().is_none_or(|n| n != "vs"))
                    .collect(),
            };
            for cfg_dir in cfg_dirs {
                if cfg_dir.is_dir() {
                    for (name, output_subdir) in &targets {
                        clean_pkg_in_dir(&cfg_dir, name, output_subdir.as_deref())?;
                    }
                }
            }
        }
        let names: Vec<&str> = targets.iter().map(|(name, _)| name.as_str()).collect();
        println!("nomake: cleaned {}", names.join(", "));
        return Ok(());
    }

    if !build_dir.is_dir() {
        let target = match config {
            Some((arch, release)) => out_dir(&project.root_dir, arch, release),
            None => build_dir,
        };
        println!("nomake: removed {}", target.display());
        return Ok(());
    }
    let _lock = lock_build(&project.root_dir)?;
    if let Some((arch, release)) = config {
        let dir = out_dir(&project.root_dir, arch, release);
        if dir.is_dir() {
            fs::remove_dir_all(&dir)?;
        }
        println!("nomake: removed {}", dir.display());
        return Ok(());
    }
    for entry in fs::read_dir(&build_dir)? {
        let path = entry?.path();
        // Keep the open VS solution and the active `.lock` file handle.
        if path
            .file_name()
            .is_some_and(|name| name == "vs" || name == ".lock")
        {
            continue;
        }
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    println!("nomake: removed {}", build_dir.display());
    Ok(())
}

pub fn compdb(project: &Project, arch: Arch, release: bool) -> Result<()> {
    let all_roots = project.member_dirs();
    if all_roots.is_empty() {
        bail!("no packages in workspace");
    }
    let (ws, tc) = load_compdb_ws_and_tc(project, &all_roots, arch)?;
    let dir = out_dir(&project.root_dir, arch, release);
    let unity = UnityState::load(&dir);
    let graph = plan_ws_for_compdb(project, &ws, &tc, arch, release, &unity, false)?;
    let (count, fp) = compdb::generate_tracked(&graph, &compdb_stamp(&project.root_dir))?;
    let deps = track::finish();
    compdb::save_cache(
        &dir,
        compdb_cache_key(&project.root_dir, arch, release, &unity),
        fp,
        count,
        &deps,
    );
    println!("nomake: wrote compile_commands.json ({count} entries)");
    std::thread::spawn(move || drop((ws, graph)));
    Ok(())
}

pub fn new(name: &str, kind: Kind) -> Result<()> {
    let dir = Path::new(name);
    if dir.exists() {
        bail!("{name} already exists");
    }
    let target_dir = crate::util::absolute(dir);
    let pkg_name = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name);
    fs::create_dir_all(dir.join("src"))?;
    let kind_str = kind.name();
    let public_inc = if kind.is_program() {
        "[]"
    } else {
        "[\"include\"]"
    };
    fs::write(
        dir.join("nomake.toml"),
        format!(
            "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\ntype = \"{kind_str}\"\ncxx_standard = \"20\"\n\n\
             [sources]\ndirs = [\"src\"]\n\n\
             [include]\npublic = {public_inc}\nprivate = [\"src\"]\n"
        ),
    )?;
    if kind.is_program() {
        fs::write(
            dir.join("src/main.cpp"),
            "#include <cstdio>\n\nint main() {\n    std::puts(\"hello from nomake\");\n}\n",
        )?;
    } else {
        fs::create_dir_all(dir.join("include"))?;
        fs::write(
            dir.join("include").join(format!("{pkg_name}.h")),
            "#pragma once\n\nint answer();\n",
        )?;
        fs::write(
            dir.join("src").join(format!("{pkg_name}.cpp")),
            format!("#include <{pkg_name}.h>\n\nint answer() {{ return 42; }}\n"),
        )?;
    }
    if let Some((ws_dir, covered)) = workspace::find_enclosing_workspace(&target_dir) {
        if !covered {
            let rel = crate::util::rel_str(&ws_dir, &target_dir);
            let ws_toml = ws_dir.join("nomake.toml");
            workspace::add_workspace_member(&ws_toml, &rel)?;
            println!(
                "nomake: created {name} (added \"{rel}\" to {})",
                ws_toml.display()
            );
            return Ok(());
        }
    } else {
        fs::write(dir.join(".gitignore"), "/build\n/compile_commands.json\n")?;
    }
    println!("nomake: created {name}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolchain::{Family, Launch};

    #[test]
    fn launch_spec_runs_native_directly_and_wasm_companion_js_under_node() {
        let native_tc = Toolchain::for_tests(Family::Clang);
        let native = native_tc
            .launch(Kind::Executable, Path::new("app.exe"), &[])
            .unwrap()
            .command()
            .unwrap();
        assert_eq!(native.get_program(), "app.exe");

        let wasm_tc = Toolchain::for_tests(Family::Emscripten);
        let html = Path::new("build/app.html");
        let regular = wasm_tc
            .launch(Kind::Executable, html, &[])
            .unwrap()
            .command()
            .unwrap();
        assert_eq!(regular.get_program(), "node");
        assert_eq!(
            regular.get_args().collect::<Vec<_>>(),
            [Path::new("build/app.js").as_os_str()]
        );

        let single = wasm_tc
            .launch(Kind::Executable, html, &["-sSINGLE_FILE=1".into()])
            .unwrap();
        assert!(single
            .command()
            .err()
            .unwrap()
            .to_string()
            .contains("single-file HTML"));

        let test_js = wasm_tc
            .launch(
                Kind::Test,
                Path::new("build/suite.js"),
                &["-sSINGLE_FILE=1".into()],
            )
            .unwrap();
        assert_eq!(test_js, Launch::Node(PathBuf::from("build/suite.js")));
    }

    #[test]
    fn build_lock_serializes_contending_callers() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("nomake_flock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let events = Arc::new(Mutex::new(Vec::new()));

        let first = lock_build(&root).unwrap();
        events.lock().unwrap().push("first_acquired");

        let root2 = root.clone();
        let events2 = events.clone();
        let waiter = std::thread::spawn(move || {
            let _second = lock_build(&root2).unwrap();
            events2.lock().unwrap().push("second_acquired");
        });

        std::thread::sleep(Duration::from_millis(60));
        events.lock().unwrap().push("first_releasing");
        drop(first);
        waiter.join().unwrap();

        assert_eq!(
            *events.lock().unwrap(),
            ["first_acquired", "first_releasing", "second_acquired"]
        );
        let _ = fs::remove_dir_all(&root);
    }
}
