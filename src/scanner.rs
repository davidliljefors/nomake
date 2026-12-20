use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;

use crate::config::{
    effective_output_subdir, DepLink, Dependency, Kind, Manifest, Os, Sources, Toolchain,
};
use crate::registry;
use crate::track;
use crate::util::{self, absolute, glob, matches, rel_str};
use crate::Result;

pub struct Pkg {
    pub name: String,
    pub version: String,
    pub root: PathBuf,
    pub kind: Kind,
    pub std: String,
    pub sources: Vec<PathBuf>,
    pub include_public: Vec<PathBuf>,
    pub include_private: Vec<PathBuf>,
    pub defines: Vec<String>,
    pub public_defines: Vec<String>,
    pub flags: Vec<String>,
    pub pch: Option<PathBuf>,
    pub link_flags: Vec<String>,
    pub libs: Vec<String>,
    pub resources: Vec<PathBuf>,
    pub subsystem: Option<String>,
    pub output_subdir: Option<String>,
    pub unity: crate::config::Unity,
    pub unity_explicit: bool,
    pub generate: Vec<crate::config::Generate>,
    /// Indices into `Workspace::pkgs`; always lower than this package's own index.
    pub deps: Vec<usize>,
    /// The subset of `deps` marked `public = true`.
    pub reexports: Vec<usize>,
    /// Packages from the root project's dependencies that this package's headers and defines come from, without linking or depending on them.
    pub peers: Vec<usize>,
    /// Dependencies built before/with this package without linking them or exposing headers/defines (`link = false` or `[test] runtime_deps`).
    pub unlinked_deps: Vec<usize>,
    pub toolchain: Toolchain,
    pub test_args: Vec<String>,
}

/// Packages in dependency order. `roots` are the packages that were asked for (one, or every workspace member).
pub struct Workspace {
    pub pkgs: Vec<Pkg>,
    pub roots: Vec<usize>,
    crts: Vec<(String, crate::config::Crt)>,
}

impl Workspace {
    /// The package a single-root build is about; in a workspace, the first member.
    pub fn root(&self) -> &Pkg {
        &self.pkgs[self.roots[0]]
    }

    /// The one C runtime mode the whole build uses; packages that name one must agree.
    pub fn crt(&self) -> Result<crate::config::Crt> {
        let mut chosen: Option<(&str, crate::config::Crt)> = None;
        for (name, mode) in &self.crts {
            match chosen {
                Some((first, other)) if other != *mode => bail!(
                    "crt: '{first}' wants {}, '{name}' wants {}",
                    other.name(),
                    mode.name()
                ),
                Some(_) => {}
                None => chosen = Some((name.as_str(), *mode)),
            }
        }
        Ok(chosen.map_or_else(Default::default, |(_, mode)| mode))
    }

    /// Keeps only `root_dirs` and their transitive dependencies/peers, remapping package indices.
    pub fn retain_roots(&mut self, root_dirs: &[PathBuf]) {
        let root_indices: Vec<usize> = root_dirs
            .iter()
            .filter_map(|dir| self.pkgs.iter().position(|pkg| pkg.root == *dir))
            .collect();
        let mut keep = vec![false; self.pkgs.len()];
        let mut stack = root_indices.clone();
        while let Some(idx) = stack.pop() {
            if !keep[idx] {
                keep[idx] = true;
                for &dep in self.pkgs[idx].deps.iter().chain(&self.pkgs[idx].peers) {
                    stack.push(dep);
                }
            }
        }
        let mut remap = vec![None; self.pkgs.len()];
        let mut next = 0;
        for (old, &kept) in keep.iter().enumerate() {
            if kept {
                remap[old] = Some(next);
                next += 1;
            }
        }
        let mut new_pkgs = Vec::with_capacity(next);
        for (old, mut pkg) in self.pkgs.drain(..).enumerate() {
            if keep[old] {
                pkg.deps = pkg.deps.into_iter().map(|d| remap[d].unwrap()).collect();
                pkg.reexports = pkg
                    .reexports
                    .into_iter()
                    .map(|d| remap[d].unwrap())
                    .collect();
                pkg.peers = pkg.peers.into_iter().map(|d| remap[d].unwrap()).collect();
                pkg.unlinked_deps = pkg
                    .unlinked_deps
                    .into_iter()
                    .map(|d| remap[d].unwrap())
                    .collect();
                new_pkgs.push(pkg);
            }
        }
        self.pkgs = new_pkgs;
        self.roots = root_indices
            .into_iter()
            .map(|old| remap[old].unwrap())
            .collect();
    }

