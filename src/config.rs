use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::Result;

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Executable,
    Static,
    Shared,
    /// An executable that `nomake test` runs; the build treats it as `Executable`.
    Test,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Executable => "executable",
            Kind::Static => "static",
            Kind::Shared => "shared",
            Kind::Test => "test",
        }
    }

    pub fn is_program(self) -> bool {
        matches!(self, Kind::Executable | Kind::Test)
    }
}

/// `cxx_standard = "20"` and `cxx_standard = 20` are both accepted.
#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum Std {
    Str(String),
    Int(i64),
}

impl Std {
    pub fn get(&self) -> String {
        match self {
            Std::Str(s) => s.clone(),
            Std::Int(i) => i.to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub package: Package,
    /// Makes this folder the root of a workspace; read by `workspace::find`, which is lenient about the rest.
    #[allow(dead_code)]
    pub workspace: Option<WorkspaceDef>,
    #[serde(default)]
    pub sources: Sources,
    pub include: Option<Include>,
    #[serde(default)]
    pub build: Build,
    #[serde(default)]
    pub toolchain: Toolchain,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
    #[serde(default)]
    pub generate: Vec<Generate>,
    /// Per-OS additions, applied by `resolve`; keyed by `windows`, `macos`, `linux`, `unix` or `emscripten`.
    #[serde(default)]
    pub target: BTreeMap<String, Target>,
    /// How `nomake test` runs a package of type `test`.
    #[serde(default)]
    pub test: TestConfig,
    /// Which features are on unless a dependent opts out.
    #[serde(default)]
    pub features: Features,
    /// Optional parts of the package, switched on by `enable`.
    #[serde(default)]
    pub feature: BTreeMap<String, Feature>,
    /// Present in registry recipes: where to fetch the package's sources.
    pub source: Option<Source>,
    /// Dependency keys of the root project named by enabled features; filled in by `enable`.
    #[serde(skip)]
    pub peers: BTreeSet<String>,
    /// True when the base manifest omitted `[include]`, so `include/` and `src/` still apply alongside overlays.
    #[serde(skip)]
    pub include_defaults: bool,
}

/// `[workspace]`: package folders built together. Globs like `*` or `crates/*` match subfolders with a nomake.toml.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDef {
    #[serde(default)]
    pub members: Vec<String>,
    /// Default runnable member for `nomake run` and Visual Studio startup project.
    pub primary: Option<String>,
    /// Default adaptive unity (bulk) build setting for workspace members unless overridden in their `[build]`.
    pub unity: Option<UnityConfig>,
    /// Shared dependencies inherited by workspace members via `workspace = true`.
    #[serde(default)]
    pub dependencies: BTreeMap<String, WorkspaceDependency>,
}

/// An entry in `[workspace.dependencies]`.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDependency {
    pub path: Option<String>,
    pub version: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default = "yes", rename = "default-features")]
    pub default_features: bool,
    pub link: Option<DepLink>,
    pub unity: Option<UnityConfig>,
}

impl WorkspaceDef {
    pub fn check(&self) -> Result<()> {
        for (key, dep) in &self.dependencies {
            if dep.path.is_some() == dep.version.is_some() {
                bail!("[workspace.dependencies] '{key}' needs exactly one of path and version");
            }
            check_dep_link(&format!("[workspace.dependencies] '{key}'"), dep.link)?;
        }
        Ok(())
    }
}

/// `[test]`: how a package of type `test` is run. It passes when it exits with 0.
#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct TestConfig {
    /// Seconds before the run is killed and counted as failed (default 60).
    pub timeout: Option<u64>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Executable dependencies built for the target before running this test, without linking them.
    #[serde(default)]
    pub runtime_deps: Vec<String>,
}

pub const DEFAULT_TEST_TIMEOUT: u64 = 60;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Features {
    #[serde(default)]
    pub default: Vec<String>,
}

/// What a `[feature.<name>]` table adds when the feature is on. Features cannot add dependencies, but
/// they can name peers: packages the root project depends on whose headers this package compiles against.
#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Feature {
    #[serde(default)]
    pub peer: Vec<String>,
    #[serde(default)]
    pub sources: Sources,
    pub include: Option<Include>,
    #[serde(default)]
    pub build: Build,
}

/// What a `[target.<os>]` table may add on top of the base manifest.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Target {
    #[serde(default)]
    pub sources: Sources,
    pub include: Option<Include>,
    #[serde(default)]
    pub build: Build,
    #[serde(default)]
    pub dependencies: BTreeMap<String, TargetDependency>,
    /// Features that only exist on this OS; they add to a base feature of the same name.
    #[serde(default)]
    pub feature: BTreeMap<String, Feature>,
    /// Generate steps that only run on this OS, after the base ones.
    #[serde(default)]
    pub generate: Vec<Generate>,
}

