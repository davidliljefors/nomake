use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::{self, Crt, Kind, Os};
use crate::Result;

mod emscripten;
mod flags;

use flags::*;

/// How a built target is executed by `nomake run` or `nomake test`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Launch {
    Native(PathBuf),
    Node(PathBuf),
    Unsupported { artifact: PathBuf, reason: String },
}

impl Launch {
    pub fn command(&self) -> Result<Command> {
        match self {
            Launch::Native(exe) => Ok(Command::new(exe)),
            Launch::Node(js) => {
                let mut command = Command::new("node");
                command.arg(js);
                Ok(command)
            }
            Launch::Unsupported { artifact, reason } => {
                bail!("{} cannot be run directly ({reason})", artifact.display())
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Family {
    Gcc,
    Clang,
    Msvc,
    ClangCl,
    Emscripten,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch {
    X64,
    X86,
    Arm64,
    Wasm32,
}

impl Arch {
    pub fn parse(text: &str) -> Option<Arch> {
        match text.to_lowercase().as_str() {
            "x64" | "x86_64" | "amd64" => Some(Arch::X64),
            "x86" | "i686" | "i386" | "win32" => Some(Arch::X86),
            "arm64" | "aarch64" => Some(Arch::Arm64),
            "wasm32" | "wasm" => Some(Arch::Wasm32),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Arch::X64 => "x64",
            Arch::X86 => "x86",
            Arch::Arm64 => "arm64",
            Arch::Wasm32 => "wasm32",
        }
    }

    pub fn host() -> Arch {
        let reported = if cfg!(windows) {
            std::env::var("PROCESSOR_ARCHITEW6432")
                .or_else(|_| std::env::var("PROCESSOR_ARCHITECTURE"))
                .unwrap_or_default()
        } else {
            std::env::consts::ARCH.to_string()
        };
        Arch::parse(&reported).unwrap_or(Arch::X64)
    }

    /// The OS this architecture is built for: wasm32 is Emscripten, the rest run on the host.
    pub fn os(self) -> Os {
        match self {
            Arch::Wasm32 => Os::Emscripten,
            _ => Os::host(),
        }
    }

    fn triple(self, os: Os) -> String {
        let cpu = match self {
            Arch::X64 => "x86_64",
            Arch::X86 => "i686",
            Arch::Arm64 if os == Os::MacOs => "arm64",
            Arch::Arm64 => "aarch64",
            Arch::Wasm32 => "wasm32",
        };
        match os {
            Os::Windows => format!("{cpu}-pc-windows-msvc"),
            Os::MacOs => format!("{cpu}-apple-darwin"),
            Os::Linux | Os::Unix => format!("{cpu}-unknown-linux-gnu"),
            Os::Emscripten => "wasm32-unknown-emscripten".into(),
        }
    }

    fn vcvars_arg(self, host: Arch) -> String {
        if self == host {
            self.name().to_string()
        } else {
            format!("{}_{}", host.name(), self.name())
        }
    }

    fn vs_component(self) -> &'static str {
        match self {
            Arch::Arm64 => "Microsoft.VisualStudio.Component.VC.Tools.ARM64",
            Arch::X64 | Arch::X86 | Arch::Wasm32 => {
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64"
            }
        }
    }
}

/// The real linker, run without the compiler driver; the driver only adds start-up cost and paths we can capture once.
#[derive(Clone, Serialize, Deserialize)]
pub struct Linker {
    pub program: PathBuf,
    pub(crate) prefix: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Toolchain {
    pub family: Family,
    pub os: Os,
    /// Compiler and linker flags that select the target; empty when the tool's default already matches.
    target_args: Vec<String>,
    pub cxx: PathBuf,
    pub ar: PathBuf,
    /// Windows resource compiler (`llvm-rc`, `rc`, or `windres`), when available.
    pub rc: Option<PathBuf>,
    /// Set on Windows, where links go straight to link.exe / lld-link.
    pub linker: Option<Linker>,
    /// Extra environment for every spawned tool (the vcvars environment when not in a developer prompt).
    pub env: Vec<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum SourceLang {
    C,
    Cxx,
    ObjC,
    ObjCxx,
}

impl SourceLang {
    pub fn from_path(path: &Path) -> Self {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("c") => Self::C,
            Some(ext) if ext.eq_ignore_ascii_case("m") => Self::ObjC,
            Some(ext) if ext.eq_ignore_ascii_case("mm") => Self::ObjCxx,
            _ => Self::Cxx,
        }
    }
}

pub struct CompileSpec<'a> {
    pub src: &'a Path,
    pub obj: &'a Path,
    pub depfile: &'a Path,
    pub lang: SourceLang,
    pub std: &'a str,
    pub includes: &'a [PathBuf],
    pub defines: &'a [String],
    pub flags: &'a [String],
    pub release: bool,
    pub crt: Crt,
    pub pch: Pch<'a>,
}

#[derive(Clone, Copy)]
pub enum Pch<'a> {
    None,
    /// Precompile the header `name` into `file`.
    Build {
        name: &'a str,
        file: &'a Path,
    },
    Use {
        name: &'a str,
        file: &'a Path,
    },
}

pub struct LinkSpec<'a> {
    pub kind: Kind,
    pub out: &'a Path,
    pub objs: &'a [PathBuf],
    pub obj_groups: &'a [&'a [PathBuf]],
    pub libs: &'a [PathBuf],
    pub sys_libs: &'a [String],
    pub flags: &'a [String],
    pub release: bool,
    pub crt: Crt,
    pub subsystem: Option<&'a str>,
}

fn coff_suppresses_default_pdb(link_flags: &[String]) -> bool {
    link_flags.iter().any(|flag| {
        let lower = flag.to_ascii_lowercase();
        let trimmed = lower.trim_start_matches(['/', '-']);
        trimmed == "debug:none" || trimmed.starts_with("pdb:")
    })
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn family_of(cxx: &str) -> Family {
    let stem = Path::new(cxx)
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    if stem == "em++" || stem == "emcc" {
        Family::Emscripten
    } else if stem.contains("clang-cl") {
        Family::ClangCl
    } else if stem == "cl" {
        Family::Msvc
    } else if stem.contains("clang") {
        Family::Clang
    } else {
        Family::Gcc
    }
}

pub(super) fn which(name: &str, path_var: &OsStr) -> Option<PathBuf> {
    let direct = Path::new(name);
    if direct.components().count() > 1 {
        return crate::track::is_file(direct).then(|| direct.to_path_buf());
    }
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".bat"]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(path_var) {
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if crate::track::is_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Environment of the MSVC developer prompt for `arch`, built by running vcvarsall.
#[cfg(windows)]
fn vcvars_env(arch: Arch) -> Result<Vec<(String, String)>> {
    use std::os::windows::process::CommandExt;

    let program_files = std::env::var("ProgramFiles(x86)")?;
    let vswhere = Path::new(&program_files).join(r"Microsoft Visual Studio\Installer\vswhere.exe");
    let output = Command::new(vswhere)
        .args([
            "-latest",
            "-products",
            "*",
            "-requires",
            arch.vs_component(),
            "-property",
            "installationPath",
        ])
        .output()?;
    let install = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if install.is_empty() {
        bail!("Visual Studio C++ tools for {} not found", arch.name());
    }
    let vcvarsall = Path::new(&install).join(r"VC\Auxiliary\Build\vcvarsall.bat");
    let output = Command::new("cmd")
        .raw_arg(format!(
            "/d /s /c \"\"{}\" {} >nul && set\"",
            vcvarsall.display(),
            arch.vcvars_arg(Arch::host())
        ))
        .env_remove("VSCMD_VER")
        .env_remove("VSCMD_ARG_HOST_ARCH")
        .env_remove("VSCMD_ARG_TGT_ARCH")
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect())
}

#[cfg(not(windows))]
fn vcvars_env(_arch: Arch) -> Result<Vec<(String, String)>> {
    bail!("MSVC is only available on Windows")
}

/// vcvarsall takes seconds, so the variables it changes are cached until an include or lib directory they name disappears.
fn cached_vcvars(arch: Arch, cache: &Path) -> Result<Vec<(String, String)>> {
    let file = cache.join(format!(".nomake_vcvars_{}", arch.name()));
    if let Ok(text) = crate::track::read_to_string(&file) {
        let env: Vec<(String, String)> = text
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        let dirs_exist = env
            .iter()
            .filter(|(key, _)| {
                key.eq_ignore_ascii_case("include") || key.eq_ignore_ascii_case("lib")
            })
            .flat_map(|(_, value)| value.split(';'))
            .filter(|dir| !dir.is_empty())
            .all(|dir| crate::track::is_dir(Path::new(dir)));
        if dirs_exist {
            return Ok(env);
        }
    }
    let mut env = vcvars_env(arch)?;
    env.retain(|(key, value)| std::env::var(key).ok().as_deref() != Some(value.as_str()));
    fs::create_dir_all(cache)?;
    fs::write(
        &file,
        env.iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect::<String>(),
    )?;
    crate::track::refresh(&file);
    Ok(env)
}

/// Whether the current shell is already a developer prompt for `arch`.
fn ambient_env_matches(arch: Arch) -> bool {
    if std::env::var_os("INCLUDE").is_none() {
        return false;
    }
    std::env::var("VSCMD_ARG_TGT_ARCH")
        .map_or(true, |target| target.eq_ignore_ascii_case(arch.name()))
}

/// Quoted, backslash-escaped words as printed by `clang -###`.
fn quoted_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '"' {
            continue;
        }
        let mut word = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => word.push(chars.next().unwrap()),
                '"' => break,
                ch => word.push(ch),
            }
        }
        words.push(word);
    }
    words
}