    /// Applies a `[workspace] unity` default to workspace members that did not set `[build] unity`.
    pub fn apply_workspace_unity(
        &mut self,
        unity: Option<&crate::config::UnityConfig>,
        member_dirs: &[PathBuf],
    ) {
        let Some(cfg) = unity else { return };
        let resolved = cfg.resolve();
        let member_set: util::Set<&Path> = member_dirs.iter().map(PathBuf::as_path).collect();
        for pkg in &mut self.pkgs {
            if !pkg.unity_explicit && member_set.contains(pkg.root.as_path()) {
                pkg.unity = resolved.clone();
            }
        }
    }
}

#[cfg(test)]
pub fn load(root: &Path, os: Os) -> Result<Workspace> {
    let roots = [root.to_path_buf()];
    load_project(root, &roots, &roots, true, None, os)
}

/// Resolves and locks the full workspace (`all_roots`) across every target OS so `nomake.lock` never
/// churns on partial or test builds, then fetches and loads only the closure of `active_roots`.
pub fn load_project(
    lock_dir: &Path,
    all_roots: &[PathBuf],
    active_roots: &[PathBuf],
    has_root_package: bool,
    update: Option<&[String]>,
    os: Os,
) -> Result<Workspace> {
    for root in all_roots {
        if root != lock_dir && track::is_file(&root.join("nomake.lock")) {
            eprintln!(
                "nomake: warning: ignoring {} (workspace lockfile is {})",
                root.join("nomake.lock").display(),
                lock_dir.join("nomake.lock").display()
            );
        }
    }
    let mut resolver = registry::Resolver::new(lock_dir, update)?;
    let mut ws_cache = crate::workspace::WorkspaceCache::default();
    let mut raw_texts: util::Map<PathBuf, Arc<str>> = util::Map::default();
    // Lock every member and target OS first; recipes stay unfetched unless one references a nested path manifest.
    let (manifests, links, has_target_deps) = read_manifests(
        all_roots,
        has_root_package,
        &mut resolver,
        &mut ws_cache,
        &mut raw_texts,
        os,
    )?;
    if has_target_deps {
        for other in Os::ALL.into_iter().filter(|&other| other != os) {
            read_manifests(
                all_roots,
                has_root_package,
                &mut resolver,
                &mut ws_cache,
                &mut raw_texts,
                other,
            )?;
        }
    }
    resolver.save()?;
    let reachable = reachable_dirs(active_roots, all_roots, &manifests, &links);
    resolver.fetch_dirs(&reachable)?;
    finish_workspace(manifests, &links, all_roots, active_roots, has_root_package)
}

/// Loads host-executable generator tools against the already-resolved lockfile without rewriting `nomake.lock`.
pub fn load_host_tools(lock_dir: &Path, roots: &[PathBuf]) -> Result<Workspace> {
    let mut resolver = registry::Resolver::new(lock_dir, None)?;
    let mut ws_cache = crate::workspace::WorkspaceCache::default();
    let mut raw_texts: util::Map<PathBuf, Arc<str>> = util::Map::default();
    let (manifests, links, _) = read_manifests(
        roots,
        true,
        &mut resolver,
        &mut ws_cache,
        &mut raw_texts,
        Os::host(),
    )?;
    let reachable = reachable_dirs(roots, roots, &manifests, &links);
    resolver.fetch_dirs(&reachable)?;
    finish_workspace(manifests, &links, roots, roots, true)
}

/// Re-resolves registry dependencies against the newest registry (all of them when `names` is empty) and rewrites `nomake.lock`.
pub fn update(
    lock_dir: &Path,
    all_roots: &[PathBuf],
    has_root_package: bool,
    names: &[String],
) -> Result<()> {
    load_project(
        lock_dir,
        all_roots,
        all_roots,
        has_root_package,
        Some(names),
        Os::host(),
    )
    .map(|_| ())
}

fn reachable_dirs(
    active_roots: &[PathBuf],
    all_roots: &[PathBuf],
    manifests: &HashMap<PathBuf, Manifest>,
    links: &Links,
) -> HashSet<PathBuf> {
    let mut visited = HashSet::new();
    let mut stack: Vec<PathBuf> = active_roots.to_vec();
    while let Some(dir) = stack.pop() {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let Some(manifest) = manifests.get(&dir) else {
            continue;
        };
        for key in manifest.dependencies.keys() {
            if let Some(dep_dir) = links.get(&(dir.clone(), key.clone())) {
                stack.push(dep_dir.clone());
            }
        }
        for key in &manifest.peers {
            if let Some(peer_dir) = all_roots
                .iter()
                .find_map(|root| links.get(&(root.clone(), key.clone())))
            {
                stack.push(peer_dir.clone());
            }
        }
    }
    visited
}