/// A dependency entry inside a target table; it merges into the base entry of the same name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetDependency {
    pub path: Option<String>,
    pub version: Option<String>,
    pub workspace: Option<bool>,
    pub public: Option<bool>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(rename = "default-features")]
    pub default_features: Option<bool>,
    pub link: Option<DepLink>,
    pub unity: Option<UnityConfig>,
}

const TARGET_NAMES: [&str; 5] = ["windows", "macos", "linux", "unix", "emscripten"];

/// The operating system (or runtime) the build targets; it picks the `[target.<os>]` tables.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Os {
    Windows,
    MacOs,
    Linux,
    /// Any other Unix (FreeBSD and friends): only the `unix` tables apply.
    Unix,
    Emscripten,
}

impl Os {
    pub const ALL: [Os; 5] = [Os::Windows, Os::MacOs, Os::Linux, Os::Unix, Os::Emscripten];

    pub fn host() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            Os::Unix
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Os::Windows => "windows",
            Os::MacOs => "macos",
            Os::Linux => "linux",
            Os::Unix => "unix",
            Os::Emscripten => "emscripten",
        }
    }

    pub fn supports_shared(self) -> bool {
        self != Os::Emscripten
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_types", rename = "type")]
    pub types: Types,
    #[serde(default = "default_std")]
    pub cxx_standard: Std,
    #[serde(skip)]
    chosen: Option<Kind>,
}

/// `type = "static"`, or for a library that can be built either way `type = ["shared", "static"]`;
/// the first entry is what dependents get unless they ask for another with `link`.
#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum Types {
    One(Kind),
    Many(Vec<Kind>),
}

impl Types {
    pub fn list(&self) -> Vec<Kind> {
        match self {
            Types::One(kind) => vec![*kind],
            Types::Many(kinds) => kinds.clone(),
        }
    }
}

impl Package {
    /// What this package is built as: the dependents' choice, else the first listed type.
    pub fn kind(&self) -> Kind {
        self.chosen.unwrap_or_else(|| {
            self.types
                .list()
                .first()
                .copied()
                .unwrap_or(Kind::Executable)
        })
    }

    pub fn is_test(&self) -> bool {
        self.types.list() == [Kind::Test]
    }

    pub(crate) fn check(&self) -> Result<()> {
        let kinds = self.types.list();
        let libraries = kinds.iter().all(|kind| !kind.is_program());
        let unique = kinds
            .iter()
            .enumerate()
            .all(|(at, kind)| !kinds[..at].contains(kind));
        if kinds.is_empty() || (kinds.len() > 1 && !libraries) || !unique {
            bail!("type must be one kind or a list of distinct libraries, e.g. [\"shared\", \"static\"]");
        }
        Ok(())
    }
}

fn default_version() -> String {
    "0.1.0".into()
}
fn default_types() -> Types {
    Types::One(Kind::Executable)
}
fn default_std() -> Std {
    Std::Int(20)
}