/// The lld-link command line clang would run (default libs, library paths), minus inputs and output.
/// Probing costs a process, so the answer is cached in `cache` until the compiler or a library path changes.
fn driver_linker(
    family: Family,
    cxx: &Path,
    target_args: &[String],
    arch: Arch,
    cache: &Path,
) -> Result<Linker> {
    let key = format!("{}|{:?}", cxx.display(), fs::metadata(cxx)?.modified()?);
    let file = cache.join(format!(
        ".nomake_linker_{}_{}",
        cxx.file_stem().unwrap().to_string_lossy(),
        arch.name()
    ));
    if let Ok(text) = crate::track::read_to_string(&file) {
        let mut lines = text.lines();
        if lines.next() == Some(key.as_str()) {
            let words: Vec<String> = lines.map(String::from).collect();
            if words
                .iter()
                .filter_map(|word| word.strip_prefix("-libpath:"))
                .all(|dir| crate::track::is_dir(Path::new(dir)))
            {
                return Ok(Linker {
                    program: PathBuf::from(&words[0]),
                    prefix: words[1..].to_vec(),
                });
            }
        }
    }
    fs::create_dir_all(cache)?;
    fs::write(cache.join("probe.o"), "")?;
    let mut command = Command::new(cxx);
    command
        .current_dir(cache)
        .args(target_args)
        .args(["-fuse-ld=lld", "-###", "probe.o"]);
    command.arg(if family == Family::ClangCl {
        "/Feprobe.exe"
    } else {
        "-oprobe.exe"
    });
    let output = command.output()?;
    let text = String::from_utf8_lossy(&output.stderr);
    let Some(line) = text.lines().rev().find(|line| line.contains("lld-link")) else {
        bail!("lld-link not found in `{} -###`", cxx.display());
    };
    let words: Vec<String> = quoted_words(line)
        .into_iter()
        .filter(|word| !word.starts_with("-out:") && word != "probe.o")
        .collect();
    fs::write(&file, format!("{key}\n{}\n", words.join("\n")))?;
    crate::track::refresh(&file);
    Ok(Linker {
        program: PathBuf::from(&words[0]),
        prefix: words[1..].to_vec(),
    })
}