fn finish_workspace(
    manifests: HashMap<PathBuf, Manifest>,
    links: &Links,
    all_roots: &[PathBuf],
    active_roots: &[PathBuf],
    has_root_package: bool,
) -> Result<Workspace> {
    let root_rank: util::Map<&Path, usize> = all_roots
        .iter()
        .enumerate()
        .map(|(i, r)| (r.as_path(), i))
        .collect();
    let mut crt_entries: Vec<(usize, String, crate::config::Crt)> = manifests
        .iter()
        .filter_map(|(dir, m)| {
            let rank = root_rank.get(dir.as_path()).copied().unwrap_or(usize::MAX);
            Some((rank, m.package.name.clone(), m.build.crt?))
        })
        .collect();
    crt_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let crts = crt_entries
        .into_iter()
        .map(|(_, name, crt)| (name, crt))
        .collect();

    let mut loader = Loader {
        manifests,
        links,
        pkgs: Vec::new(),
        cfgs: Vec::new(),
        done: HashMap::new(),
        stack: Vec::new(),
        roots: all_roots.to_vec(),
        has_root_package,
    };
    let mut root_indices = Vec::new();
    for root in active_roots {
        root_indices.push(loader.load(root)?);
    }
    let Loader { mut pkgs, cfgs, .. } = loader;
    pkgs.par_iter_mut()
        .zip(cfgs)
        .for_each(|(p, c)| p.sources = collect_sources(&p.root, &c));
    Ok(Workspace {
        pkgs,
        roots: root_indices,
        crts,
    })
}

/// (package that lists the dependency, dependency key) -> the dependency's package root.
type Links = HashMap<(PathBuf, String), PathBuf>;

/// Finds a dependency's package root and the manifest describing it.
fn locate(
    dir: &Path,
    key: &str,
    dep: &Dependency,
    pins: &HashMap<String, (String, String)>,
    resolver: &mut registry::Resolver,
) -> Result<(PathBuf, PathBuf)> {
    match (&dep.path, &dep.version) {
        (Some(path), None) => {
            let root = absolute(&dir.join(path));
            let file = root.join("nomake.toml");
            Ok((root, file))
        }
        (None, Some(requirement)) => {
            let pinned = pins.get(key).map(|(_, req)| req).unwrap_or(requirement);
            let located = resolver.locate(key, pinned)?;
            Ok((located.root, located.recipe))
        }
        _ => bail!("dependency '{key}' needs exactly one of path and version"),
    }
}

fn resolve_workspace_deps(
    dir: &Path,
    manifest: &mut Manifest,
    ws_cache: &mut crate::workspace::WorkspaceCache,
) -> Result<()> {
    if !manifest.dependencies.values().any(|dep| dep.workspace) {
        return Ok(());
    }
    let manifest_path = dir.join("nomake.toml");
    let ws = ws_cache.enclosing_for(dir)?;
    for (key, dep) in &mut manifest.dependencies {
        if !dep.workspace {
            continue;
        }
        let Some(ws) = ws else {
            bail!(
                "{}: dependency '{key}' uses workspace = true, but package is not in a [workspace]",
                manifest_path.display()
            );
        };
        if let Some(member_dir) = ws.members.get(key) {
            dep.path = Some(member_dir.to_string_lossy().into_owned());
        } else if let Some(ws_dep) = ws.dependencies.get(key) {
            if let Some(path) = &ws_dep.path {
                dep.path = Some(absolute(&ws.root_dir.join(path)).to_string_lossy().into_owned());
            } else if let Some(version) = &ws_dep.version {
                dep.version = Some(version.clone());
            }
            let mut merged = ws_dep.features.clone();
            for feat in &dep.features {
                if !merged.contains(feat) {
                    merged.push(feat.clone());
                }
            }
            dep.features = merged;
            if dep.default_features.is_none() {
                dep.default_features = Some(ws_dep.default_features);
            }
            if dep.link.is_none() {
                dep.link = ws_dep.link;
            }
            if dep.unity.is_none() {
                dep.unity = ws_dep.unity.clone();
            }
            if dep.public && dep.is_unlinked() {
                bail!(
                    "{}: dependency '{key}': public = true cannot be combined with link = false",
                    manifest_path.display()
                );
            }
        } else {
            bail!(
                "{}: workspace dependency '{key}' not found in workspace members or [workspace.dependencies]",
                manifest_path.display()
            );
        }
        dep.workspace = false;
    }
    Ok(())
}