/// Package-relative source selection. `dirs` are scanned recursively; `files` are globs.
#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Sources {
    pub dirs: Option<Vec<String>>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Include {
    /// Exported to every package that depends on this one.
    #[serde(default)]
    pub public: Vec<String>,
    #[serde(default)]
    pub private: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Crt {
    #[default]
    Dynamic,
    Static,
}

impl Crt {
    pub fn name(self) -> &'static str {
        match self {
            Crt::Dynamic => "dynamic",
            Crt::Static => "static",
        }
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(untagged)]
pub enum UnityConfig {
    Enabled(bool),
    Options(UnityOptions),
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnityOptions {
    #[serde(default = "default_unity_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_unity_max_standalone")]
    pub max_standalone: usize,
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn default_unity_batch_size() -> usize {
    crate::unity::DEFAULT_BATCH_SIZE
}

fn default_unity_max_standalone() -> usize {
    crate::unity::DEFAULT_MAX_STANDALONE
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unity {
    pub enabled: bool,
    pub batch_size: usize,
    pub max_standalone: usize,
    pub exclude: Vec<String>,
}

impl UnityConfig {
    pub fn resolve(&self) -> Unity {
        match self {
            UnityConfig::Enabled(false) => Unity::default(),
            UnityConfig::Enabled(true) => Unity {
                enabled: true,
                batch_size: crate::unity::DEFAULT_BATCH_SIZE,
                max_standalone: crate::unity::DEFAULT_MAX_STANDALONE,
                exclude: Vec::new(),
            },
            UnityConfig::Options(opts) => Unity {
                enabled: true,
                batch_size: opts.batch_size.max(1),
                max_standalone: opts.max_standalone,
                exclude: opts.exclude.clone(),
            },
        }
    }
}

#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Build {
    #[serde(default)]
    pub defines: Vec<String>,
    #[serde(default)]
    pub public_defines: Vec<String>,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub link_flags: Vec<String>,
    #[serde(default)]
    pub libs: Vec<String>,
    /// How the C runtime is linked: `dynamic` (default) or `static`. One process needs one runtime, so every
    /// package in a build has to agree.
    pub crt: Option<Crt>,
    /// `console` or `windows`; COFF linkers only.
    pub subsystem: Option<String>,
    /// Applied only when the package is built as a shared library, e.g. a `DLL_EXPORT` switch.
    #[serde(default)]
    pub shared_defines: Vec<String>,
    /// Header precompiled once and used by every C++ source in the package (clang only).
    pub pch: Option<String>,
    /// Windows resource scripts (`.rc`) compiled to `.res` and linked into executables/DLLs.
    #[serde(default)]
    pub resources: Vec<String>,
    /// Adaptive unity (bulk) builds: `true` or `{ batch_size = 8, max_standalone = 16, exclude = [...] }`.
    pub unity: Option<UnityConfig>,
    /// Optional subdirectory inside `build/<arch>-<profile>/` for this package's output artifact.
    /// Defaults to `"tests"` for `type = "test"` unless explicitly set (use `""` for build root).
    pub output_subdir: Option<String>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(untagged)]
pub enum DepLink {
    Bool(bool),
    Kind(Kind),
}

impl DepLink {
    pub fn is_unlinked(self) -> bool {
        matches!(self, DepLink::Bool(false))
    }

    pub fn kind(self) -> Option<Kind> {
        match self {
            DepLink::Kind(k) => Some(k),
            DepLink::Bool(_) => None,
        }
    }
}

pub fn check_output_subdir(sub: &str) -> Result<()> {
    if Path::new(sub).is_absolute()
        || Path::new(sub).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        bail!("output_subdir '{sub}' must be a relative path without '..'");
    }
    Ok(())
}

pub fn effective_output_subdir(kind: Kind, explicit: Option<&str>) -> Option<String> {
    match explicit {
        Some(s) => {
            let normalized = s.replace('\\', "/");
            let trimmed = normalized.trim_matches('/');
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        None if kind == Kind::Test => Some("tests".to_string()),
        None => None,
    }
}

fn check_dep_link(label: &str, link: Option<DepLink>) -> Result<()> {
    if matches!(link, Some(DepLink::Bool(true)))
        || matches!(link, Some(DepLink::Kind(k)) if k.is_program())
    {
        bail!("{label}: link must be \"static\", \"shared\" or false");
    }
    Ok(())
}

#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Toolchain {
    pub cxx: Option<String>,
    pub ar: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    /// A folder, relative to this package. Exactly one of `path`, `version` and `workspace` is set.
    pub path: Option<String>,
    /// A version (or version prefix) of a package from the registry.
    pub version: Option<String>,
    /// Resolve this dependency from the enclosing `[workspace]` members or `[workspace.dependencies]`.
    #[serde(default)]
    pub workspace: bool,
    /// Re-exports this dependency's headers and defines to whoever depends on this package.
    #[serde(default)]
    pub public: bool,
    /// Features of the dependency to switch on, besides its defaults.
    #[serde(default)]
    pub features: Vec<String>,
    /// `false` leaves out the dependency's default features.
    #[serde(default, rename = "default-features")]
    pub default_features: Option<bool>,
    /// Which of the library's types to build, when it offers several, or `false` for build-only (no link/include).
    pub link: Option<DepLink>,
    /// Override unity (bulk) build settings for this dependency.
    pub unity: Option<UnityConfig>,
}

impl Dependency {
    pub fn default_features(&self) -> bool {
        self.default_features.unwrap_or(true)
    }

    pub fn is_unlinked(&self) -> bool {
        self.link.is_some_and(DepLink::is_unlinked)
    }
}

fn yes() -> bool {
    true
}

/// Where a recipe's sources come from: a git repository and the full commit hash to use.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub git: String,
    pub rev: String,
}

impl Source {
    pub(crate) fn check(&self) -> Result<()> {
        if self.rev.len() != 40 || !self.rev.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!(
                "[source] rev must be a full 40-character commit hash, not '{}'",
                self.rev
            );
        }
        Ok(())
    }
}

/// One invocation per matched input, of either `command` (placeholders: {input} {output} {out_dir} {stem}
/// {depfile}) or `tool`, a dependency that is built first and called as
/// `tool --out-dir <dir> --depfile <file> -I<include dir of each dependency>... <input>`.
/// A tool writes a Makefile-style depfile naming every other file it read.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Generate {
    /// Names the step in build output; a tool step defaults to the tool's name.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    /// Run once for all matched inputs instead of once per input.
    #[serde(default)]
    pub batch: bool,
}