/// Flags that make the compiler target `arch`, or none when its default already does.
fn target_args_for(family: Family, arch: Arch, os: Os) -> Result<Vec<String>> {
    let host = Arch::host();
    match family {
        Family::Msvc | Family::Emscripten => Ok(Vec::new()),
        Family::ClangCl if os == Os::Windows || arch != host => {
            Ok(vec![format!("--target={}", arch.triple(os))])
        }
        Family::Clang if arch != host => Ok(vec![format!("--target={}", arch.triple(os))]),
        Family::Clang | Family::ClangCl => Ok(Vec::new()),
        Family::Gcc if arch == host => Ok(Vec::new()),
        Family::Gcc if arch == Arch::X86 && host == Arch::X64 => Ok(vec!["-m32".into()]),
        Family::Gcc => bail!(
            "g++ cannot target {} (set CXX or [toolchain] cxx to a cross compiler)",
            arch.name()
        ),
    }
}

impl Toolchain {
    /// Order: `CXX` env var, `[toolchain] cxx`, then the target's default (clang++, cl, g++ / clang++, g++, c++ / em++).
    /// `cache` is a writable directory for probe results that outlive one build.
    pub fn detect(cfg: &config::Toolchain, arch: Arch, cache: &Path) -> Result<Toolchain> {
        Self::detect_inner(cfg, arch, cache, false)
    }

    /// Detects a native compiler on the host for building `[[generate]]` tools during cross-builds.
    pub fn detect_host(cfg: &config::Toolchain, cache: &Path) -> Result<Toolchain> {
        Self::detect_inner(cfg, Arch::host(), cache, true)
    }