/// Reads every manifest reachable from `roots`, one dependency level at a time, each level in parallel.
/// Versions listed in a root manifest override what other packages ask for; conflicting root pins error.
fn read_manifests(
    roots: &[PathBuf],
    has_root_package: bool,
    resolver: &mut registry::Resolver,
    ws_cache: &mut crate::workspace::WorkspaceCache,
    raw_texts: &mut util::Map<PathBuf, Arc<str>>,
    os: Os,
) -> Result<(HashMap<PathBuf, Manifest>, Links, bool)> {
    let mut all = HashMap::new();
    let mut links = Links::new();
    let mut wanted: HashMap<PathBuf, Wanted> = HashMap::new();
    let mut pins: HashMap<String, (String, String)> = HashMap::new();
    let mut seen: HashSet<PathBuf> = roots.iter().cloned().collect();
    let root_set: util::Set<&Path> = roots.iter().map(PathBuf::as_path).collect();
    let mut any_target_deps = false;
    let mut level: Vec<(PathBuf, PathBuf)> = roots
        .iter()
        .map(|root| (root.clone(), root.join("nomake.toml")))
        .collect();
    while !level.is_empty() {
        resolver.fetch_for_paths(&level)?;
        let cached: Vec<Option<Arc<str>>> = level
            .iter()
            .map(|(_, file)| raw_texts.get(file).cloned())
            .collect();
        let parsed = level
            .into_par_iter()
            .zip(cached)
            .map(|((dir, file), cached_text)| -> Result<(PathBuf, PathBuf, Option<Arc<str>>, Manifest, bool)> {
                let (text, newly_read): (Arc<str>, Option<Arc<str>>) = match cached_text {
                    Some(text) => (text, None),
                    None => {
                        if !track::is_file(&file) {
                            bail!(
                                "{} not found (run `nomake init` in {})",
                                file.display(),
                                dir.display()
                            );
                        }
                        let arc: Arc<str> = Arc::from(track::read_to_string(&file)?);
                        (arc.clone(), Some(arc))
                    }
                };
                let (manifest, target_deps) =
                    Manifest::from_str_resolved_with_target_deps(&text, &file, os)?;
                Ok((dir, file, newly_read, manifest, target_deps))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut read = Vec::with_capacity(parsed.len());
        for (dir, file, newly_read, manifest, target_deps) in parsed {
            if let Some(arc) = newly_read {
                raw_texts.insert(file, arc);
            }
            any_target_deps |= target_deps;
            read.push((dir, manifest));
        }
        for (dir, manifest) in &mut read {
            resolve_workspace_deps(dir, manifest, ws_cache)?;
        }
        level = Vec::new();
        // Every root's pins must be known and mutually compatible before any dependency is located.
        for (dir, manifest) in &read {
            if root_set.contains(dir.as_path()) {
                for (key, dep) in &manifest.dependencies {
                    let Some(req) = &dep.version else { continue };
                    match pins.get(key) {
                        None => {
                            pins.insert(key.clone(), (manifest.package.name.clone(), req.clone()));
                        }
                        Some((prev_pkg, prev_req)) => {
                            if registry::version_matches(req, prev_req) {
                                pins.insert(
                                    key.clone(),
                                    (manifest.package.name.clone(), req.clone()),
                                );
                            } else if !registry::version_matches(prev_req, req) {
                                bail!(
                                    "conflicting versions for '{key}': '{prev_pkg}' wants '{prev_req}', '{}' wants '{req}'",
                                    manifest.package.name
                                );
                            }
                        }
                    }
                }
            }
        }
        for (dir, manifest) in read {
            let from_root = root_set.contains(dir.as_path());
            for (key, dep) in &manifest.dependencies {
                let (dep_dir, file) = locate(&dir, key, dep, &pins, resolver)?;
                if seen.insert(dep_dir.clone()) {
                    level.push((dep_dir.clone(), file));
                }
                links.insert((dir.clone(), key.clone()), dep_dir.clone());
                wanted
                    .entry(dep_dir)
                    .or_default()
                    .add(&manifest.package.name, dep, from_root);
            }
            all.insert(dir, manifest);
        }
    }
    // Check package name uniqueness across the full workspace and dependency graph.
    let mut dirs_sorted: Vec<PathBuf> = all.keys().cloned().collect();
    dirs_sorted.sort();
    let mut by_name: HashMap<String, PathBuf> = HashMap::new();
    for dir in &dirs_sorted {
        let name = &all[dir].package.name;
        if let Some(prev) = by_name.insert(name.clone(), dir.clone()) {
            let hint = if has_root_package {
                "in the root nomake.toml"
            } else {
                "in a workspace member's nomake.toml"
            };
            bail!(
                "duplicate package name '{name}' in {} and {} (pin one version {hint})",
                prev.display(),
                dir.display()
            );
        }
    }
    // Features only add files and flags, never dependencies, so they can be switched on once every
    // dependent has been seen. A package's features are the union of what its dependents ask for.
    for root in roots {
        wanted.entry(root.clone()).or_default().defaults = true;
    }
    for dir in &dirs_sorted {
        let manifest = all.get_mut(dir).unwrap();
        let features = wanted.remove(dir).unwrap_or_default();
        manifest.enable(&features.names, features.defaults)?;
        let link = features
            .link(has_root_package)
            .map_err(|e| format!("{}: {e}", manifest.package.name))?;
        manifest.link(link, os)?;
        if let Some(unity) = features.unity {
            manifest.build.unity = Some(unity);
        }
    }
    Ok((all, links, any_target_deps))
}

/// What one package's dependents ask for: features to switch on and how to link it.
#[derive(Default)]
struct Wanted {
    names: BTreeSet<String>,
    /// Default features stay on unless every dependent opts out.
    defaults: bool,
    /// `(member_name, kind)` asked for by root/workspace-member manifests.
    root_links: Vec<(String, Kind)>,
    links: BTreeSet<String>,
    unity: Option<crate::config::UnityConfig>,
    root_unity: bool,
}

impl Wanted {
    fn add(&mut self, dependent: &str, dep: &Dependency, from_root: bool) {
        self.names.extend(dep.features.iter().cloned());
        self.defaults |= dep.default_features();
        if let Some(kind) = dep.link.and_then(DepLink::kind) {
            if from_root {
                self.root_links.push((dependent.to_string(), kind));
            }
            self.links.insert(kind.name().to_string());
        }
        if let Some(unity) = &dep.unity {
            if from_root || !self.root_unity {
                self.unity = Some(unity.clone());
                self.root_unity |= from_root;
            }
        }
    }

    /// Root/member requests win when they agree; conflicting member requests error.
    fn link(&self, has_root_package: bool) -> Result<Option<Kind>> {
        if let Some((first_pkg, first_kind)) = self.root_links.first() {
            for (other_pkg, other_kind) in &self.root_links[1..] {
                if other_kind != first_kind {
                    bail!(
                        "conflicting link modes: '{first_pkg}' wants {}, '{other_pkg}' wants {}",
                        first_kind.name(),
                        other_kind.name()
                    );
                }
            }
            return Ok(Some(*first_kind));
        }
        let hint = if has_root_package {
            "in the root nomake.toml"
        } else {
            "in a workspace member's nomake.toml"
        };
        match self.links.len() {
            0 => Ok(None),
            1 => Ok(Some(if self.links.contains("shared") {
                Kind::Shared
            } else {
                Kind::Static
            })),
            _ => bail!("dependents want both static and shared (set `link` {hint})"),
        }
    }
}

/// Turns manifests into packages, dependencies first, so a package's index is known before its dependents need it.
struct Loader<'a> {
    manifests: HashMap<PathBuf, Manifest>,
    links: &'a Links,
    pkgs: Vec<Pkg>,
    cfgs: Vec<Sources>,
    done: HashMap<PathBuf, usize>,
    stack: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    has_root_package: bool,
}

impl Loader<'_> {
    fn load(&mut self, dir: &Path) -> Result<usize> {
        if let Some(&i) = self.done.get(dir) {
            return Ok(i);
        }
        if self.stack.iter().any(|visiting| visiting == dir) {
            bail!("dependency cycle through {}", dir.display());
        }
        let manifest = self.manifests.remove(dir).unwrap();

        self.stack.push(dir.to_path_buf());
        let mut deps = Vec::new();
        let mut reexports = Vec::new();
        let mut unlinked_deps = Vec::new();
        for (key, dep) in &manifest.dependencies {
            let dep_dir = self.links[&(dir.to_path_buf(), key.clone())].clone();
            let idx = self.load(&dep_dir)?;
            deps.push(idx);
            if dep.is_unlinked() {
                if !unlinked_deps.contains(&idx) {
                    unlinked_deps.push(idx);
                }
            } else if dep.public {
                reexports.push(idx);
            }
        }
        let mut peers = Vec::new();
        for key in &manifest.peers {
            let Some(peer_dir) = self
                .roots
                .iter()
                .find_map(|root| self.links.get(&(root.clone(), key.clone())))
                .cloned()
            else {
                let hint = if self.has_root_package {
                    "the root nomake.toml"
                } else {
                    "a workspace member's nomake.toml"
                };
                bail!(
                    "package '{}' needs peer '{key}' (add it to [dependencies] in {hint})",
                    manifest.package.name
                );
            };
            peers.push(self.load(&peer_dir)?);
        }
        self.stack.pop();

        let existing = |names: &[&str]| -> Vec<PathBuf> {
            names
                .iter()
                .map(|name| dir.join(name))
                .filter(|path| track::is_dir(path))
                .collect()
        };
        let resolve = |paths: &[String]| -> Vec<PathBuf> {
            paths.iter().map(|path| absolute(&dir.join(path))).collect()
        };
        let (mut include_public, mut include_private) = if manifest.include_defaults {
            (existing(&["include"]), existing(&["src"]))
        } else {
            (Vec::new(), Vec::new())
        };
        if let Some(include) = &manifest.include {
            for path in resolve(&include.public) {
                if !include_public.contains(&path) {
                    include_public.push(path);
                }
            }
            for path in resolve(&include.private) {
                if !include_private.contains(&path) {
                    include_private.push(path);
                }
            }
        }

        for name in &manifest.test.runtime_deps {
            let Some(&dep) = deps.iter().find(|&&dep| {
                self.pkgs[dep].name == *name
                    && matches!(self.pkgs[dep].kind, Kind::Executable | Kind::Shared)
            }) else {
                bail!(
                    "[test] in '{}': runtime_deps '{name}' must be an executable or shared library in [dependencies]",
                    manifest.package.name
                );
            };
            if !unlinked_deps.contains(&dep) {
                unlinked_deps.push(dep);
            }
        }

        let kind = manifest.package.kind();
        let output_subdir =
            effective_output_subdir(kind, manifest.build.output_subdir.as_deref());
        let idx = self.pkgs.len();
        self.cfgs.push(manifest.sources);
        self.pkgs.push(Pkg {
            name: manifest.package.name,
            version: manifest.package.version,
            root: dir.to_path_buf(),
            kind,
            std: manifest.package.cxx_standard.get(),
            sources: Vec::new(),
            include_public,
            include_private,
            defines: manifest.build.defines,
            public_defines: manifest.build.public_defines,
            flags: manifest.build.flags,
            pch: manifest.build.pch.map(|path| dir.join(path)),
            link_flags: manifest.build.link_flags,
            libs: manifest.build.libs,
            resources: resolve(&manifest.build.resources),
            subsystem: manifest.build.subsystem,
            output_subdir,
            unity_explicit: manifest.build.unity.is_some(),
            unity: manifest
                .build
                .unity
                .as_ref()
                .map_or_else(Default::default, |u| u.resolve()),
            generate: manifest.generate,
            deps,
            reexports,
            peers,
            unlinked_deps,
            toolchain: manifest.toolchain,
            test_args: manifest.test.args,
        });
        self.done.insert(dir.to_path_buf(), idx);
        Ok(idx)
    }
}