impl Generate {
    pub fn label(&self) -> &str {
        match (&self.tool, self.name.is_empty()) {
            (Some(tool), true) => tool,
            _ => &self.name,
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        match (&self.tool, self.command.is_empty()) {
            (Some(_), false) => bail!("[[generate]] takes either `tool` or `command`, not both"),
            (None, true) => bail!("[[generate]] needs `tool` or `command`"),
            _ => {}
        }
        if self.label().is_empty() {
            bail!("[[generate]] with a command needs a `name`");
        }
        if self.outputs.is_empty() {
            bail!("[[generate]] '{}' needs `outputs`", self.label());
        }
        if self.tool.is_some() && self.batch {
            bail!(
                "[[generate]] '{}': `batch` is not allowed with `tool`",
                self.label()
            );
        }
        Ok(())
    }
}

impl Manifest {
    pub fn from_str(text: &str, path: &Path) -> Result<Manifest> {
        let manifest: Manifest =
            toml::from_str(text).map_err(|e| format!("{}: {e}", path.display()))?;
        manifest
            .check()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(manifest)
    }

    pub fn from_str_resolved_with_target_deps(
        text: &str,
        path: &Path,
        os: Os,
    ) -> Result<(Manifest, bool)> {
        let mut manifest = Manifest::from_str(text, path)?;
        let has_target_deps = manifest
            .target
            .values()
            .any(|target| !target.dependencies.is_empty());
        manifest
            .resolve(os.name())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok((manifest, has_target_deps))
    }

    pub fn from_str_resolved(text: &str, path: &Path, os: Os) -> Result<Manifest> {
        Self::from_str_resolved_with_target_deps(text, path, os).map(|(manifest, _)| manifest)
    }

    pub fn load(path: &Path) -> Result<Manifest> {
        let text = crate::track::read_to_string(path)?;
        Manifest::from_str(&text, path)
    }

    /// Loads the manifest as it applies to `os`, with its target tables merged in.
    pub fn load_resolved(path: &Path, os: Os) -> Result<Manifest> {
        let text = crate::track::read_to_string(path)?;
        Manifest::from_str_resolved(&text, path, os)
    }

    /// Merges the `unix` table (on anything but Windows) and then the table for `os`; lists add up.
    pub fn resolve(&mut self, os: &str) -> Result<()> {
        if let Some(name) = self
            .target
            .keys()
            .find(|name| !TARGET_NAMES.contains(&name.as_str()))
        {
            return Err(format!(
                "unknown target '{name}' (expected windows, macos, linux, emscripten or unix)"
            )
            .into());
        }
        let targets = std::mem::take(&mut self.target);

        let names_sources = |s: &Sources| s.dirs.is_some() || !s.files.is_empty();
        if !names_sources(&self.sources) {
            self.sources.dirs = Some(vec!["src".into()]);
        }
        self.include_defaults = self.include.is_none();

        let mut order = Vec::new();
        if os != "windows" {
            order.push("unix");
        }
        if os != "unix" {
            order.push(os);
        }
        for name in order {
            if let Some(target) = targets.get(name) {
                self.merge(name, target)?;
            }
        }
        Ok(())
    }

    /// Switches on `requested` features, plus the default ones when `defaults` is set. Needs `resolve` first.
    pub fn enable(&mut self, requested: &BTreeSet<String>, defaults: bool) -> Result<()> {
        let available = std::mem::take(&mut self.feature);
        let default_names = if defaults {
            self.features.default.clone()
        } else {
            Vec::new()
        };
        let mut done = BTreeSet::new();
        for name in default_names.iter().chain(requested) {
            if !done.insert(name) {
                continue;
            }
            let Some(feature) = available.get(name) else {
                bail!("package '{}' has no feature '{name}'", self.package.name);
            };
            self.peers.extend(feature.peer.iter().cloned());
            add_sources(&mut self.sources, &feature.sources);
            add_include(&mut self.include, &feature.include);
            add_build(&mut self.build, &feature.build);
        }
        Ok(())
    }