    fn detect_inner(
        cfg: &config::Toolchain,
        arch: Arch,
        cache: &Path,
        ignore_wasm_env: bool,
    ) -> Result<Toolchain> {
        let os = arch.os();
        let host_path = std::env::var_os("PATH").unwrap_or_default();
        let env_cxx = std::env::var("CXX").ok().filter(|name| {
            !ignore_wasm_env
                || (family_of(name) != Family::Emscripten
                    && !emscripten::is_wrapper(name, &host_path))
        });
        // A native compiler in CXX / cxx must not break `-a wasm32`: ignore it unless it is Emscripten's.
        let requested = env_cxx.or_else(|| cfg.cxx.clone()).filter(|name| {
            os != Os::Emscripten
                || family_of(name) == Family::Emscripten
                || emscripten::is_wrapper(name, &host_path)
        });
        let defaults: &[&str] = match os {
            Os::Emscripten => &["em++"],
            Os::Windows => &["clang++", "cl", "g++"],
            _ => &["clang++", "g++", "c++"],
        };
        let requested_none = requested.is_none();
        let candidates: Vec<String> = match requested {
            Some(name) => vec![name],
            None => defaults.iter().map(|&name| name.to_string()).collect(),
        };
        for candidate in &candidates {
            let family = if os == Os::Emscripten {
                Family::Emscripten
            } else {
                family_of(candidate)
            };
            if (family == Family::Emscripten) != (os == Os::Emscripten) {
                bail!(
                    "{candidate} does not match -a {} (em++ targets wasm32 only)",
                    arch.name()
                );
            }
            let mut env = Vec::new();
            let mut path_var = std::env::var_os("PATH").unwrap_or_default();
            if family == Family::Emscripten
                && requested_none
                && which(candidate, &path_var).is_none()
            {
                env = emscripten::provision()?;
                path_var = env
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("path"))
                    .map(|(_, value)| value.into())
                    .unwrap_or(path_var);
            }
            if matches!(family, Family::Msvc | Family::ClangCl) && !ambient_env_matches(arch) {
                let Ok(vcvars) = cached_vcvars(arch, cache) else {
                    continue;
                };
                path_var = vcvars
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("path"))
                    .map(|(_, value)| value.into())
                    .unwrap_or_default();
                env = vcvars;
            }
            let Some(cxx) = which(candidate, &path_var) else {
                continue;
            };
            let ar_names: Vec<&str> = match (&cfg.ar, family) {
                (Some(name), _) => vec![name.as_str()],
                (None, Family::Gcc) => vec!["ar"],
                (None, Family::Clang) => vec!["llvm-ar", "ar"],
                (None, Family::Msvc) => vec!["lib"],
                (None, Family::ClangCl) => vec!["llvm-lib", "lib"],
                (None, Family::Emscripten) => vec!["emar"],
            };
            let Some(ar) = ar_names.iter().find_map(|name| which(name, &path_var)) else {
                bail!("no archiver found (tried {})", ar_names.join(", "));
            };
            let rc = if os == Os::Windows {
                let rc_names: &[&str] = match family {
                    Family::Msvc => &["rc", "llvm-rc"],
                    Family::Gcc => &["windres", "llvm-rc", "rc"],
                    _ => &["llvm-rc", "rc"],
                };
                rc_names.iter().find_map(|name| which(name, &path_var))
            } else {
                None
            };
            let target_args = target_args_for(family, arch, os)?;
            let linker = match family {
                Family::Msvc => Some(Linker {
                    program: cxx.with_file_name("link.exe"),
                    prefix: vec!["/nologo".into()],
                }),
                Family::Clang | Family::ClangCl if os == Os::Windows => {
                    Some(driver_linker(family, &cxx, &target_args, arch, cache)?)
                }
                _ => None,
            };
            crate::track::note(&cxx);
            crate::track::note(&ar);
            if let Some(rc) = &rc {
                crate::track::note(rc);
            }
            if let Some(linker) = &linker {
                crate::track::note(&linker.program);
            }
            return Ok(Toolchain {
                family,
                os,
                target_args,
                cxx,
                ar,
                rc,
                linker,
                env,
            });
        }
        bail!("no C++ compiler found (tried {})", candidates.join(", "))
    }

    #[cfg(test)]
    pub fn for_tests(family: Family) -> Toolchain {
        let os = if family == Family::Emscripten {
            Os::Emscripten
        } else {
            Os::host()
        };
        Toolchain::for_tests_on(family, os)
    }

    #[cfg(test)]
    pub fn for_tests_on(family: Family, os: Os) -> Toolchain {
        Toolchain {
            family,
            os,
            target_args: Vec::new(),
            cxx: "cxx".into(),
            ar: "ar".into(),
            rc: (os == Os::Windows).then(|| "llvm-rc".into()),
            linker: None,
            env: Vec::new(),
        }
    }

    pub fn msvc_style(&self) -> bool {
        matches!(self.family, Family::Msvc | Family::ClangCl)
    }

    /// Lowercased INCLUDE directories; headers under them are not tracked as dependencies.
    pub fn system_includes(&self) -> Vec<String> {
        let include = self
            .env
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("include"))
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var("INCLUDE").ok())
            .unwrap_or_default();
        include
            .split(';')
            .filter(|dir| !dir.is_empty())
            .map(|dir| dir.trim_end_matches(['\\', '/']).to_lowercase())
            .collect()
    }

    pub fn link_program(&self) -> &Path {
        self.linker
            .as_ref()
            .map_or(&self.cxx, |linker| &linker.program)
    }

    /// True when the active linker is `lld-link` and supports `/start-lib ... /end-lib` lazy object groups.
    pub fn supports_start_lib(&self) -> bool {
        self.linker.as_ref().is_some_and(|linker| {
            linker
                .program
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy().to_ascii_lowercase().contains("lld-link"))
        })
    }

    /// (file to produce, file other packages link against)
    pub fn artifact(&self, kind: Kind, name: &str) -> Result<(String, String)> {
        if self.os == Os::Emscripten {
            return emscripten::artifact(kind, name);
        }
        let coff = self.os == Os::Windows && self.family != Family::Gcc;
        Ok(match kind {
            Kind::Executable | Kind::Test => {
                let file = match self.os {
                    Os::Windows => format!("{name}.exe"),
                    _ => name.to_string(),
                };
                (file.clone(), file)
            }
            Kind::Static => {
                let file = if coff {
                    format!("{name}.lib")
                } else {
                    format!("lib{name}.a")
                };
                (file.clone(), file)
            }
            Kind::Shared => match self.os {
                Os::Windows => {
                    let dll = format!("{name}.dll");
                    let import_lib = if coff {
                        format!("{name}.lib")
                    } else {
                        dll.clone()
                    };
                    (dll, import_lib)
                }
                Os::MacOs => {
                    let file = format!("lib{name}.dylib");
                    (file.clone(), file)
                }
                Os::Linux | Os::Unix | Os::Emscripten => {
                    let file = format!("lib{name}.so");
                    (file.clone(), file)
                }
            },
        })
    }

    pub fn rebase_link_flags(
        &self,
        flags: &[String],
        pkg_dir: &Path,
        root_dir: &Path,
    ) -> Vec<String> {
        if self.family == Family::Emscripten {
            emscripten::rebase_link_flags(flags, pkg_dir, root_dir)
        } else {
            flags.to_vec()
        }
    }

    /// Files the link writes besides the primary artifact.
    pub fn side_outputs(&self, kind: Kind, name: &str, link_flags: &[String]) -> Vec<String> {
        if self.os == Os::Emscripten {
            emscripten::side_outputs(kind, name, link_flags)
        } else if self.linker.is_some()
            && kind != Kind::Static
            && !coff_suppresses_default_pdb(link_flags)
        {
            vec![format!("{name}.pdb")]
        } else {
            Vec::new()
        }
    }

    /// Host files read by linker flags (such as Emscripten `--embed-file` or `--js-library`).
    pub fn link_inputs(&self, flags: &[String], root_dir: &Path) -> Vec<PathBuf> {
        if self.family == Family::Emscripten {
            emscripten::link_inputs(flags, root_dir)
        } else {
            Vec::new()
        }
    }

    /// Adds nomake's full-page HTML template when an Emscripten executable sets no `--shell-file`.
    pub fn default_shell(
        &self,
        kind: Kind,
        flags: &mut Vec<String>,
        out_dir: &Path,
        root_dir: &Path,
    ) -> Result<()> {
        if self.os == Os::Emscripten {
            emscripten::push_default_shell(kind, flags, out_dir, root_dir)?;
        }
        Ok(())
    }

    pub fn launch(&self, kind: Kind, out: &Path, link_flags: &[String]) -> Option<Launch> {
        if self.os == Os::Emscripten {
            return emscripten::launch(kind, out, link_flags);
        }
        kind.is_program().then(|| Launch::Native(out.to_path_buf()))
    }

    pub(crate) fn compile_args_prefix(&self, spec: &CompileSpec, args: &mut Vec<String>) {
        let msvc = self.msvc_style();
        let dialect = if msvc { &MSVC_COMPILE } else { &GNU_COMPILE };
        args.extend(self.target_args.iter().cloned());
        flags::extend(args, dialect.always);
        match spec.lang {
            SourceLang::C => flags::extend(args, dialect.c_source),
            SourceLang::ObjC => flags::extend(args, dialect.objc_source),
            SourceLang::ObjCxx => {
                flags::extend(args, dialect.objcxx_source);
                dialect.std.push(args, spec.std);
            }
            SourceLang::Cxx => {
                if !msvc && matches!(spec.pch, Pch::Build { .. }) {
                    flags::extend(args, GNU_PCH_HEADER_LANG);
                }
                dialect.std.push(args, spec.std);
            }
        }
        match (spec.pch, msvc) {
            (Pch::None, _) | (Pch::Build { .. }, false) => {}
            (Pch::Build { name, file }, true) => {
                MSVC_PCH_CREATE.push(args, name);
                MSVC_PCH_FILE.push(args, path_string(file));
            }
            (Pch::Use { name, file }, true) => {
                MSVC_PCH_USE.push(args, name);
                MSVC_PCH_FORCE_INCLUDE.push(args, name);
                MSVC_PCH_FILE.push(args, path_string(file));
            }
            (Pch::Use { file, .. }, false) => GNU_PCH_USE.push(args, path_string(file)),
        }
        args.push(dialect.compile_only.into());
    }

    pub(crate) fn compile_args_file(
        &self,
        src: &Path,
        obj: &Path,
        depfile: &Path,
        args: &mut Vec<String>,
    ) {
        let msvc = self.msvc_style();
        let dialect = if msvc { &MSVC_COMPILE } else { &GNU_COMPILE };
        args.push(path_string(src));
        dialect.object.push(args, path_string(obj));
        if !msvc {
            flags::extend(args, GNU_DEPFILE_FLAGS);
            GNU_DEPFILE.push(args, path_string(depfile));
        }
    }

    pub(crate) fn compile_args_suffix(&self, spec: &CompileSpec, args: &mut Vec<String>) {
        let msvc = self.msvc_style();
        let dialect = if msvc { &MSVC_COMPILE } else { &GNU_COMPILE };
        flags::extend(
            args,
            if spec.release {
                dialect.release
            } else {
                dialect.debug
            },
        );
        let clang_windows = self.family == Family::Clang && self.os == Os::Windows;
        let table = if clang_windows {
            &CLANG_WINDOWS_CRT
        } else {
            &dialect.crt
        };
        flags::extend(args, table[crt_index(spec.crt, spec.release)]);
        if clang_windows && spec.release {
            flags::extend(args, CLANG_WINDOWS_RELEASE_DEBUG);
        }
        if self.family == Family::ClangCl || clang_windows {
            flags::extend(args, CODEVIEW_GHASH);
        }
        if !msvc && !matches!(self.os, Os::Windows | Os::Emscripten) {
            flags::extend(args, PIC);
        }
        for dir in spec.includes {
            dialect.include.push(args, path_string(dir));
        }
        for define in spec.defines {
            dialect.define.push(args, define.as_str());
        }
        args.extend(spec.flags.iter().cloned());
    }

    pub fn compile_args(&self, spec: &CompileSpec) -> Vec<String> {
        let mut args = Vec::new();
        self.compile_args_prefix(spec, &mut args);
        self.compile_args_file(spec.src, spec.obj, spec.depfile, &mut args);
        self.compile_args_suffix(spec, &mut args);
        args
    }

    pub fn rc_args(
        &self,
        src: &Path,
        out: &Path,
        includes: &[PathBuf],
        defines: &[String],
    ) -> Vec<String> {
        let is_windres = self.rc.as_ref().is_some_and(|p| {
            p.file_stem()
                .is_some_and(|s| s.to_string_lossy().to_ascii_lowercase().contains("windres"))
        });
        let mut args = Vec::new();
        if is_windres {
            for dir in includes {
                args.extend(["-I".into(), path_string(dir)]);
            }
            for define in defines {
                args.extend(["-D".into(), define.clone()]);
            }
            args.extend([
                "-O".into(),
                "coff".into(),
                "-i".into(),
                path_string(src),
                "-o".into(),
                path_string(out),
            ]);
        } else {
            for dir in includes {
                args.extend(["/I".into(), path_string(dir)]);
            }
            for define in defines {
                args.extend(["/D".into(), define.clone()]);
            }
            args.extend(["/FO".into(), path_string(out), path_string(src)]);
        }
        args
    }

    pub fn archive_args(&self, out: &Path, objs: &[PathBuf]) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        if self.msvc_style() {
            flags::extend(&mut args, MSVC_ARCHIVE);
            MSVC_ARCHIVE_OUT.push(&mut args, path_string(out));
        } else {
            args.push("rcs".into());
            args.push(path_string(out));
        }
        args.extend(objs.iter().map(|obj| path_string(obj)));
        args
    }

    pub fn link_args(&self, spec: &LinkSpec) -> Vec<String> {
        let dialect = if self.linker.is_some() {
            &COFF_LINK
        } else {
            &DRIVER_LINK
        };
        let mut args: Vec<String> = Vec::new();
        match &self.linker {
            // The objects carry the runtime they were compiled for.
            Some(linker) => args.extend(
                linker
                    .prefix
                    .iter()
                    .filter(|word| !flags::is_runtime_lib(word))
                    .cloned(),
            ),
            None => args.extend(self.target_args.iter().cloned()),
        }
        if spec.kind == Kind::Shared {
            flags::extend(&mut args, dialect.shared);
            if let Some(implib) = dialect.implib {
                implib.push(&mut args, path_string(&spec.out.with_extension("lib")));
            }
        }
        dialect.out.push(&mut args, path_string(spec.out));
        match (&self.linker, self.family) {
            (None, _) if !spec.release => args.push(DRIVER_DEBUG_LINK.into()),
            (None, _) => {}
            (Some(_), Family::Msvc) => {
                args.push(MSVC_DEBUG_LINK.into());
                if spec.release {
                    flags::extend(&mut args, COFF_RELEASE_LINK);
                }
            }
            (Some(_), _) => {
                args.push(LLD_DEBUG_LINK.into());
                if spec.release {
                    flags::extend(&mut args, COFF_RELEASE_LINK);
                }
            }
        }
        args.extend(spec.objs.iter().map(|obj| path_string(obj)));
        for &group in spec.obj_groups {
            if !group.is_empty() {
                args.push("/start-lib".into());
                args.extend(group.iter().map(|obj| path_string(obj)));
                args.push("/end-lib".into());
            }
        }
        let group_libs = self.linker.is_none()
            && matches!(self.os, Os::Linux | Os::Unix)
            && spec.libs.len() > 1;
        if group_libs {
            args.push("-Wl,--start-group".into());
        }
        args.extend(spec.libs.iter().map(|lib| path_string(lib)));
        if group_libs {
            args.push("-Wl,--end-group".into());
        }
        args.extend(spec.sys_libs.iter().map(|name| (dialect.sys_lib)(name)));
        if spec.crt == Crt::Static
            && spec.kind.is_program()
            && self.linker.is_none()
            && !matches!(self.os, Os::MacOs | Os::Emscripten)
        {
            flags::extend(&mut args, STATIC_LINK);
        }
        if let (Some(opt), Some(subsystem)) = (dialect.subsystem, spec.subsystem) {
            opt.push(&mut args, subsystem);
        }
        if self.family == Family::Emscripten {
            emscripten::push_link_defaults(&mut args, spec.flags, spec.release);
        }
        args.extend(spec.flags.iter().cloned());
        if self.linker.is_none() && self.os == Os::Linux {
            args.push(LINUX_RPATH_ORIGIN.into());
        }
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(family: Family, crt: Crt) -> String {
        let spec = CompileSpec {
            src: Path::new("a.c"),
            obj: Path::new("a.o"),
            depfile: Path::new("a.d"),
            lang: SourceLang::C,
            std: "20",
            includes: &[PathBuf::from("inc")],
            defines: &["X=1".to_string()],
            flags: &[],
            release: false,
            crt,
            pch: Pch::None,
        };
        Toolchain::for_tests(family).compile_args(&spec).join(" ")
    }

    #[test]
    fn source_lang_detects_extensions_and_emits_language_flags() {
        assert_eq!(SourceLang::from_path(Path::new("a.c")), SourceLang::C);
        assert_eq!(SourceLang::from_path(Path::new("a.m")), SourceLang::ObjC);
        assert_eq!(SourceLang::from_path(Path::new("a.mm")), SourceLang::ObjCxx);
        assert_eq!(SourceLang::from_path(Path::new("a.cpp")), SourceLang::Cxx);
        assert_eq!(SourceLang::from_path(Path::new("a.MM")), SourceLang::ObjCxx);

        let tc = Toolchain::for_tests_on(Family::Clang, Os::MacOs);
        let make = |src: &str, lang: SourceLang| {
            tc.compile_args(&CompileSpec {
                src: Path::new(src),
                obj: Path::new("a.o"),
                depfile: Path::new("a.d"),
                lang,
                std: "20",
                includes: &[],
                defines: &[],
                flags: &[],
                release: false,
                crt: Crt::Dynamic,
                pch: Pch::None,
            })
            .join(" ")
        };

        let objc = make("a.m", SourceLang::ObjC);
        assert!(objc.contains("-x objective-c") && !objc.contains("-std=c++"));

        let objcxx = make("a.mm", SourceLang::ObjCxx);
        assert!(objcxx.contains("-x objective-c++") && objcxx.contains("-std=c++20"));
    }

    fn link(linker: Option<Vec<&str>>, crt: Crt) -> String {
        let mut tc = Toolchain::for_tests(Family::Clang);
        tc.linker = linker.map(|prefix| Linker {
            program: "lld-link".into(),
            prefix: prefix.into_iter().map(String::from).collect(),
        });
        tc.link_args(&LinkSpec {
            kind: Kind::Executable,
            out: Path::new("a.exe"),
            objs: &[PathBuf::from("a.o")],
            obj_groups: &[],
            libs: &[],
            sys_libs: &["kernel32".to_string()],
            flags: &["/raw".to_string()],
            release: true,
            crt,
            subsystem: Some("console"),
        })
        .join(" ")
    }

    #[test]
    fn crt_mode_picks_the_runtime_flag() {
        let msvc = compile(Family::Msvc, Crt::Dynamic);
        assert!(msvc.contains("/MDd") && !msvc.contains("/MTd"));
        let msvc = compile(Family::Msvc, Crt::Static);
        assert!(msvc.contains("/MTd") && !msvc.contains("/MDd"));

        let gnu = compile(Family::Gcc, Crt::Dynamic);
        assert!(!gnu.contains("-ffreestanding") && gnu.contains("-MMD -MP -MF a.d"));
        assert!(gnu.contains("-Iinc") && gnu.contains("-DX=1") && gnu.contains("-o a.o"));
    }

    #[test]
    fn emscripten_skips_native_only_flags_and_tracks_side_outputs() {
        let compile = compile(Family::Emscripten, Crt::Static);
        assert!(!compile.contains("-fPIC") && !compile.contains("-fms-runtime-lib"));
        assert!(!compile.contains("codeview"));

        let tc = Toolchain::for_tests(Family::Emscripten);
        assert_eq!(tc.artifact(Kind::Executable, "app").unwrap().0, "app.html");
        assert_eq!(tc.artifact(Kind::Test, "suite").unwrap().0, "suite.js");
        assert_eq!(tc.artifact(Kind::Static, "lib").unwrap().0, "liblib.a");
        assert!(tc.artifact(Kind::Shared, "x").is_err());
        assert_eq!(
            tc.side_outputs(Kind::Executable, "x", &[]),
            ["x.js", "x.wasm"]
        );
        assert_eq!(tc.side_outputs(Kind::Test, "x", &[]), ["x.wasm"]);
        assert_eq!(
            tc.side_outputs(
                Kind::Executable,
                "x",
                &["--preload-file".into(), "assets".into()]
            ),
            ["x.js", "x.wasm", "x.data"]
        );
        assert!(tc
            .side_outputs(Kind::Executable, "x", &["-sSINGLE_FILE=1".into()])
            .is_empty());

        let link = tc.link_args(&LinkSpec {
            kind: Kind::Executable,
            out: Path::new("app.html"),
            objs: &[PathBuf::from("a.o")],
            obj_groups: &[],
            libs: &[],
            sys_libs: &[],
            flags: &[],
            release: true,
            crt: Crt::Static,
            subsystem: None,
        });
        assert!(link.contains(&"-sALLOW_MEMORY_GROWTH=1".to_string()));
        assert!(
            !link.contains(&"-static".to_string()) && !link.iter().any(|a| a.contains("rpath"))
        );

        let root = std::env::temp_dir().join(format!("nomake_rebase_{}", std::process::id()));
        let pkg = root.join("members/app");
        let rebased = tc.rebase_link_flags(
            &[
                "--embed-file".into(),
                "assets".into(),
                "--js-library=js/lib.js".into(),
            ],
            &pkg,
            &root,
        );
        assert_eq!(
            rebased,
            [
                "--embed-file",
                "members/app/assets@assets",
                "--js-library=members/app/js/lib.js"
            ]
        );
    }

    #[test]
    fn emscripten_link_inputs_track_directories_and_missing_files() {
        let dir = std::env::temp_dir().join(format!("nomake_link_inputs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets/nested")).unwrap();
        std::fs::write(dir.join("assets/nested/file.txt"), "").unwrap();
        let tc = Toolchain::for_tests(Family::Emscripten);
        let flags = ["--embed-file".into(), "assets".into()];
        let inputs = tc.link_inputs(&flags, &dir);
        assert!(inputs.contains(&dir.join("assets")));
        assert!(inputs.contains(&dir.join("assets/nested")));

        std::fs::remove_file(dir.join("assets/nested/file.txt")).unwrap();
        let inputs = tc.link_inputs(&flags, &dir);
        assert!(inputs.contains(&dir.join("assets/nested")));

        let missing = ["--embed-file=gone.txt".into()];
        assert!(tc
            .link_inputs(&missing, &dir)
            .contains(&dir.join("gone.txt")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn artifact_names_follow_the_target_not_the_host() {
        let name = |os, kind| {
            Toolchain::for_tests_on(Family::Clang, os)
                .artifact(kind, "x")
                .unwrap()
                .0
        };
        assert_eq!(name(Os::Windows, Kind::Executable), "x.exe");
        assert_eq!(name(Os::Linux, Kind::Executable), "x");
        assert_eq!(name(Os::Unix, Kind::Shared), "libx.so");
        assert_eq!(name(Os::MacOs, Kind::Shared), "libx.dylib");
        assert_eq!(name(Os::Windows, Kind::Shared), "x.dll");
        assert_eq!(name(Os::Windows, Kind::Static), "x.lib");
    }

    #[test]
    fn which_finds_older_emsdk_bat_shims() {
        let dir = std::env::temp_dir().join(format!("nomake_which_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("em++.bat"), "@echo off").unwrap();
        let path = std::env::join_paths([&dir]).unwrap();
        assert_eq!(which("em++", &path), Some(dir.join("em++.bat")));
        assert_eq!(which("emar", &path), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn link_leaves_the_runtime_to_the_objects() {
        let driver_prefix = || {
            Some(vec![
                "-defaultlib:libcmt",
                "-libpath:x",
                "-defaultlib:oldnames",
            ])
        };
        let coff = link(driver_prefix(), Crt::Dynamic);
        assert!(!coff.contains("libcmt") && coff.contains("-defaultlib:oldnames"));
        assert!(coff.contains("-libpath:x") && coff.contains("/SUBSYSTEM:console"));
        assert!(coff.contains("kernel32.lib") && !coff.contains("NODEFAULTLIB"));
        assert!(
            coff.ends_with("/raw"),
            "user flags come last so they can override"
        );

        let gnu = link(None, Crt::Dynamic);
        assert!(!gnu.contains("-static") && !gnu.contains("-nostdlib"));
        if !cfg!(target_os = "macos") {
            assert!(link(None, Crt::Static).contains("-static"));
        }
    }

    #[test]
    fn windows_release_emits_pdb_flags_and_side_output() {
        let release_compile = |family, os| {
            Toolchain::for_tests_on(family, os)
                .compile_args(&CompileSpec {
                    src: Path::new("a.cpp"),
                    obj: Path::new("a.o"),
                    depfile: Path::new("a.d"),
                    lang: SourceLang::Cxx,
                    std: "20",
                    includes: &[],
                    defines: &[],
                    flags: &[],
                    release: true,
                    crt: Crt::Dynamic,
                    pch: Pch::None,
                })
                .join(" ")
        };

        let msvc_c = release_compile(Family::Msvc, Os::Windows);
        assert!(msvc_c.contains("/O2") && msvc_c.contains("/Z7"));
        assert!(!msvc_c.contains("-gcodeview-ghash"));

        let clang_cl_c = release_compile(Family::ClangCl, Os::Windows);
        assert!(clang_cl_c.contains("/O2") && clang_cl_c.contains("/Z7"));
        assert!(clang_cl_c.contains("-gcodeview-ghash"));

        let clang_win_c = release_compile(Family::Clang, Os::Windows);
        assert!(clang_win_c.contains("-O2") && clang_win_c.contains("-g"));
        assert!(clang_win_c.contains("-gcodeview-ghash"));

        let clang_linux_c = release_compile(Family::Clang, Os::Linux);
        assert!(clang_linux_c.contains("-O2") && !clang_linux_c.contains(" -g"));

        let release_link = |family, with_linker| {
            let mut tc = Toolchain::for_tests_on(family, Os::Windows);
            if with_linker {
                tc.linker = Some(Linker {
                    program: "link".into(),
                    prefix: Vec::new(),
                });
            }
            let args = tc
                .link_args(&LinkSpec {
                    kind: Kind::Executable,
                    out: Path::new("app.exe"),
                    objs: &[PathBuf::from("a.o")],
                    obj_groups: &[],
                    libs: &[],
                    sys_libs: &[],
                    flags: &[],
                    release: true,
                    crt: Crt::Dynamic,
                    subsystem: None,
                })
                .join(" ");
            (tc, args)
        };

        let (msvc_tc, msvc_l) = release_link(Family::Msvc, true);
        assert!(
            msvc_l.contains("/DEBUG") && msvc_l.contains("/OPT:REF") && msvc_l.contains("/OPT:ICF"),
            "{msvc_l}"
        );
        assert_eq!(
            msvc_tc.side_outputs(Kind::Executable, "app", &[]),
            ["app.pdb"]
        );
        assert_eq!(msvc_tc.side_outputs(Kind::Shared, "lib", &[]), ["lib.pdb"]);
        assert!(msvc_tc.side_outputs(Kind::Static, "lib", &[]).is_empty());
        assert!(msvc_tc
            .side_outputs(Kind::Executable, "app", &["/DEBUG:NONE".into()])
            .is_empty());
        assert!(msvc_tc
            .side_outputs(Kind::Executable, "app", &["-pdb:custom.pdb".into()])
            .is_empty());

        let (_, lld_l) = release_link(Family::Clang, true);
        assert!(
            lld_l.contains("/DEBUG:GHASH")
                && lld_l.contains("/OPT:REF")
                && lld_l.contains("/OPT:ICF"),
            "{lld_l}"
        );

        let (_, driver_l) = release_link(Family::Gcc, false);
        assert!(!driver_l.contains("-g"), "{driver_l}");
    }
}