pub const SOURCE_EXTS: [&str; 6] = ["cpp", "cc", "cxx", "c", "mm", "m"];

pub fn is_source(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        SOURCE_EXTS
            .iter()
            .any(|source| ext.eq_ignore_ascii_case(source))
    })
}

pub const HEADER_EXTS: [&str; 5] = ["h", "hpp", "hh", "hxx", "inl"];

pub fn is_header(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        HEADER_EXTS
            .iter()
            .any(|header| ext.eq_ignore_ascii_case(header))
    })
}

/// Headers in `dir`, and in its subfolders when `recursive`.
pub fn collect_headers(dir: &Path, recursive: bool, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = track::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') || name == "build" {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if recursive {
                collect_headers(&entry.path(), true, out);
            }
        } else if is_header(Path::new(&name)) {
            out.insert(entry.path());
        }
    }
}

pub fn collect_sources(root: &Path, cfg: &crate::config::Sources) -> Vec<PathBuf> {
    let dirs = match &cfg.dirs {
        Some(dirs) => dirs.clone(),
        None if cfg.files.is_empty() => vec!["src".to_string()],
        None => vec![],
    };
    let mut out = Vec::new();
    for dir in &dirs {
        walk(root, &absolute(&root.join(dir)), &cfg.exclude, &mut out);
    }
    for pattern in &cfg.files {
        for path in glob(root, pattern) {
            let rel = rel_str(root, &path);
            if is_source(&path) && !cfg.exclude.iter().any(|exclude| matches(exclude, &rel)) {
                out.push(path);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn walk(root: &Path, dir: &Path, exclude: &[String], out: &mut Vec<PathBuf>) {
    let Ok(entries) = track::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let top_deps = dir == root && name == "deps";
        if name.starts_with('.') || name == "build" || top_deps {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_dir && !is_source(Path::new(&file_name)) {
            continue;
        }
        let path = entry.path();
        if !exclude.is_empty()
            && exclude
                .iter()
                .any(|pattern| matches(pattern, &rel_str(root, &path)))
        {
            continue;
        }
        if is_dir {
            walk(root, &path, exclude, out);
        } else {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn source_names(pkg: &Pkg) -> Vec<String> {
        let mut names: Vec<String> = pkg
            .sources
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn dependents_choose_features_and_their_choices_add_up() {
        let root = std::env::temp_dir().join(format!("nomake_features_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write(&root, "lib/nomake.toml", "[package]\nname = \"lib\"\ntype = \"static\"\n[sources]\nfiles = [\"base.c\"]\n[features]\ndefault = [\"a\"]\n[feature.a]\nsources.files = [\"a.c\"]\n[feature.b]\nsources.files = [\"b.c\"]\n[feature.c]\nsources.files = [\"c.c\"]\n");
        for file in ["base", "a", "b", "c"] {
            write(&root, &format!("lib/{file}.c"), "");
        }
        write(&root, "mid/nomake.toml", "[package]\nname = \"mid\"\ntype = \"static\"\n[dependencies]\nlib = { path = \"../lib\", features = [\"c\"], default-features = false }\n");
        write(&root, "mid/m.c", "");
        let app = |dependencies: &str| {
            write(&root, "app/nomake.toml", &format!("[package]\nname = \"app\"\n[dependencies]\nmid = {{ path = \"../mid\" }}\n{dependencies}"));
            write(&root, "app/main.c", "");
            let ws = load(&root.join("app"), Os::host()).unwrap();
            source_names(&ws.pkgs[0])
        };
        // Only mid asks for lib: no defaults, just `c`.
        assert_eq!(app(""), ["base.c", "c.c"]);
        // The app also asks for `b` and the defaults, and everything is added up.
        assert_eq!(
            app("lib = { path = \"../lib\", features = [\"b\"] }\n"),
            ["a.c", "b.c", "base.c", "c.c"]
        );
        write(&root, "app/nomake.toml", "[package]\nname = \"app\"\n[dependencies]\nlib = { path = \"../lib\", features = [\"nope\"] }\n");
        assert!(load(&root.join("app"), Os::host()).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn feature_peers_come_from_the_root_dependencies() {
        let root = std::env::temp_dir().join(format!("nomake_peers_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write(
            &root,
            "sdl/nomake.toml",
            "[package]\nname = \"sdl\"\ntype = \"static\"\n[include]\npublic = [\"include\"]\n",
        );
        write(&root, "sdl/a.c", "");
        write(&root, "ui/nomake.toml", "[package]\nname = \"ui\"\ntype = \"static\"\n[features]\ndefault = []\n[feature.sdl]\npeer = [\"sdl\"]\nsources.files = [\"b.c\"]\n");
        write(&root, "ui/b.c", "");
        write(&root, "app/main.c", "");
        let app = |dependencies: &str| {
            write(
                &root,
                "app/nomake.toml",
                &format!("[package]\nname = \"app\"\n[dependencies]\n{dependencies}"),
            );
            load(&root.join("app"), Os::host())
        };
        let on = "ui = { path = \"../ui\", features = [\"sdl\"] }\n";
        assert!(app(on).is_err());
        let ws = app(&format!("sdl = {{ path = \"../sdl\" }}\n{on}")).unwrap();
        let ui = ws.pkgs.iter().position(|p| p.name == "ui").unwrap();
        let sdl = ws.pkgs.iter().position(|p| p.name == "sdl").unwrap();
        assert!(sdl < ui && ws.pkgs[ui].peers == [sdl] && ws.pkgs[ui].deps.is_empty());
        let ws = app("sdl = { path = \"../sdl\" }\nui = { path = \"../ui\" }\n").unwrap();
        assert!(ws.pkgs.iter().all(|p| p.peers.is_empty()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_workspace_load_shares_features_crt_and_checks_link_and_name_conflicts() {
        let root = std::env::temp_dir().join(format!("nomake_ws_scan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write(
            &root,
            "dual/nomake.toml",
            "[package]\nname = \"dual\"\ntype = [\"shared\", \"static\"]\n[sources]\nfiles = [\"base.c\"]\n[features]\ndefault = []\n[feature.extra]\nsources.files = [\"extra.c\"]\n",
        );
        write(&root, "dual/base.c", "");
        write(&root, "dual/extra.c", "");

        write(
            &root,
            "app/nomake.toml",
            "[package]\nname = \"app\"\n[build]\ncrt = \"static\"\n[dependencies]\ndual = { path = \"../dual\", link = \"static\", features = [\"extra\"] }\n",
        );
        write(&root, "app/main.c", "");
        write(
            &root,
            "suite/nomake.toml",
            "[package]\nname = \"suite\"\ntype = \"test\"\n[dependencies]\ndual = { path = \"../dual\" }\n",
        );
        write(&root, "suite/t.c", "");

        let all = [root.join("app"), root.join("suite")];
        // Loading ONLY `suite` still enables `dual`'s `extra` feature, links `dual` static, and uses `app`'s static CRT.
        let ws = load_project(
            &root,
            &all,
            std::slice::from_ref(&all[1]),
            false,
            None,
            Os::host(),
        )
        .unwrap();
        assert_eq!(ws.pkgs.len(), 2);
        let dual = &ws.pkgs[0];
        assert_eq!(dual.kind, Kind::Static);
        assert_eq!(source_names(dual), ["base.c", "extra.c"]);
        assert_eq!(ws.crt().unwrap(), crate::config::Crt::Static);

        // Conflicting root `link` modes across workspace members must fail naming both members.
        write(
            &root,
            "suite/nomake.toml",
            "[package]\nname = \"suite\"\ntype = \"test\"\n[dependencies]\ndual = { path = \"../dual\", link = \"shared\" }\n",
        );
        let err = load_project(&root, &all, &all, false, None, Os::host())
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("conflicting link modes")
                && err.contains("'app'")
                && err.contains("'suite'"),
            "{err}"
        );

        // Duplicate package names across workspace members fail with pure-workspace wording.
        write(
            &root,
            "suite/nomake.toml",
            "[package]\nname = \"app\"\ntype = \"test\"\n",
        );
        let err = load_project(
            &root,
            &all,
            std::slice::from_ref(&all[1]),
            false,
            None,
            Os::host(),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(
            err.contains("duplicate package name 'app'")
                && err.contains("workspace member's nomake.toml"),
            "{err}"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_deps_resolve_against_declaring_packages_own_workspace() {
        let root = std::env::temp_dir().join(format!("nomake_ws_deps_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        // Standalone library workspace `ember` where `ember-refl` uses `{ workspace = true }`.
        write(
            &root,
            "ember/nomake.toml",
            "[workspace]\nmembers = [\"ember\", \"ember-refl\"]\n",
        );
        write(
            &root,
            "ember/ember/nomake.toml",
            "[package]\nname = \"ember\"\ntype = \"static\"\n",
        );
        write(&root, "ember/ember/src/e.cpp", "int e() { return 1; }\n");
        write(
            &root,
            "ember/ember-refl/nomake.toml",
            "[package]\nname = \"ember-refl\"\ntype = \"static\"\n\
             [dependencies]\nember = { workspace = true, public = true }\n",
        );
        write(&root, "ember/ember-refl/src/r.cpp", "int r() { return 2; }\n");

        // Consumer workspace `app_ws` referencing `ember` via `[workspace.dependencies]`.
        write(
            &root,
            "app_ws/nomake.toml",
            "[workspace]\nmembers = [\"lib\", \"app\", \"plugin\"]\n\
             [workspace.dependencies]\n\
             ember-refl = { path = \"../ember/ember-refl\" }\n",
        );
        write(
            &root,
            "app_ws/lib/nomake.toml",
            "[package]\nname = \"lib\"\ntype = \"static\"\n\
             [dependencies]\nember-refl = { workspace = true, public = true }\n",
        );
        write(&root, "app_ws/lib/src/l.cpp", "int l() { return 3; }\n");
        write(
            &root,
            "app_ws/plugin/nomake.toml",
            "[package]\nname = \"plugin\"\ntype = \"shared\"\n\
             [build]\noutput_subdir = \"plugins\"\n\
             [dependencies]\nlib = { workspace = true }\n",
        );
        write(&root, "app_ws/plugin/src/p.cpp", "int p() { return 4; }\n");
        write(
            &root,
            "app_ws/app/nomake.toml",
            "[package]\nname = \"app\"\n\
             [dependencies]\n\
             lib = { workspace = true }\n\
             plugin = { workspace = true, link = false }\n",
        );
        write(&root, "app_ws/app/src/main.cpp", "int main() { return 0; }\n");

        let app_dir = absolute(&root.join("app_ws/app"));
        let all = [
            absolute(&root.join("app_ws/lib")),
            app_dir.clone(),
            absolute(&root.join("app_ws/plugin")),
        ];
        let ws = load_project(&root.join("app_ws"), &all, &[app_dir], false, None, Os::host())
            .unwrap();
        let app = ws.pkgs.iter().find(|p| p.name == "app").unwrap();
        let plugin = ws.pkgs.iter().find(|p| p.name == "plugin").unwrap();
        let plugin_idx = ws.pkgs.iter().position(|p| p.name == "plugin").unwrap();
        assert_eq!(plugin.output_subdir.as_deref(), Some("plugins"));
        assert_eq!(app.unlinked_deps, vec![plugin_idx]);
        assert!(ws.pkgs.iter().any(|p| p.name == "ember"));
        assert!(ws.pkgs.iter().any(|p| p.name == "ember-refl"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn target_deps_flag_scans_other_oses_only_when_needed() {
        let root = std::env::temp_dir().join(format!("nomake_target_skip_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        // No `[target.*.dependencies]` -> only target OS is read cleanly.
        write(
            &root,
            "plain/nomake.toml",
            "[package]\nname = \"plain\"\n[target.linux.build]\ndefines = [\"LINUX=1\"]\n",
        );
        write(&root, "plain/src/main.c", "int main(void) { return 0; }\n");
        let plain_dir = absolute(&root.join("plain"));
        let plain_roots = [plain_dir.clone()];
        let ws = load_project(&plain_dir, &plain_roots, &plain_roots, true, None, Os::Windows)
            .unwrap();
        assert_eq!(ws.pkgs[0].name, "plain");

        // `[target.linux.dependencies]` present -> other OS passes still run on Windows and catch missing dep.
        write(
            &root,
            "with_target/nomake.toml",
            "[package]\nname = \"with_target\"\n[target.linux.dependencies]\nmissing = { path = \"missing\" }\n",
        );
        write(
            &root,
            "with_target/src/main.c",
            "int main(void) { return 0; }\n",
        );
        let wt_dir = absolute(&root.join("with_target"));
        let wt_roots = [wt_dir.clone()];
        let err = load_project(&wt_dir, &wt_roots, &wt_roots, true, None, Os::Windows)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("missing"), "{err}");

        fs::remove_dir_all(root).unwrap();
    }
}