    fn merge(&mut self, name: &str, target: &Target) -> Result<()> {
        add_sources(&mut self.sources, &target.sources);
        add_include(&mut self.include, &target.include);
        add_build(&mut self.build, &target.build);
        self.generate.extend(target.generate.iter().cloned());
        for (feature_name, extra) in &target.feature {
            let feature = self.feature.entry(feature_name.clone()).or_default();
            add_sources(&mut feature.sources, &extra.sources);
            add_include(&mut feature.include, &extra.include);
            add_build(&mut feature.build, &extra.build);
            feature.peer.extend(extra.peer.iter().cloned());
        }
        for (key, extra) in &target.dependencies {
            match self.dependencies.get_mut(key) {
                Some(dep) => {
                    let differs = |mine: &Option<String>, theirs: &Option<String>| {
                        theirs.is_some() && mine != theirs
                    };
                    let ws_conflict = extra.workspace.is_some_and(|w| w != dep.workspace);
                    if differs(&dep.path, &extra.path)
                        || differs(&dep.version, &extra.version)
                        || ws_conflict
                    {
                        bail!("[target.{name}.dependencies] {key}: conflicts with [dependencies]");
                    }
                    dep.public = extra.public.unwrap_or(dep.public);
                    if extra.default_features.is_some() {
                        dep.default_features = extra.default_features;
                    }
                    if extra.link.is_some() {
                        dep.link = extra.link;
                    }
                    if extra.unity.is_some() {
                        dep.unity = extra.unity.clone();
                    }
                    dep.features.extend(extra.features.iter().cloned());
                    if dep.public && dep.is_unlinked() {
                        bail!(
                            "[target.{name}.dependencies] {key}: public = true cannot be combined with link = false"
                        );
                    }
                }
                None => {
                    let dep = Dependency {
                        path: extra.path.clone(),
                        version: extra.version.clone(),
                        workspace: extra.workspace.unwrap_or(false),
                        public: extra.public.unwrap_or(false),
                        features: extra.features.clone(),
                        default_features: extra.default_features,
                        link: extra.link,
                        unity: extra.unity.clone(),
                    };
                    let sources = dep.path.is_some() as u8
                        + dep.version.is_some() as u8
                        + dep.workspace as u8;
                    if sources != 1 {
                        bail!(
                            "[target.{name}.dependencies] {key} needs exactly one of path, version and workspace = true"
                        );
                    }
                    check_dep_link(&format!("[target.{name}.dependencies] {key}"), dep.link)?;
                    if dep.public && dep.is_unlinked() {
                        bail!(
                            "[target.{name}.dependencies] {key}: public = true cannot be combined with link = false"
                        );
                    }
                    self.dependencies.insert(key.clone(), dep);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.package.check()?;
        if let Some(ws) = &self.workspace {
            ws.check()?;
        }
        if !self.package.is_test()
            && (self.test.timeout.is_some()
                || !self.test.args.is_empty()
                || !self.test.runtime_deps.is_empty())
        {
            bail!("[test] needs type = \"test\"");
        }
        if let Some(source) = &self.source {
            source.check()?;
        }
        if let Some(sub) = &self.build.output_subdir {
            check_output_subdir(sub)?;
        }
        for feature in self.feature.values() {
            if let Some(sub) = &feature.build.output_subdir {
                check_output_subdir(sub)?;
            }
        }
        let target_steps = self.target.values().flat_map(|target| &target.generate);
        for step in self.generate.iter().chain(target_steps) {
            step.check()?;
        }
        for (key, dep) in &self.dependencies {
            let sources =
                dep.path.is_some() as u8 + dep.version.is_some() as u8 + dep.workspace as u8;
            if sources != 1 {
                bail!("dependency '{key}' needs exactly one of path, version and workspace = true");
            }
            check_dep_link(&format!("dependency '{key}'"), dep.link)?;
            if dep.public && dep.is_unlinked() {
                bail!("dependency '{key}': public = true cannot be combined with link = false");
            }
        }
        for (target_name, target) in &self.target {
            if let Some(sub) = &target.build.output_subdir {
                check_output_subdir(sub)?;
            }
            for feature in target.feature.values() {
                if let Some(sub) = &feature.build.output_subdir {
                    check_output_subdir(sub)?;
                }
            }
            for (key, dep) in &target.dependencies {
                check_dep_link(
                    &format!("[target.{target_name}.dependencies] {key}"),
                    dep.link,
                )?;
            }
        }
        Ok(())
    }

    /// Fixes what the package is built as: the `link` its dependents ask for, else the first offered type `os` supports.
    pub fn link(&mut self, wanted: Option<Kind>, os: Os) -> Result<()> {
        let offered = self.package.types.list();
        match wanted {
            Some(kind) => {
                if !offered.contains(&kind) {
                    bail!(
                        "package '{}' cannot be built as {kind:?} (offers {:?})",
                        self.package.name,
                        offered
                    );
                }
                self.package.chosen = Some(kind);
            }
            None => {
                if let Some(kind) = offered
                    .into_iter()
                    .find(|&kind| kind != Kind::Shared || os.supports_shared())
                {
                    self.package.chosen = Some(kind);
                }
            }
        }
        if self.package.kind() == Kind::Shared {
            let defines = self.build.shared_defines.clone();
            self.build.defines.extend(defines);
        }
        Ok(())
    }
}

fn add_sources(base: &mut Sources, extra: &Sources) {
    if let Some(dirs) = &extra.dirs {
        base.dirs
            .get_or_insert_with(Vec::new)
            .extend(dirs.iter().cloned());
    }
    base.files.extend(extra.files.iter().cloned());
    base.exclude.extend(extra.exclude.iter().cloned());
}

fn add_include(base: &mut Option<Include>, extra: &Option<Include>) {
    match (base.as_mut(), extra) {
        (Some(base), Some(extra)) => {
            base.public.extend(extra.public.iter().cloned());
            base.private.extend(extra.private.iter().cloned());
        }
        (None, Some(extra)) => *base = Some(extra.clone()),
        _ => {}
    }
}

fn add_build(base: &mut Build, extra: &Build) {
    base.defines.extend(extra.defines.iter().cloned());
    base.public_defines
        .extend(extra.public_defines.iter().cloned());
    base.flags.extend(extra.flags.iter().cloned());
    base.link_flags.extend(extra.link_flags.iter().cloned());
    base.libs.extend(extra.libs.iter().cloned());
    base.resources.extend(extra.resources.iter().cloned());
    base.shared_defines
        .extend(extra.shared_defines.iter().cloned());
    if extra.pch.is_some() {
        base.pch = extra.pch.clone();
    }
    if extra.crt.is_some() {
        base.crt = extra.crt;
    }
    if extra.subsystem.is_some() {
        base.subsystem = extra.subsystem.clone();
    }
    if extra.output_subdir.is_some() {
        base.output_subdir = extra.output_subdir.clone();
    }
    if let Some(extra_unity) = &extra.unity {
        match (&mut base.unity, extra_unity) {
            (Some(UnityConfig::Options(b)), UnityConfig::Options(e)) => {
                b.batch_size = e.batch_size;
                b.max_standalone = e.max_standalone;
                b.exclude.extend(e.exclude.iter().cloned());
            }
            _ => base.unity = Some(extra_unity.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_packages_build_as_executables() {
        let text =
            "[package]\nname = \"t\"\ntype = \"test\"\n\n[test]\ntimeout = 5\nargs = [\"-q\"]\n";
        let manifest: Manifest = toml::from_str(text).unwrap();
        manifest.check().unwrap();
        assert!(manifest.package.is_test());
        assert_eq!(manifest.package.kind(), Kind::Test);
        assert!(manifest.package.kind().is_program());
        assert_eq!(manifest.test.timeout, Some(5));

        let plain: Manifest =
            toml::from_str("[package]\nname = \"a\"\n\n[test]\ntimeout = 5\n").unwrap();
        assert!(plain.check().is_err());
        let plain_rt: Manifest =
            toml::from_str("[package]\nname = \"a\"\n\n[test]\nruntime_deps = [\"helper\"]\n")
                .unwrap();
        assert!(plain_rt.check().is_err());
        let mixed: Manifest =
            toml::from_str("[package]\nname = \"a\"\ntype = [\"static\", \"test\"]\n").unwrap();
        assert!(mixed.check().is_err());
    }

    const FEATURES: &str = r#"
[package]
name = "imgui"

[sources]
files = ["imgui.cpp"]

[features]
default = ["dx11"]

[feature.dx11]
sources.files = ["dx11.cpp"]
build.libs = ["d3d11"]

[feature.opengl]
sources.files = ["gl.cpp"]

[target.windows.feature.dx11]
build.defines = ["DX11_WIN"]
"#;

    fn with_features(requested: &[&str], defaults: bool) -> Result<Manifest> {
        let mut manifest: Manifest = toml::from_str(FEATURES).unwrap();
        manifest.resolve("windows")?;
        manifest.enable(
            &requested.iter().map(|name| name.to_string()).collect(),
            defaults,
        )?;
        Ok(manifest)
    }

    #[test]
    fn features_add_to_the_package_when_enabled() {
        let default = with_features(&[], true).unwrap();
        assert_eq!(default.sources.files, ["imgui.cpp", "dx11.cpp"]);
        assert_eq!(
            (default.build.libs, default.build.defines),
            (vec!["d3d11".to_string()], vec!["DX11_WIN".to_string()])
        );
        assert_eq!(
            with_features(&["opengl"], false).unwrap().sources.files,
            ["imgui.cpp", "gl.cpp"]
        );
        assert_eq!(
            with_features(&["opengl", "dx11"], true)
                .unwrap()
                .sources
                .files,
            ["imgui.cpp", "dx11.cpp", "gl.cpp"]
        );
        assert!(with_features(&["vulkan"], true).is_err());
        let mut linux: Manifest = toml::from_str(FEATURES).unwrap();
        linux.resolve("linux").unwrap();
        linux.enable(&BTreeSet::new(), true).unwrap();
        assert!(linux.build.defines.is_empty());
    }

    #[test]
    fn features_cannot_add_dependencies() {
        let text = "[package]\nname = \"x\"\n[feature.f.dependencies]\na = { path = \"a\" }";
        assert!(toml::from_str::<Manifest>(text).is_err());
    }

    const TEXT: &str = r#"
[package]
name = "lib"

[sources]
files = ["common.c"]

[dependencies]
a = { path = "deps/a" }

[target.windows]
sources.files = ["win.c"]
build.defines = ["WIN"]

[target.unix]
sources.files = ["unix.c"]

[target.macos]
sources.files = ["mac.c"]

[target.windows.dependencies]
a = { public = true }
w = { path = "deps/w" }
"#;

    fn resolved(os: &str) -> Manifest {
        let mut manifest: Manifest = toml::from_str(TEXT).unwrap();
        manifest.resolve(os).unwrap();
        manifest
    }

    #[test]
    fn target_tables_add_to_the_base_for_their_os() {
        assert_eq!(resolved("windows").sources.files, ["common.c", "win.c"]);
        assert_eq!(resolved("linux").sources.files, ["common.c", "unix.c"]);
        assert_eq!(
            resolved("macos").sources.files,
            ["common.c", "unix.c", "mac.c"]
        );
        assert_eq!(resolved("windows").build.defines, ["WIN"]);
        assert!(resolved("linux").build.defines.is_empty());
    }

    #[test]
    fn unix_hosts_other_than_linux_and_macos_get_only_the_unix_table() {
        assert_eq!(resolved("unix").sources.files, ["common.c", "unix.c"]);
        assert_eq!(Os::Unix.name(), "unix");
    }

    #[test]
    fn target_generate_steps_run_only_on_their_os() {
        let text = "[package]\nname = \"x\"\n[[generate]]\nname = \"base\"\ncommand = [\"a\"]\noutputs = [\"b\"]\n\
            [[target.emscripten.generate]]\nname = \"wasm\"\ncommand = [\"c\"]\noutputs = [\"d\"]";
        let names = |os: &str| {
            let mut manifest: Manifest = toml::from_str(text).unwrap();
            manifest.check().unwrap();
            manifest.resolve(os).unwrap();
            manifest
                .generate
                .iter()
                .map(|step| step.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("emscripten"), ["base", "wasm"]);
        assert_eq!(names("linux"), ["base"]);
        let bad = "[package]\nname = \"x\"\n[[target.emscripten.generate]]\ncommand = [\"c\"]\noutputs = [\"d\"]";
        assert!(toml::from_str::<Manifest>(bad).unwrap().check().is_err());
    }

    #[test]
    fn target_dependencies_merge_by_name() {
        let windows = resolved("windows");
        assert!(
            windows.dependencies["a"].public
                && windows.dependencies["a"].path.as_deref() == Some("deps/a")
        );
        assert_eq!(windows.dependencies["w"].path.as_deref(), Some("deps/w"));
        assert!(!resolved("linux").dependencies.contains_key("w"));
    }

    #[test]
    fn target_overlays_keep_base_source_and_include_defaults() {
        let mut manifest: Manifest = toml::from_str(
            "[package]\nname = \"x\"\n[target.emscripten]\nsources.files = [\"w.c\"]\ninclude.private = [\"web\"]",
        )
        .unwrap();
        manifest.resolve("linux").unwrap();
        assert_eq!(
            manifest.sources.dirs.as_deref(),
            Some(&["src".to_string()][..])
        );
        assert!(manifest.sources.files.is_empty());
        assert!(manifest.include_defaults && manifest.include.is_none());

        let mut wasm: Manifest = toml::from_str(
            "[package]\nname = \"x\"\n[target.emscripten]\nsources.files = [\"w.c\"]\ninclude.private = [\"web\"]",
        )
        .unwrap();
        wasm.resolve("emscripten").unwrap();
        assert_eq!(wasm.sources.dirs.as_deref(), Some(&["src".to_string()][..]));
        assert_eq!(wasm.sources.files, ["w.c"]);
        assert!(wasm.include_defaults);
        assert_eq!(wasm.include.unwrap().private, ["web"]);
    }

    #[test]
    fn libraries_offer_types_and_choose_target_supported_defaults() {
        let text = "[package]\nname = \"sdl\"\ntype = [\"shared\", \"static\"]\n[build]\nshared_defines = [\"EXPORT\"]\n";
        let build = |link: Option<Kind>, os: Os| {
            let mut manifest: Manifest = toml::from_str(text).unwrap();
            manifest.check().unwrap();
            manifest.link(link, os).map(|_| manifest)
        };
        let default = build(None, Os::Linux).unwrap();
        assert_eq!(default.package.kind(), Kind::Shared);
        assert_eq!(default.build.defines, ["EXPORT"]);
        let wasm_default = build(None, Os::Emscripten).unwrap();
        assert_eq!(wasm_default.package.kind(), Kind::Static);
        assert!(wasm_default.build.defines.is_empty());
        let fixed = build(Some(Kind::Static), Os::Linux).unwrap();
        assert_eq!(fixed.package.kind(), Kind::Static);
        assert!(fixed.build.defines.is_empty());
        let mut only: Manifest =
            toml::from_str("[package]\nname = \"lua\"\ntype = \"static\"").unwrap();
        assert!(only.link(Some(Kind::Shared), Os::Linux).is_err());
        let mixed: Manifest =
            toml::from_str("[package]\nname = \"x\"\ntype = [\"executable\", \"static\"]").unwrap();
        assert!(mixed.check().is_err());

        let mut target_override: Manifest = toml::from_str(
            "[package]\nname = \"app\"\n[dependencies]\nsdl = { path = \"deps/sdl\" }\n\
             [target.emscripten.dependencies]\nsdl = { link = \"static\", default-features = false }",
        )
        .unwrap();
        target_override.check().unwrap();
        target_override.resolve("emscripten").unwrap();
        assert_eq!(
            target_override.dependencies["sdl"].link,
            Some(DepLink::Kind(Kind::Static))
        );
        assert!(!target_override.dependencies["sdl"].default_features());
    }

    #[test]
    fn bad_target_tables_are_rejected() {
        let mut manifest: Manifest =
            toml::from_str("[package]\nname = \"x\"\n[target.beos]\n").unwrap();
        assert!(manifest.resolve("linux").is_err());
        let mut manifest: Manifest =
            toml::from_str("[package]\nname = \"x\"\n[dependencies]\na = { path = \"a\" }\n[target.unix.dependencies]\na = { path = \"b\" }").unwrap();
        assert!(manifest.resolve("linux").is_err());
    }

    #[test]
    fn output_subdir_link_false_and_workspace_deps_validate() {
        assert_eq!(
            effective_output_subdir(Kind::Test, None).as_deref(),
            Some("tests")
        );
        assert_eq!(effective_output_subdir(Kind::Test, Some("")), None);
        assert_eq!(
            effective_output_subdir(Kind::Shared, Some("/plugins\\sub/")).as_deref(),
            Some("plugins/sub")
        );
        assert!(check_output_subdir("../bad").is_err());
        assert!(check_output_subdir("/abs").is_err());
        #[cfg(windows)]
        assert!(check_output_subdir("C:\\abs").is_err());

        let m: Manifest = toml::from_str(
            "[package]\nname = \"app\"\n[dependencies]\n\
             p = { workspace = true, link = false }\n\
             lib = { workspace = true, public = true }\n",
        )
        .unwrap();
        m.check().unwrap();
        assert!(m.dependencies["p"].is_unlinked());
        assert!(m.dependencies["p"].workspace);
        assert!(!m.dependencies["lib"].is_unlinked());

        // `link = false` + `public = true` is rejected.
        let bad_pub: Manifest = toml::from_str(
            "[package]\nname = \"app\"\n[dependencies]\n\
             p = { workspace = true, link = false, public = true }\n",
        )
        .unwrap();
        assert!(bad_pub.check().is_err());

        // `link = true` and `workspace = true` + `path` are rejected.
        let bad_bool: Manifest = toml::from_str(
            "[package]\nname = \"app\"\n[dependencies]\np = { path = \"../p\", link = true }\n",
        )
        .unwrap();
        assert!(bad_bool.check().is_err());
        let bad_combo: Manifest = toml::from_str(
            "[package]\nname = \"app\"\n[dependencies]\np = { workspace = true, path = \"../p\" }\n",
        )
        .unwrap();
        assert!(bad_combo.check().is_err());

        let ws_def: WorkspaceDef = toml::from_str(
            "members = [\"app\"]\n[dependencies]\nember = { path = \"../ember/ember\" }\n",
        )
        .unwrap();
        ws_def.check().unwrap();
        let bad_ws_def: WorkspaceDef = toml::from_str(
            "members = [\"app\"]\n[dependencies]\nember = { path = \"../ember\", version = \"1\" }\n",
        )
        .unwrap();
        assert!(bad_ws_def.check().is_err());
    }
}
