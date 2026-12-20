//! End-to-end tests: the real `nomake` binary against small projects. The wasm ones use a fake em++/emar
//! (a `.bat` on Windows, a script elsewhere) in a folder with a space in its name, so they need no emsdk.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let root = std::env::temp_dir().join(format!("nomake e2e {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Sandbox { root }
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Pretends `file` was last edited `seconds` ago, so that an edit made now is newer than any build.
    fn age(&self, file: &str, seconds: u64) {
        let path = self.root.join(file);
        let when = SystemTime::now() - Duration::from_secs(seconds);
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// Runs nomake in `dir` (relative to the sandbox) with the fake emsdk first on the PATH.
    fn nomake(&self, dir: &str, args: &[&str], cxx: Option<&str>) -> Output {
        let mut path = vec![self.root.join("fake tools")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut command = Command::new(env!("CARGO_BIN_EXE_nomake"));
        command
            .args(args)
            .current_dir(self.root.join(dir))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("NOMAKE_HOME", self.root.join("home"))
            .env_remove("CXX");
        if self.root.join("registry").is_dir() {
            command.env("NOMAKE_REGISTRY", self.root.join("registry"));
        }
        if let Some(cxx) = cxx {
            command.env("CXX", cxx);
        }
        command.output().unwrap()
    }

    fn fake_emsdk(&self) {
        let (ext, em, emar) = if cfg!(windows) {
            (".bat", FAKE_EM_BAT, FAKE_EMAR_BAT)
        } else {
            ("", FAKE_EM_SH, FAKE_EMAR_SH)
        };
        for (name, text) in [("em++", em), ("emar", emar)] {
            let file = format!("{name}{ext}");
            self.write(&format!("fake tools/{file}"), text);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let path = self.root.join("fake tools").join(&file);
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    /// Commands the fake tools were asked to run.
    fn log(&self) -> String {
        fs::read_to_string(self.root.join("fake tools/log.txt")).unwrap_or_default()
    }

    fn links(&self, output: &str) -> usize {
        self.log()
            .lines()
            .filter(|line| line.contains(output))
            .count()
    }

    fn exists(&self, file: &str) -> bool {
        self.root.join(file).exists()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const FAKE_EM_BAT: &str = "@echo off\r\n\
echo %*>>\"%~dp0log.txt\"\r\n\
if \"%~1\"==\"--version\" goto version\r\n\
set \"out=\"\r\n\
set \"single=\"\r\n\
:loop\r\n\
if \"%~1\"==\"\" goto done\r\n\
if \"%~1\"==\"-o\" set \"out=%~2\"\r\n\
if /i \"%~1\"==\"-sSINGLE_FILE=1\" set \"single=1\"\r\n\
shift\r\n\
goto loop\r\n\
:done\r\n\
if \"%out%\"==\"\" exit /b 0\r\n\
echo fake>\"%out%\"\r\n\
if /i \"%out:~-3%\"==\".js\" echo fake>\"%out:~0,-3%.wasm\"\r\n\
if /i \"%out:~-3%\"==\".js\" echo process.exit(0^);>\"%out%\"\r\n\
if /i \"%out:~-5%\"==\".html\" if not defined single echo process.exit(0^);>\"%out:~0,-5%.js\"\r\n\
if /i \"%out:~-5%\"==\".html\" echo fake>\"%out:~0,-5%.wasm\"\r\n\
exit /b 0\r\n\
:version\r\n\
echo emcc (Emscripten gcc/clang-like replacement) 3.1.0\r\n\
exit /b 0\r\n";

const FAKE_EMAR_BAT: &str = "@echo off\r\n\
echo emar %*>>\"%~dp0log.txt\"\r\n\
echo fake>\"%~2\"\r\n";

const FAKE_EM_SH: &str = "#!/bin/sh\n\
echo \"$@\" >> \"$(dirname \"$0\")/log.txt\"\n\
if [ \"$1\" = --version ]; then echo 'emcc (Emscripten) 3.1.0'; exit 0; fi\n\
out=\n\
single=0\n\
while [ $# -gt 0 ]; do\n\
  [ \"$1\" = -o ] && out=$2\n\
  [ \"$1\" = -sSINGLE_FILE=1 ] && single=1\n\
  shift\n\
done\n\
[ -n \"$out\" ] || exit 0\n\
echo fake > \"$out\"\n\
case \"$out\" in *.js) echo fake > \"${out%.js}.wasm\"; echo 'process.exit(0);' > \"$out\";; *.html) [ \"$single\" = 1 ] || echo 'process.exit(0);' > \"${out%.html}.js\"; echo fake > \"${out%.html}.wasm\";; esac\n";

const FAKE_EMAR_SH: &str = "#!/bin/sh\n\
echo emar \"$@\" >> \"$(dirname \"$0\")/log.txt\"\n\
echo fake > \"$2\"\n";

fn wasm_project(sandbox: &Sandbox, dir: &str, link_flags: &str) {
    sandbox.fake_emsdk();
    sandbox.write(
        &format!("{dir}/nomake.toml"),
        &format!(
            "[package]\nname = \"app\"\ntype = \"executable\"\n\
             [target.emscripten.build]\nlink_flags = {link_flags}\n"
        ),
    );
    sandbox.write(&format!("{dir}/src/main.cpp"), "int main() {}\n");
    sandbox.write(&format!("{dir}/assets/nested/a.txt"), "a");
    sandbox.write(&format!("{dir}/shell.html"), "<html></html>");
    sandbox.age(&format!("{dir}/assets/nested/a.txt"), 100);
    sandbox.age(&format!("{dir}/shell.html"), 100);
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn native_example_builds_and_runs() {
    let sandbox = Sandbox::new("native");
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hello");
    sandbox.write(
        "hello/nomake.toml",
        &fs::read_to_string(example.join("nomake.toml")).unwrap(),
    );
    sandbox.write(
        "hello/src/main.cpp",
        &fs::read_to_string(example.join("src/main.cpp")).unwrap(),
    );
    let build = sandbox.nomake("hello", &["build"], None);
    if text(&build).contains("no C++ compiler found") {
        return;
    }
    assert!(build.status.success(), "{}", text(&build));
    let run = sandbox.nomake("hello", &["run"], None);
    assert!(run.status.success(), "{}", text(&run));
}

#[test]
fn test_packages_get_a_runner_with_filtering_and_crash_isolation() {
    let sandbox = Sandbox::new("runner");
    sandbox.write(
        "suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n",
    );
    sandbox.write(
        "suite/src/a.c",
        "#include <nomake/tests.h>\n\
         TEST(passes) { TEST_CHECK(1 + 1 == 2); }\n\
         TEST(skips) { TEST_SKIP(\"later\"); }\n",
    );
    sandbox.write(
        "suite/src/b.cpp",
        "#include <nomake/tests.h>\nTEST(cpp_passes) { TEST_CHECK(true); }\n",
    );
    let pass = sandbox.nomake("suite", &["test"], None);
    if text(&pass).contains("no C++ compiler found") {
        return;
    }
    assert!(pass.status.success(), "{}", text(&pass));
    assert!(text(&pass).contains("2 passed, 0 failed, 1 skipped"));

    sandbox.write(
        "suite/src/c.c",
        "#include <nomake/tests.h>\n\
         TEST(soft) { TEST_CHECK_MSG(1 == 2, \"got %d\", 7); }\n\
         TEST(crash) { volatile int *p = 0; *p = 1; }\n",
    );
    let fail = sandbox.nomake("suite", &["test"], None);
    assert!(!fail.status.success());
    let out = text(&fail);
    assert!(out.contains("FAIL soft: 1 == 2 (got 7)"), "{out}");
    assert!(out.contains("CRASH crash"), "{out}");
    assert!(out.contains("2 passed, 2 failed, 1 skipped"), "{out}");

    let filtered = sandbox.nomake("suite", &["test", "--", "--filter", "*passes"], None);
    assert!(filtered.status.success(), "{}", text(&filtered));
    assert!(text(&filtered).contains("2 passed, 0 failed, 0 skipped"));
}

#[test]
fn wasm_builds_through_a_shim_in_a_path_with_spaces_and_ignores_a_native_cxx() {
    let sandbox = Sandbox::new("shim");
    wasm_project(&sandbox, "app", "[]");
    // A native CXX must not hijack -a wasm32; the shim identifies itself as Emscripten.
    let build = sandbox.nomake("app", &["build", "-a", "wasm32"], Some("clang++"));
    assert!(build.status.success(), "{}", text(&build));
    assert!(sandbox.exists("app/build/wasm32-debug/app.html"));
    assert!(sandbox.exists("app/build/wasm32-debug/app.js"));
    assert!(sandbox.exists("app/build/wasm32-debug/app.wasm"));
    assert!(sandbox.log().contains("-c"), "the shim compiled");
    assert!(
        sandbox.log().contains("--shell-file")
            && sandbox.exists("app/build/wasm32-debug/shell.html"),
        "executables get nomake's full-page shell by default"
    );
    let clean = sandbox.nomake("app", &["clean", "-a", "wasm32"], None);
    assert!(clean.status.success(), "{}", text(&clean));
    assert!(!sandbox.exists("app/build/wasm32-debug"));
}

#[test]
fn wasm_relinks_when_a_file_named_by_a_link_flag_changes() {
    let sandbox = Sandbox::new("relink");
    wasm_project(
        &sandbox,
        "app",
        r#"["--embed-file", "assets", "--shell-file", "shell.html"]"#,
    );
    let build = |sandbox: &Sandbox| {
        let output = sandbox.nomake("app", &["build", "-a", "wasm32"], None);
        assert!(output.status.success(), "{}", text(&output));
    };
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 1);
    assert!(
        !sandbox.exists("app/build/wasm32-debug/shell.html"),
        "a user --shell-file replaces the default"
    );
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 1, "nothing changed");

    sandbox.write("app/assets/nested/a.txt", "changed");
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 2, "an embedded file changed");

    sandbox.write("app/shell.html", "<html>changed</html>");
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 3, "the shell changed");
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 3);

    fs::remove_file(sandbox.root.join("app/assets/nested/a.txt")).unwrap();
    build(&sandbox);
    assert_eq!(
        sandbox.links("app.html"),
        4,
        "a nested embedded file was removed"
    );
    sandbox.write("app/assets/nested/new.txt", "new");
    build(&sandbox);
    assert_eq!(
        sandbox.links("app.html"),
        5,
        "a nested embedded file was added"
    );
}

#[test]
fn single_file_builds_do_not_relink_for_missing_side_files() {
    let sandbox = Sandbox::new("single");
    wasm_project(&sandbox, "app", r#"["-sSINGLE_FILE=1"]"#);
    for _ in 0..2 {
        let output = sandbox.nomake("app", &["build", "-a", "wasm32"], None);
        assert!(output.status.success(), "{}", text(&output));
    }
    assert_eq!(sandbox.links("app.html"), 1);
}

#[test]
fn switching_to_single_file_does_not_run_a_stale_js_companion() {
    let sandbox = Sandbox::new("single stale js");
    wasm_project(&sandbox, "app", "[]");

    let regular = sandbox.nomake("app", &["run", "-a", "wasm32"], None);
    assert!(regular.status.success(), "{}", text(&regular));
    assert!(sandbox.exists("app/build/wasm32-debug/app.js"));
    assert_eq!(
        fs::read_to_string(sandbox.root.join("app/build/wasm32-debug/app.js")).unwrap(),
        "process.exit(0);\r\n"
    );

    sandbox.write(
        "app/nomake.toml",
        "[package]\nname = \"app\"\ntype = \"executable\"\n\
         [target.emscripten.build]\nlink_flags = [\"-sSINGLE_FILE=1\"]\n",
    );
    let single = sandbox.nomake("app", &["run", "-a", "wasm32"], None);
    assert!(!single.status.success());
    assert!(
        text(&single).contains("single-file HTML"),
        "{}",
        text(&single)
    );
    assert!(sandbox.exists("app/build/wasm32-debug/app.js"));
}

#[test]
fn package_relative_link_flags_work_across_workspaces_and_dependencies() {
    let sandbox = Sandbox::new("workspace");
    wasm_project(&sandbox, "ws/app", r#"["--embed-file", "assets"]"#);
    sandbox.write(
        "ws/app/nomake.toml",
        "[package]\nname = \"app\"\ntype = \"executable\"\n\
         [dependencies]\njsdep = { path = \"../jsdep\" }\n\
         [target.emscripten.build]\nlink_flags = [\"--embed-file\", \"assets\"]\n",
    );
    sandbox.write(
        "ws/jsdep/nomake.toml",
        "[package]\nname = \"jsdep\"\ntype = \"static\"\n\
         [target.emscripten.build]\nlink_flags = [\"--js-library\", \"js/bridge.js\"]\n",
    );
    sandbox.write("ws/jsdep/src/lib.cpp", "int bridge() { return 1; }\n");
    sandbox.write(
        "ws/jsdep/js/bridge.js",
        "mergeInto(LibraryManager.library, {});",
    );
    sandbox.age("ws/jsdep/js/bridge.js", 100);
    sandbox.write("ws/nomake.toml", "[workspace]\nmembers = [\"app\"]\n");
    let build = |sandbox: &Sandbox| {
        let output = sandbox.nomake("ws", &["build", "-a", "wasm32"], None);
        assert!(output.status.success(), "{}", text(&output));
    };
    build(&sandbox);
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 1);
    assert!(sandbox.log().contains("app/assets@assets"));
    assert!(sandbox.log().contains("jsdep/js/bridge.js"));

    sandbox.write("ws/app/assets/nested/a.txt", "changed");
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 2);

    sandbox.write(
        "ws/jsdep/js/bridge.js",
        "mergeInto(LibraryManager.library, { x: 1 });",
    );
    build(&sandbox);
    assert_eq!(sandbox.links("app.html"), 3);
}

#[test]
fn wasm_falls_back_to_static_for_dual_mode_libs_and_runs_host_generators_and_js_tests() {
    let sandbox = Sandbox::new("zero config wasm");
    sandbox.fake_emsdk();

    // Dual-mode library: shared-first for fast native iteration, automatic static on wasm32.
    sandbox.write(
        "dual/nomake.toml",
        "[package]\nname = \"dual\"\ntype = [\"shared\", \"static\"]\n[build]\nshared_defines = [\"DUAL_DLL\"]\n",
    );
    sandbox.write("dual/src/dual.cpp", "int dual() { return 7; }\n");

    // Host C++ generator tool: built with the host compiler and run to produce generated C++ for wasm.
    sandbox.write(
        "gen/nomake.toml",
        "[package]\nname = \"gen\"\ntype = \"executable\"\n",
    );
    sandbox.write(
        "gen/src/main.cpp",
        "#include <cstdio>\n#include <cstring>\n\
         int main(int argc, char** argv) {\n\
             const char* out_dir = nullptr;\n\
             const char* depfile = nullptr;\n\
             for (int i = 1; i + 1 < argc; ++i) {\n\
                 if (std::strcmp(argv[i], \"--out-dir\") == 0) out_dir = argv[++i];\n\
                 else if (std::strcmp(argv[i], \"--depfile\") == 0) depfile = argv[++i];\n\
             }\n\
             char hdr[512];\n\
             std::snprintf(hdr, sizeof hdr, \"%s/val.gen.hpp\", out_dir);\n\
             FILE* f = std::fopen(hdr, \"w\");\n\
             std::fputs(\"inline int gen_val() { return 42; }\\n\", f);\n\
             std::fclose(f);\n\
             FILE* d = std::fopen(depfile, \"w\");\n\
             std::fprintf(d, \"%s: %s\\n\", hdr, argv[argc - 1]);\n\
             std::fclose(d);\n\
             return 0;\n\
         }\n",
    );

    // App with an Emscripten overlay on top of default `src/`, dual-mode dep, and host generator.
    sandbox.write(
        "app/nomake.toml",
        "[package]\nname = \"app\"\ntype = \"executable\"\n\
         [dependencies]\ndual = { path = \"../dual\" }\ngen = { path = \"../gen\" }\n\
         [[generate]]\ntool = \"gen\"\ninputs = [\"schema/val.in\"]\noutputs = [\"{stem}.gen.hpp\"]\n\
         [target.emscripten]\nsources.files = [\"web/extra.cpp\"]\n",
    );
    sandbox.write("app/schema/val.in", "42\n");
    sandbox.write(
        "app/src/main.cpp",
        "#include \"val.gen.hpp\"\nint main() { return gen_val() == 42 ? 0 : 1; }\n",
    );
    sandbox.write("app/web/extra.cpp", "int web_only() { return 1; }\n");

    let native = sandbox.nomake("app", &["build"], None);
    if !text(&native).contains("no C++ compiler found") {
        assert!(native.status.success(), "{}", text(&native));
        let wasm = sandbox.nomake("app", &["build", "-a", "wasm32"], None);
        assert!(wasm.status.success(), "{}", text(&wasm));
        assert!(sandbox.exists("app/build/wasm32-debug/libdual.a"));
        assert!(sandbox.exists("app/build/wasm32-debug/gen/app/val.gen.hpp"));
        assert!(!sandbox.log().contains("-DDUAL_DLL"));
    }

    // `type = "test"` builds `<name>.js` directly without an HTML shell and runs under node.
    sandbox.write(
        "suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n",
    );
    sandbox.write(
        "suite/src/test.cpp",
        "#include <nomake/tests.h>\nTEST(ok) { TEST_CHECK(true); }\n",
    );
    let test = sandbox.nomake("suite", &["test", "-a", "wasm32"], None);
    assert!(test.status.success(), "{}", text(&test));
    assert!(sandbox.exists("suite/build/wasm32-debug/tests/suite.js"));
    assert!(!sandbox.exists("suite/build/wasm32-debug/tests/suite.html"));
}

#[test]
fn wasm_shared_libraries_are_a_clear_error() {
    let sandbox = Sandbox::new("shared");
    sandbox.fake_emsdk();
    sandbox.write(
        "lib/nomake.toml",
        "[package]\nname = \"lib\"\ntype = \"shared\"\n",
    );
    sandbox.write("lib/src/lib.cpp", "int f() { return 1; }\n");
    let build = sandbox.nomake("lib", &["build", "-a", "wasm32"], None);
    assert!(!build.status.success());
    assert!(text(&build).contains("cannot build shared libraries"));
}

#[test]
fn single_file_html_cannot_run_under_node() {
    let sandbox = Sandbox::new("html");
    wasm_project(&sandbox, "app", r#"["-sSINGLE_FILE=1"]"#);
    let _ = sandbox.nomake("app", &["build", "-a", "wasm32"], None);
    let _ = fs::remove_file(sandbox.root.join("app/build/wasm32-debug/app.js"));
    let run = sandbox.nomake("app", &["run", "-a", "wasm32"], None);
    assert!(!run.status.success());
    assert!(
        text(&run).contains("single-file HTML builds must be served"),
        "{}",
        text(&run)
    );
}

#[test]
fn workspace_walkup_compdb_refresh_primary_run_and_per_package_clean() {
    let sandbox = Sandbox::new("ws unified");
    sandbox.write(
        "ws/nomake.toml",
        "[workspace]\nmembers = [\"mathlib\", \"app\", \"tool\", \"suite\"]\n",
    );
    sandbox.write(
        "ws/deps/extlib/nomake.toml",
        "[package]\nname = \"extlib\"\ntype = \"static\"\n",
    );
    sandbox.write("ws/deps/extlib/src/ext.cpp", "int ext() { return 2; }\n");
    sandbox.write(
        "ws/mathlib/nomake.toml",
        "[package]\nname = \"mathlib\"\ntype = \"static\"\n[dependencies]\nextlib = { path = \"../deps/extlib\" }\n",
    );
    sandbox.write("ws/mathlib/include/mathlib.h", "#pragma once\nint val();\n");
    sandbox.write(
        "ws/mathlib/src/mathlib.cpp",
        "#include <mathlib.h>\nint ext();\nint val() { return 40 + ext(); }\n",
    );
    sandbox.write(
        "ws/app/nomake.toml",
        "[package]\nname = \"app\"\n[dependencies]\nmathlib = { path = \"../mathlib\" }\n",
    );
    sandbox.write("ws/app/data.txt", "from-app");
    sandbox.write(
        "ws/app/src/main.cpp",
        "#include <cstdio>\n#include <mathlib.h>\nint main() {\n\
         FILE* f = std::fopen(\"data.txt\", \"rb\");\n\
         if (!f) return 2;\nstd::fclose(f);\n\
         std::printf(\"app=%d\\n\", val());\nreturn 0;\n}\n",
    );
    sandbox.write("ws/tool/nomake.toml", "[package]\nname = \"tool\"\n");
    sandbox.write("ws/tool/tool.txt", "from-tool");
    sandbox.write(
        "ws/tool/src/main.cpp",
        "#include <cstdio>\nint main() {\n\
         FILE* f = std::fopen(\"tool.txt\", \"rb\");\n\
         if (!f) return 3;\nstd::fclose(f);\n\
         std::puts(\"ran-tool\");\nreturn 0;\n}\n",
    );
    sandbox.write(
        "ws/suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n[dependencies]\nmathlib = { path = \"../mathlib\" }\n",
    );
    sandbox.write(
        "ws/suite/src/t.cpp",
        "#include <nomake/tests.h>\n#include <mathlib.h>\nTEST(v) { TEST_CHECK(val() == 42); }\n",
    );

    // Walk-up from `ws/app` builds only `app` (+ deps) into `<ws>/build`, never `ws/app/build`.
    let sub_build = sandbox.nomake("ws/app", &["build"], None);
    if text(&sub_build).contains("no C++ compiler found") {
        return;
    }
    assert!(sub_build.status.success(), "{}", text(&sub_build));
    assert!(!sandbox.exists("ws/app/build"));
    assert!(sandbox.exists("ws/build"));

    // `compdb` includes `suite`, and a subsequent `nomake build` after editing `mathlib` keeps `suite` in compile_commands.json!
    let cdb = sandbox.nomake("ws", &["compdb"], None);
    assert!(cdb.status.success(), "{}", text(&cdb));
    let before = fs::read_to_string(sandbox.root.join("ws/compile_commands.json")).unwrap();
    assert!(before.contains("t.cpp"), "{before}");
    sandbox.write(
        "ws/mathlib/nomake.toml",
        "[package]\nname = \"mathlib\"\ntype = \"static\"\n[build]\ndefines = [\"EXTRA=1\"]\n[dependencies]\nextlib = { path = \"../deps/extlib\" }\n",
    );
    let full_build = sandbox.nomake("ws", &["build"], None);
    assert!(full_build.status.success(), "{}", text(&full_build));
    let after = fs::read_to_string(sandbox.root.join("ws/compile_commands.json")).unwrap();
    assert!(
        after.contains("EXTRA=1") && after.contains("t.cpp"),
        "{after}"
    );

    // `nomake run` at workspace root with 2 executables and no `primary` errors naming both and suggesting `primary`.
    let ambig_run = sandbox.nomake("ws", &["run"], None);
    assert!(!ambig_run.status.success());
    let err = text(&ambig_run);
    assert!(
        err.contains("app, tool") && err.contains("primary ="),
        "{err}"
    );

    // `cd ws/app && nomake run` runs `app` with CWD = `ws/app`.
    let app_run = sandbox.nomake("ws/app", &["run"], None);
    assert!(app_run.status.success(), "{}", text(&app_run));
    assert!(text(&app_run).contains("app=42"), "{}", text(&app_run));

    // Setting `primary = "tool"` lets `nomake run` at root (and `nomake run -w` from `ws/app`) run `tool` in `ws/tool`.
    sandbox.write(
        "ws/nomake.toml",
        "[workspace]\nmembers = [\"mathlib\", \"app\", \"tool\", \"suite\"]\nprimary = \"tool\"\n",
    );
    let root_run = sandbox.nomake("ws", &["run"], None);
    assert!(root_run.status.success(), "{}", text(&root_run));
    assert!(text(&root_run).contains("ran-tool"), "{}", text(&root_run));
    let ws_flag_run = sandbox.nomake("ws/app", &["run", "-w"], None);
    assert!(ws_flag_run.status.success(), "{}", text(&ws_flag_run));
    assert!(text(&ws_flag_run).contains("ran-tool"));

    // `cd ws/app && nomake test` runs workspace tests, while explicit `nomake test app` still errors.
    let sub_test = sandbox.nomake("ws/app", &["test"], None);
    assert!(sub_test.status.success(), "{}", text(&sub_test));
    assert!(text(&sub_test).contains("1 test(s) passed"));
    let explicit_bad = sandbox.nomake("ws", &["test", "app"], None);
    assert!(!explicit_bad.status.success());
    assert!(text(&explicit_bad).contains("not a test"));

    // Non-member dep `nomake build extlib` and per-package `nomake clean mathlib` preserve `tool`'s objects.
    assert!(sandbox
        .nomake("ws", &["clean", "mathlib"], None)
        .status
        .success());
    let cfg_dir = fs::read_dir(sandbox.root.join("ws/build"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    assert!(!cfg_dir.join("obj/mathlib").exists());
    assert!(cfg_dir.join("obj/tool").exists());
    let dep_build = sandbox.nomake("ws", &["build", "extlib"], None);
    assert!(dep_build.status.success(), "{}", text(&dep_build));
}

#[test]
fn test_only_workspace_builds_cleanly_and_partial_builds_keep_lockfile() {
    let sandbox = Sandbox::new("test only lock");
    // Set up a tiny local git repo + registry recipe for `tiny` 1.0.0.
    let repo = sandbox.root.join("tiny_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/tiny.c"), "int tiny(void) { return 7; }\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "core.autocrlf", "false"],
        &["config", "user.email", "t@t"],
        &["config", "user.name", "t"],
        &["add", "."],
        &["commit", "-qm", "init"],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    let rev = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let rev = rev.trim();
    let git_url = repo.display().to_string().replace('\\', "/");
    sandbox.write(
        "registry/tiny/1.0.0/nomake.toml",
        &format!(
            "[package]\nname = \"tiny\"\ntype = \"static\"\n[source]\ngit = \"{git_url}\"\nrev = \"{rev}\"\n"
        ),
    );

    // 1. Test-only workspace `nomake build` exits 0 cleanly without panicking.
    sandbox.write(
        "only_tests/nomake.toml",
        "[workspace]\nmembers = [\"suite\"]\n",
    );
    sandbox.write(
        "only_tests/suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n",
    );
    sandbox.write(
        "only_tests/suite/src/t.c",
        "#include <nomake/tests.h>\nTEST(ok) { TEST_CHECK(1); }\n",
    );
    let empty_build = sandbox.nomake("only_tests", &["build"], None);
    assert!(empty_build.status.success(), "{}", text(&empty_build));
    assert!(text(&empty_build).contains("nothing to build"));

    // 2. Mixed workspace: `nomake test` and `nomake build mathlib` never drop `app`'s `tiny` lock entry!
    sandbox.write(
        "mixed/nomake.toml",
        "[workspace]\nmembers = [\"mathlib\", \"app\", \"suite\"]\n",
    );
    sandbox.write(
        "mixed/mathlib/nomake.toml",
        "[package]\nname = \"mathlib\"\ntype = \"static\"\n",
    );
    sandbox.write("mixed/mathlib/src/m.c", "int m(void) { return 1; }\n");
    sandbox.write(
        "mixed/app/nomake.toml",
        "[package]\nname = \"app\"\n[dependencies]\ntiny = { version = \"1\" }\n",
    );
    sandbox.write(
        "mixed/app/src/main.c",
        "int tiny(void);\nint main(void) { return tiny() - 7; }\n",
    );
    sandbox.write(
        "mixed/suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n",
    );
    sandbox.write(
        "mixed/suite/src/t.c",
        "#include <nomake/tests.h>\nTEST(ok) { TEST_CHECK(1); }\n",
    );

    let full = sandbox.nomake("mixed", &["build"], None);
    if text(&full).contains("no C++ compiler found") {
        return;
    }
    assert!(full.status.success(), "{}", text(&full));
    let lock_before = fs::read_to_string(sandbox.root.join("mixed/nomake.lock")).unwrap();
    assert!(lock_before.contains("name = \"tiny\""), "{lock_before}");

    let sub = sandbox.nomake("mixed", &["build", "mathlib"], None);
    assert!(sub.status.success(), "{}", text(&sub));
    assert_eq!(
        fs::read_to_string(sandbox.root.join("mixed/nomake.lock")).unwrap(),
        lock_before
    );

    let tested = sandbox.nomake("mixed", &["test"], None);
    assert!(tested.status.success(), "{}", text(&tested));
    assert_eq!(
        fs::read_to_string(sandbox.root.join("mixed/nomake.lock")).unwrap(),
        lock_before
    );
}

#[test]
fn workspace_add_update_list_new_and_init_share_root_manifest_and_lock() {
    let sandbox = Sandbox::new("ws registry init");
    let repo = sandbox.root.join("pkg_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/p.c"), "int p(void) { return 3; }\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "core.autocrlf", "false"],
        &["config", "user.email", "t@t"],
        &["config", "user.name", "t"],
        &["add", "."],
        &["commit", "-qm", "init"],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    let rev = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let rev = rev.trim();
    let git_url = repo.display().to_string().replace('\\', "/");
    for (name, ver) in [("lz4", "1.10.0"), ("xxhash", "0.8.2")] {
        sandbox.write(
            &format!("registry/{name}/{ver}/nomake.toml"),
            &format!(
                "[package]\nname = \"{name}\"\ntype = \"static\"\n[source]\ngit = \"{git_url}\"\nrev = \"{rev}\"\n"
            ),
        );
    }

    // Pure workspace root: `init` gives workspace-specific guidance; `add` without `-p` lists members.
    sandbox.write(
        "ws/nomake.toml",
        "# keep comment\n[workspace]\nmembers = [\"app\"]\n",
    );
    sandbox.write("ws/app/nomake.toml", "[package]\nname = \"app\"\n");
    sandbox.write("ws/app/src/main.cpp", "int main() { return 0; }\n");

    let init_root = sandbox.nomake("ws", &["init", "-y"], None);
    assert!(!init_root.status.success());
    assert!(text(&init_root).contains("already defines a workspace"));

    let add_no_p = sandbox.nomake("ws", &["add", "lz4"], None);
    assert!(!add_no_p.status.success());
    assert!(
        text(&add_no_p).contains("pass '-p <member>'") && text(&add_no_p).contains("members: app"),
        "{}",
        text(&add_no_p)
    );

    // `nomake new tool` inside `ws` appends `"tool"` to `[workspace] members` and skips `ws/tool/.gitignore`.
    let created = sandbox.nomake("ws", &["new", "tool"], None);
    assert!(created.status.success(), "{}", text(&created));
    assert!(!sandbox.exists("ws/tool/.gitignore"));
    let ws_toml = fs::read_to_string(sandbox.root.join("ws/nomake.toml")).unwrap();
    assert!(
        ws_toml.contains("# keep comment") && ws_toml.contains("members = [\"app\", \"tool\"]"),
        "{ws_toml}"
    );

    // `nomake add lz4 -p app` from root and `nomake add xxhash` from `ws/tool` both lock ONLY `ws/nomake.lock`.
    let add_app = sandbox.nomake("ws", &["add", "lz4", "-p", "app"], None);
    assert!(add_app.status.success(), "{}", text(&add_app));
    assert!(sandbox.exists("ws/nomake.lock") && !sandbox.exists("ws/app/nomake.lock"));

    let add_tool = sandbox.nomake("ws/tool", &["add", "xxhash"], None);
    assert!(add_tool.status.success(), "{}", text(&add_tool));
    assert!(!sandbox.exists("ws/tool/nomake.lock"));

    let listed = sandbox.nomake("ws/tool", &["list"], None);
    assert!(listed.status.success(), "{}", text(&listed));
    assert!(text(&listed).contains("lz4 1.10.0") && text(&listed).contains("xxhash 0.8.2"));

    // Hybrid `[package] + [workspace]`: `nomake update` upgrades sub-member deps without dropping them!
    sandbox.write(
        "registry/lz4/1.10.1/nomake.toml",
        &format!(
            "[package]\nname = \"lz4\"\ntype = \"static\"\n[source]\ngit = \"{git_url}\"\nrev = \"{rev}\"\n"
        ),
    );
    sandbox.write(
        "hybrid/nomake.toml",
        "[package]\nname = \"root_app\"\n[workspace]\nmembers = [\"sub\"]\n",
    );
    sandbox.write("hybrid/src/main.cpp", "int main() { return 0; }\n");
    sandbox.write(
        "hybrid/sub/nomake.toml",
        "[package]\nname = \"sub\"\ntype = \"static\"\n[dependencies]\nlz4 = { version = \"1.10\" }\n",
    );
    sandbox.write("hybrid/sub/src/s.c", "int s(void) { return 1; }\n");

    let updated = sandbox.nomake("hybrid", &["update"], None);
    assert!(updated.status.success(), "{}", text(&updated));
    let hybrid_lock = fs::read_to_string(sandbox.root.join("hybrid/nomake.lock")).unwrap();
    assert!(
        hybrid_lock.contains("name = \"lz4\"\nversion = \"1.10.1\""),
        "{hybrid_lock}"
    );

    // Glob workspace `members = ["*"]`: `nomake new extra` does not duplicate `"*"` in `members`.
    sandbox.write("glob_ws/nomake.toml", "[workspace]\nmembers = [\"*\"]\n");
    let new_glob = sandbox.nomake("glob_ws", &["new", "extra"], None);
    assert!(new_glob.status.success(), "{}", text(&new_glob));
    assert_eq!(
        fs::read_to_string(sandbox.root.join("glob_ws/nomake.toml")).unwrap(),
        "[workspace]\nmembers = [\"*\"]\n"
    );
}

#[cfg(windows)]
#[test]
fn vs_solution_builds_under_parallel_msbuild_without_lock_or_state_corruption() {
    let Some(pf86) = std::env::var_os("ProgramFiles(x86)") else {
        return;
    };
    let vswhere = PathBuf::from(pf86).join(r"Microsoft Visual Studio\Installer\vswhere.exe");
    if !vswhere.exists() {
        return;
    }
    let found = Command::new(&vswhere)
        .args([
            "-latest",
            "-requires",
            "Microsoft.Component.MSBuild",
            "-find",
            r"MSBuild\**\Bin\MSBuild.exe",
        ])
        .output()
        .unwrap();
    let msbuild = String::from_utf8_lossy(&found.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if msbuild.is_empty() || !Path::new(&msbuild).exists() {
        return;
    }

    let sandbox = Sandbox::new("vs msbuild");
    let repo = sandbox.root.join("tiny_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/tiny.c"), "int tiny(void) { return 7; }\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "core.autocrlf", "false"],
        &["config", "user.email", "t@t"],
        &["config", "user.name", "t"],
        &["add", "."],
        &["commit", "-qm", "init"],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    let rev = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let git_url = repo.display().to_string().replace('\\', "/");
    sandbox.write(
        "registry/tiny/1.0.0/nomake.toml",
        &format!(
            "[package]\nname = \"tiny\"\ntype = \"static\"\n[source]\ngit = \"{git_url}\"\nrev = \"{}\"\n",
            rev.trim()
        ),
    );

    sandbox.write(
        "ws/nomake.toml",
        "[workspace]\nmembers = [\"suite\", \"mathlib\", \"app\", \"tool\"]\nprimary = \"tool\"\n",
    );
    sandbox.write(
        "ws/mathlib/nomake.toml",
        "[package]\nname = \"mathlib\"\ntype = \"static\"\n",
    );
    sandbox.write(
        "ws/mathlib/src/m.cpp",
        "int add(int a, int b) { return a + b; }\n",
    );
    sandbox.write(
        "ws/app/nomake.toml",
        "[package]\nname = \"app\"\n[dependencies]\nmathlib = { path = \"../mathlib\" }\ntiny = { version = \"1\" }\n",
    );
    sandbox.write(
        "ws/app/src/main.cpp",
        "extern \"C\" int tiny(void);\nint add(int, int);\nint main() { return add(1, 2) + tiny() - 10; }\n",
    );
    sandbox.write(
        "ws/tool/nomake.toml",
        "[package]\nname = \"tool\"\n[dependencies]\nmathlib = { path = \"../mathlib\" }\n",
    );
    sandbox.write(
        "ws/tool/src/main.cpp",
        "int add(int, int);\nint main() { return add(2, 3) - 5; }\n",
    );
    sandbox.write(
        "ws/suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n[test]\nargs = [\"--verbose\"]\n",
    );
    sandbox.write(
        "ws/suite/src/t.c",
        "#include <nomake/tests.h>\nTEST(ok) { TEST_CHECK(1); }\n",
    );

    // Run `nomake vs -a x64` from inside member `ws/app` to verify walk-up writes `ws/build/vs/ws.sln`.
    let vs = sandbox.nomake("ws/app", &["vs", "-a", "x64"], None);
    if text(&vs).contains("no C++ compiler found") {
        return;
    }
    assert!(vs.status.success(), "{}", text(&vs));
    assert!(sandbox.exists("ws/build/vs/ws.sln") && !sandbox.exists("ws/app/build"));
    assert!(sandbox.exists("ws/build/x64-debug/gen/suite/nomake/tests.h"));
    let lock_before = fs::read_to_string(sandbox.root.join("ws/nomake.lock")).unwrap();
    assert!(lock_before.contains("name = \"tiny\""), "{lock_before}");

    // Build solution in parallel (`MSBuild.exe /m`); `build/.lock` serializes contending `nomake` invocations.
    let reg_dir = sandbox.root.join("registry");
    let built = Command::new(&msbuild)
        .args([
            "/m",
            "/nologo",
            "/p:Configuration=Debug",
            "/p:Platform=x64",
            r"build\vs\ws.sln",
        ])
        .current_dir(sandbox.root.join("ws"))
        .env("NOMAKE_HOME", sandbox.root.join("home"))
        .env("NOMAKE_REGISTRY", &reg_dir)
        .output()
        .unwrap();
    assert!(built.status.success(), "{}", text(&built));

    // Non-test members built; `suite` (`type = "test"`) skipped by `Build Solution`.
    assert!(sandbox.exists("ws/build/x64-debug/app.exe"));
    assert!(sandbox.exists("ws/build/x64-debug/tool.exe"));
    assert!(!sandbox.exists("ws/build/x64-debug/tests/suite.exe"));
    assert_eq!(
        fs::read_to_string(sandbox.root.join("ws/nomake.lock")).unwrap(),
        lock_before
    );

    // Subsequent CLI `nomake build -a x64` sees an intact `.nomake_state` with zero stale targets!
    let noop = sandbox.nomake("ws", &["build", "-a", "x64"], None);
    assert!(noop.status.success(), "{}", text(&noop));
    assert!(text(&noop).contains("up to date"), "{}", text(&noop));
}

fn write_test_ws(sandbox: &Sandbox, members: &[&str]) {
    let list = members
        .iter()
        .map(|m| format!("\"{m}\""))
        .collect::<Vec<_>>()
        .join(", ");
    sandbox.write(
        "ws/nomake.toml",
        &format!("[workspace]\nmembers = [{list}]\n"),
    );
}

fn write_test_pkg(sandbox: &Sandbox, name: &str, extra_toml: &str, src: &str) {
    sandbox.write(
        &format!("ws/{name}/nomake.toml"),
        &format!("[package]\nname = \"{name}\"\ntype = \"test\"\ncxx_standard = 20\n{extra_toml}"),
    );
    sandbox.write(&format!("ws/{name}/src/test.cpp"), src);
}

#[test]
fn parallel_tests_rendezvous_default_and_bounded_jobs() {
    let sandbox = Sandbox::new("parallel jobs");
    write_test_ws(&sandbox, &["b1", "b2", "w1", "w2", "w3", "w4"]);

    for (me, peer) in [("b1", "b2"), ("b2", "b1")] {
        write_test_pkg(
            &sandbox,
            me,
            "",
            &format!(
                r#"#include <nomake/tests.h>
#include <chrono>
#include <filesystem>
#include <fstream>
#include <string>
#include <thread>
namespace fs = std::filesystem;
TEST(rendezvous) {{
    std::string dir_str;
    std::getline(std::ifstream("../marker_dir.txt"), dir_str);
    fs::path dir(dir_str);
    std::ofstream(dir / "{me}.ready") << "ok\n";
    auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(3);
    bool seen = false;
    while (std::chrono::steady_clock::now() < deadline) {{
        if (fs::exists(dir / "{peer}.ready")) {{ seen = true; break; }}
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    }}
    TEST_CHECK(seen);
}}
"#
            ),
        );
    }

    for name in ["w1", "w2", "w3", "w4"] {
        write_test_pkg(
            &sandbox,
            name,
            "",
            &format!(
                r#"#include <nomake/tests.h>
#include <chrono>
#include <filesystem>
#include <fstream>
#include <string>
#include <thread>
namespace fs = std::filesystem;
TEST(measure) {{
    std::string dir_str;
    std::getline(std::ifstream("../marker_dir.txt"), dir_str);
    fs::path dir(dir_str);
    auto marker = dir / "{name}.active";
    std::ofstream(marker) << "1\n";
    int max_seen = 0;
    for (int i = 0; i < 15; ++i) {{
        int active = 0;
        std::error_code ec;
        for (const auto& entry : fs::directory_iterator(dir, ec))
            if (entry.path().extension() == ".active") ++active;
        if (active > max_seen) max_seen = active;
        std::this_thread::sleep_for(std::chrono::milliseconds(15));
    }}
    std::error_code ec;
    fs::remove(marker, ec);
    std::ofstream(dir / "{name}.max") << max_seen << "\n";
    TEST_CHECK(max_seen >= 1);
}}
"#
            ),
        );
    }

    let run_with_dir = |tag: &str, args: &[&str]| -> (Output, PathBuf) {
        let dir = sandbox.root.join(tag);
        fs::create_dir_all(&dir).unwrap();
        sandbox.write("ws/marker_dir.txt", dir.to_str().unwrap());
        (sandbox.nomake("ws", args, None), dir)
    };
    let max_active = |dir: &Path| -> usize {
        ["w1", "w2", "w3", "w4"]
            .iter()
            .map(|n| {
                fs::read_to_string(dir.join(format!("{n}.max")))
                    .unwrap()
                    .trim()
                    .parse::<usize>()
                    .unwrap()
            })
            .max()
            .unwrap()
    };

    // 1. Guaranteed parallel rendezvous with `-j 2` (and `-- --filter` forwarding).
    let (j2, _) = run_with_dir(
        "barrier_j2",
        &["test", "-j", "2", "b1", "b2", "--", "--filter", "rendez*"],
    );
    if text(&j2).contains("no C++ compiler found") {
        return;
    }
    assert!(j2.status.success(), "{}", text(&j2));

    // 2. Default concurrency (no `-j`) runs in parallel when >= 2 cores are available.
    if std::thread::available_parallelism().map_or(1, |n| n.get()) >= 2 {
        let (def, _) = run_with_dir("barrier_default", &["test", "b1", "b2"]);
        assert!(def.status.success(), "{}", text(&def));
    }

    // 3. `-j 1` serializes execution; `-j 2` bounds concurrency to 2 across 4 executables.
    let (serial, d_serial) =
        run_with_dir("active_j1", &["test", "-j", "1", "w1", "w2", "w3", "w4"]);
    assert!(serial.status.success(), "{}", text(&serial));
    assert_eq!(
        max_active(&d_serial),
        1,
        "-j 1 must serialize test executables"
    );

    let (bound, d_bound) = run_with_dir("active_j2", &["test", "-j", "2", "w1", "w2", "w3", "w4"]);
    assert!(bound.status.success(), "{}", text(&bound));
    assert_eq!(max_active(&d_bound), 2, "-j 2 must bound concurrency to 2");
}

#[test]
fn parallel_test_report_order_failures_timeouts_verbose_cwd_and_non_interleaved_output() {
    let sandbox = Sandbox::new("parallel report");
    write_test_ws(&sandbox, &["a_pass", "b_fail", "c_timeout", "d_pass"]);

    sandbox.write("ws/a_pass/fixture.txt", "cwd-ok");
    write_test_pkg(
        &sandbox,
        "a_pass",
        "",
        r#"#include <nomake/tests.h>
#include <cstdio>
#include <fstream>
#include <string>
TEST(ok) {
    std::string word;
    std::ifstream("fixture.txt") >> word;
    TEST_CHECK(word == "cwd-ok");
    for (int i = 0; i < 30; ++i) std::printf("a_pass line %02d\n", i);
}
"#,
    );
    write_test_pkg(
        &sandbox,
        "b_fail",
        "",
        r#"#include <nomake/tests.h>
#include <cstdio>
TEST(broken) {
    for (int i = 0; i < 30; ++i) std::printf("b_fail line %02d\n", i);
    std::fflush(stdout);
    TEST_CHECK(1 == 2);
}
"#,
    );
    write_test_pkg(
        &sandbox,
        "c_timeout",
        "[test]\ntimeout = 1\n",
        r#"#include <nomake/tests.h>
#include <chrono>
#include <cstdio>
#include <thread>
TEST(hang) {
    std::puts("c_timeout started");
    std::fflush(stdout);
    std::this_thread::sleep_for(std::chrono::seconds(5));
}
"#,
    );
    write_test_pkg(
        &sandbox,
        "d_pass",
        "",
        r#"#include <nomake/tests.h>
#include <cstdio>
TEST(first) {
    for (int i = 0; i < 30; ++i) std::printf("d_pass line %02d\n", i);
    TEST_CHECK(true);
}
TEST(second) { TEST_CHECK(true); }
"#,
    );

    let run = sandbox.nomake("ws", &["test"], None);
    if text(&run).contains("no C++ compiler found") {
        return;
    }
    assert!(!run.status.success(), "{}", text(&run));
    let out = text(&run);

    // Redirected output must be plain: no ANSI escapes and no spinner characters.
    assert!(!out.contains('\x1b'), "unexpected ANSI:\n{out}");
    assert!(
        !out.chars().any(|c| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(c)),
        "unexpected spinner:\n{out}"
    );

    // Stable workspace order in report rows.
    let idx_a = out.find("  PASS     a_pass ").expect(&out);
    let idx_b = out.find("  FAIL     b_fail ").expect(&out);
    let idx_c = out.find("  TIMEOUT  c_timeout ").expect(&out);
    let idx_d = out.find("  PASS     d_pass ").expect(&out);
    assert!(idx_a < idx_b && idx_b < idx_c && idx_c < idx_d, "{out}");

    // Failed and timed-out output blocks appear below the rows; passing output is omitted when !verbose.
    assert!(!out.contains("---- a_pass output ----"), "{out}");
    assert!(!out.contains("---- d_pass output ----"), "{out}");
    let block_start = out.find("---- b_fail output ----\n").expect(&out) + 24;
    let block_end = out[block_start..].find("\n----").expect(&out) + block_start;
    let b_lines: Vec<&str> = out[block_start..block_end].lines().collect();
    assert!(b_lines.len() >= 31, "b_fail block not intact:\n{out}");
    for (i, line) in b_lines.iter().enumerate().take(30) {
        assert_eq!(*line, format!("b_fail line {i:02}"));
    }
    assert!(
        out.contains("---- c_timeout output ----\nc_timeout started\n----"),
        "{out}"
    );
    assert!(
        out.contains("2 passed, 1 failed, 1 timed out (4 test(s))")
            && out.contains("b_fail, c_timeout"),
        "{out}"
    );

    // `-v` includes intact output blocks for passing tests too.
    let verbose = sandbox.nomake("ws", &["test", "-v", "a_pass", "d_pass"], None);
    assert!(verbose.status.success(), "{}", text(&verbose));
    let vout = text(&verbose);
    assert!(
        vout.contains("---- a_pass output ----\na_pass line 00"),
        "{vout}"
    );
    assert!(
        vout.contains("---- d_pass output ----\nd_pass line 00"),
        "{vout}"
    );
    assert!(vout.contains("nomake: 2 test(s) passed in "), "{vout}");
}

#[test]
fn parallel_tests_do_not_stall_when_descendant_holds_inherited_pipes() {
    let sandbox = Sandbox::new("pipe leak");
    write_test_ws(&sandbox, &["leak_pass", "leak_timeout"]);

    let spawn_holder = r#"#include <nomake/tests.h>
#include <cstdio>
#include <cstring>
#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
static void sleep_ms(int ms) { Sleep((DWORD)ms); }
static void spawn_holder() {
    char exe[512], cmd[1024];
    if (!GetModuleFileNameA(NULL, exe, sizeof exe)) return;
    std::snprintf(cmd, sizeof cmd, "\"%s\" --filter hold_pipe", exe);
    STARTUPINFOA si{};
    PROCESS_INFORMATION pi{};
    si.cb = sizeof si;
    if (CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
}
#else
#include <unistd.h>
static void sleep_ms(int ms) { usleep((useconds_t)ms * 1000); }
static void spawn_holder() {
    if (fork() == 0) { sleep_ms(3000); _exit(0); }
}
#endif
TEST(hold_pipe) { sleep_ms(3000); }
"#;

    write_test_pkg(
        &sandbox,
        "leak_pass",
        "[test]\nargs = [\"--filter\", \"main_test\"]\n",
        &format!(
            "{spawn_holder}\nTEST(main_test) {{ std::puts(\"leak_pass trailing line\"); std::fflush(stdout); spawn_holder(); TEST_CHECK(1); }}\n"
        ),
    );
    write_test_pkg(
        &sandbox,
        "leak_timeout",
        "[test]\ntimeout = 1\nargs = [\"--filter\", \"main_test\"]\n",
        &format!(
            "{spawn_holder}\nTEST(main_test) {{ std::puts(\"leak_timeout marker\"); std::fflush(stdout); spawn_holder(); sleep_ms(3000); }}\n"
        ),
    );

    let built = sandbox.nomake("ws", &["build", "leak_pass", "leak_timeout"], None);
    if text(&built).contains("no C++ compiler found") {
        return;
    }
    assert!(built.status.success(), "{}", text(&built));

    // Redirect nomake's own stdout/stderr to a file so `status()` measures `nomake.exe` exit
    // directly without Rust's `Command::output()` waiting on handles inherited across 2 hops.
    let run_to_file = |args: &[&str], log_name: &str| {
        let log_path = sandbox.root.join(log_name);
        let out_file = fs::File::create(&log_path).unwrap();
        let err_file = out_file.try_clone().unwrap();
        let start = std::time::Instant::now();
        let status = Command::new(env!("CARGO_BIN_EXE_nomake"))
            .args(args)
            .current_dir(sandbox.root.join("ws"))
            .env("NOMAKE_HOME", sandbox.root.join("home"))
            .env_remove("CXX")
            .stdout(out_file)
            .stderr(err_file)
            .status()
            .unwrap();
        (
            status,
            fs::read_to_string(&log_path).unwrap(),
            start.elapsed(),
        )
    };

    let (pass_status, pout, pass_elapsed) =
        run_to_file(&["test", "-v", "leak_pass"], "leak_pass.log");
    assert!(pass_status.success(), "{pout}");
    assert!(
        pass_elapsed < Duration::from_secs(2),
        "stalled {pass_elapsed:?}\n{pout}"
    );
    assert!(
        pout.contains("leak_pass trailing line") && pout.contains("1 passed, 0 failed, 0 skipped"),
        "{pout}"
    );

    let (to_status, tout, to_elapsed) = run_to_file(&["test", "leak_timeout"], "leak_timeout.log");
    assert!(!to_status.success(), "{tout}");
    assert!(
        to_elapsed < Duration::from_millis(2500),
        "stalled {to_elapsed:?}\n{tout}"
    );
    assert!(
        tout.contains("TIMEOUT  leak_timeout") && tout.contains("leak_timeout marker"),
        "{tout}"
    );
}

#[test]
fn adaptive_unity_build_ejects_edited_files_and_evicts_lru() {
    let sandbox = Sandbox::new("adaptive unity");
    sandbox.write(
        "app/nomake.toml",
        r#"[package]
name = "app"
version = "0.1.0"
type = "executable"

[build]
unity = { batch_size = 3, max_standalone = 1, exclude = ["src/excluded.c"] }
"#,
    );
    sandbox.write(
        "app/src/main.c",
        r#"#include <stdio.h>
int f1(void);
int f2(void);
int f3(void);
int f4(void);
int f_excl(void);
int main(void) {
    printf("sum=%d\n", f1() + f2() + f3() + f4() + f_excl());
    return 0;
}
"#,
    );
    sandbox.write("app/src/f1.c", "int f1(void) { return 1; }\n");
    sandbox.write("app/src/f2.c", "int f2(void) { return 2; }\n");
    sandbox.write("app/src/f3.c", "int f3(void) { return 3; }\n");
    sandbox.write("app/src/f4.c", "int f4(void) { return 4; }\n");
    sandbox.write("app/src/excluded.c", "int f_excl(void) { return 10; }\n");
    for f in [
        "app/src/main.c",
        "app/src/f1.c",
        "app/src/f2.c",
        "app/src/f3.c",
        "app/src/f4.c",
        "app/src/excluded.c",
    ] {
        sandbox.age(f, 30);
    }

    // 1. First build compiles in unity buckets (plus excluded.c standalone) and runs cleanly.
    let first = sandbox.nomake("app", &["run", "-v"], None);
    if text(&first).contains("no C++ compiler found") {
        return;
    }
    let out1 = text(&first);
    assert!(first.status.success(), "{out1}");
    assert!(out1.contains("sum=20"), "{out1}");
    assert!(out1.contains("unity_c_"), "expected unity buckets:\n{out1}");
    assert!(
        out1.contains("CC src/excluded.c"),
        "excluded file must compile standalone:\n{out1}"
    );
    assert!(
        !out1.contains("CC src/f1.c"),
        "cold file f1.c should be inside a unity bucket:\n{out1}"
    );

    // 2. No-op build does no work.
    let noop = sandbox.nomake("app", &["build"], None);
    let out_noop = text(&noop);
    assert!(noop.status.success(), "{out_noop}");
    assert!(out_noop.contains("up to date"), "{out_noop}");

    // 3. Edit f1.c: nomake ejects f1.c from its unity bucket into standalone mode.
    sandbox.write("app/src/f1.c", "int f1(void) { return 100; }\n");
    let edit1 = sandbox.nomake("app", &["run", "-v"], None);
    let out_edit1 = text(&edit1);
    assert!(edit1.status.success(), "{out_edit1}");
    assert!(out_edit1.contains("sum=119"), "{out_edit1}");
    assert!(
        out_edit1.contains("ejecting 1 edited file(s)"),
        "expected ejection message:\n{out_edit1}"
    );
    assert!(
        out_edit1.contains("CC src/f1.c"),
        "f1.c should now compile standalone:\n{out_edit1}"
    );

    // 4. Edit f1.c again: fast iteration — only f1.c + LINK, zero unity buckets recompiled!
    sandbox.age("app/src/f1.c", 10);
    std::thread::sleep(Duration::from_millis(20));
    sandbox.write("app/src/f1.c", "int f1(void) { return 200; }\n");
    let edit2 = sandbox.nomake("app", &["run", "-v"], None);
    let out_edit2 = text(&edit2);
    assert!(edit2.status.success(), "{out_edit2}");
    assert!(out_edit2.contains("sum=219"), "{out_edit2}");
    assert!(out_edit2.contains("CC src/f1.c"), "{out_edit2}");
    assert!(
        !out_edit2
            .lines()
            .any(|line| line.starts_with('[') && line.contains("unity_c_")),
        "second edit to standalone f1.c must not rebuild any unity bucket:\n{out_edit2}"
    );

    // 5. Edit f2.c with max_standalone = 1: f2.c is ejected and f1.c folds back into its bucket.
    sandbox.write("app/src/f2.c", "int f2(void) { return 20; }\n");
    let edit3 = sandbox.nomake("app", &["run", "-v"], None);
    let out_edit3 = text(&edit3);
    assert!(edit3.status.success(), "{out_edit3}");
    assert!(out_edit3.contains("sum=237"), "{out_edit3}");
    assert!(out_edit3.contains("CC src/f2.c"), "{out_edit3}");
    assert!(!out_edit3.contains("CC src/f1.c"), "{out_edit3}");

    // 6. compile_commands.json lists real source files, not only unity files.
    let compdb = sandbox.nomake("app", &["compdb"], None);
    assert!(compdb.status.success(), "{}", text(&compdb));
    let db_text = fs::read_to_string(sandbox.root.join("app/compile_commands.json")).unwrap();
    assert!(db_text.contains("f1.c") && db_text.contains("f3.c"), "{db_text}");
}

#[test]
fn test_runtime_dep_builds_before_focused_clean_test_without_linking() {
    let sandbox = Sandbox::new("test runtime dep");
    sandbox.write("ws/nomake.toml", "[workspace]\nmembers = [\"suite\"]\n");
    sandbox.write(
        "ws/helper/nomake.toml",
        "[package]\nname = \"helper\"\ntype = \"executable\"\n[build]\noutput_subdir = \"tests\"\n",
    );
    sandbox.write("ws/helper/src/main.cpp", "int main() { return 42; }\n");
    sandbox.write(
        "ws/plugin/nomake.toml",
        "[package]\nname = \"plugin\"\ntype = \"shared\"\n\
         [build]\npublic_defines = [\"PLUGIN_LINKED_LEAK=1\"]\noutput_subdir = \"tests\"\n",
    );
    let plugin_src = if cfg!(windows) {
        "extern \"C\" __declspec(dllexport) int plugin_value() { return 7; }\n"
    } else {
        "extern \"C\" int plugin_value() { return 7; }\n"
    };
    sandbox.write("ws/plugin/src/plugin.cpp", plugin_src);
    sandbox.write(
        "ws/suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n\
         [dependencies]\nhelper = { path = \"../helper\" }\nplugin = { path = \"../plugin\" }\n\
         [test]\nruntime_deps = [\"helper\", \"plugin\"]\n",
    );
    // Find sibling `helper` and dynamically load `plugin` without linking either into `suite`.
    let suite_src = if cfg!(windows) {
        "#ifdef PLUGIN_LINKED_LEAK\n\
         #error \"plugin runtime_dep must not leak into suite\"\n\
         #endif\n\
         #include <nomake/tests.h>\n\
         #define WIN32_LEAN_AND_MEAN\n\
         #include <windows.h>\n\
         #include <string.h>\n\
         TEST(runs_helper_and_loads_plugin) {\n\
             char path[MAX_PATH];\n\
             DWORD n = GetModuleFileNameA(NULL, path, MAX_PATH);\n\
             TEST_REQUIRE(n > 0);\n\
             char* sep = strrchr(path, '\\\\');\n\
             TEST_REQUIRE(sep != NULL);\n\
             strcpy(sep + 1, \"helper.exe\");\n\
             STARTUPINFOA si = {}; si.cb = sizeof(si);\n\
             PROCESS_INFORMATION pi = {};\n\
             TEST_REQUIRE(CreateProcessA(path, NULL, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi));\n\
             WaitForSingleObject(pi.hProcess, 5000);\n\
             DWORD code = 0;\n\
             GetExitCodeProcess(pi.hProcess, &code);\n\
             CloseHandle(pi.hThread); CloseHandle(pi.hProcess);\n\
             TEST_CHECK(code == 42);\n\
             strcpy(sep + 1, \"plugin.dll\");\n\
             HMODULE mod = LoadLibraryA(path);\n\
             TEST_REQUIRE(mod != NULL);\n\
             typedef int (*Fn)();\n\
             Fn fn = (Fn)GetProcAddress(mod, \"plugin_value\");\n\
             TEST_REQUIRE(fn != NULL);\n\
             TEST_CHECK(fn() == 7);\n\
             FreeLibrary(mod);\n\
         }\n"
    } else {
        "#ifdef PLUGIN_LINKED_LEAK\n\
         #error \"plugin runtime_dep must not leak into suite\"\n\
         #endif\n\
         #include <nomake/tests.h>\n\
         #include <dlfcn.h>\n\
         #include <sys/wait.h>\n\
         #include <unistd.h>\n\
         #include <string.h>\n\
         TEST(runs_helper_and_loads_plugin) {\n\
             char path[4096];\n\
             ssize_t n = readlink(\"/proc/self/exe\", path, sizeof(path) - 1);\n\
             TEST_REQUIRE(n > 0);\n\
             path[n] = 0;\n\
             char* sep = strrchr(path, '/');\n\
             TEST_REQUIRE(sep != NULL);\n\
             strcpy(sep + 1, \"helper\");\n\
             pid_t pid = fork();\n\
             TEST_REQUIRE(pid >= 0);\n\
             if (pid == 0) { execl(path, path, (char*)NULL); _exit(127); }\n\
             int status = 0;\n\
             TEST_REQUIRE(waitpid(pid, &status, 0) == pid);\n\
             TEST_CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 42);\n\
             strcpy(sep + 1, \"libplugin.so\");\n\
             void* mod = dlopen(path, RTLD_NOW);\n\
             TEST_REQUIRE(mod != NULL);\n\
             typedef int (*Fn)();\n\
             Fn fn = (Fn)dlsym(mod, \"plugin_value\");\n\
             TEST_REQUIRE(fn != NULL);\n\
             TEST_CHECK(fn() == 7);\n\
             dlclose(mod);\n\
         }\n"
    };
    sandbox.write("ws/suite/src/t.cpp", suite_src);

    // Focused `nomake test suite` from a clean build builds `helper` and `plugin` before launching `suite`.
    let first = sandbox.nomake("ws", &["test", "suite"], None);
    if text(&first).contains("no C++ compiler found") {
        return;
    }
    assert!(first.status.success(), "{}", text(&first));
    assert!(
        text(&first).contains("1 test(s) passed"),
        "{}",
        text(&first)
    );

    // Cleaning `helper` and `plugin` and re-running `nomake test suite` rebuilds both before launch.
    let cleaned_helper = sandbox.nomake("ws", &["clean", "helper"], None);
    assert!(cleaned_helper.status.success(), "{}", text(&cleaned_helper));
    let cleaned_plugin = sandbox.nomake("ws", &["clean", "plugin"], None);
    assert!(cleaned_plugin.status.success(), "{}", text(&cleaned_plugin));
    let second = sandbox.nomake("ws", &["test", "suite"], None);
    assert!(second.status.success(), "{}", text(&second));
    assert!(
        text(&second).contains("1 test(s) passed"),
        "{}",
        text(&second)
    );
}

#[cfg(windows)]
#[test]
fn windows_release_build_emits_and_tracks_pdb() {
    let sandbox = Sandbox::new("release pdb");
    sandbox.write(
        "app/nomake.toml",
        "[package]\nname = \"app\"\ntype = \"executable\"\n",
    );
    sandbox.write("app/src/main.cpp", "int main() { return 0; }\n");

    let first = sandbox.nomake("app", &["build", "-r"], None);
    if text(&first).contains("no C++ compiler found") {
        return;
    }
    assert!(first.status.success(), "{}", text(&first));
    let pdb = sandbox.root.join("app/build/x64-release/app.pdb");
    assert!(sandbox.exists("app/build/x64-release/app.exe"));
    assert!(
        fs::metadata(&pdb).is_ok_and(|m| m.len() > 0),
        "expected non-empty release PDB at {}",
        pdb.display()
    );

    let noop = sandbox.nomake("app", &["build", "-r"], None);
    assert!(noop.status.success(), "{}", text(&noop));
    assert!(text(&noop).contains("up to date"), "{}", text(&noop));

    // Removing the PDB must trigger a relink to regenerate it.
    fs::remove_file(&pdb).unwrap();
    let relink = sandbox.nomake("app", &["build", "-r"], None);
    assert!(relink.status.success(), "{}", text(&relink));
    assert!(pdb.is_file(), "expected PDB to be regenerated");
}

#[test]
fn workspace_deps_link_false_and_output_subdir_layout() {
    let sandbox = Sandbox::new("ws deps link_false subdir");
    sandbox.write(
        "extlib/nomake.toml",
        "[package]\nname = \"extlib\"\ntype = \"static\"\n",
    );
    sandbox.write("extlib/include/extlib.h", "#pragma once\ninline int ext_val() { return 10; }\n");
    sandbox.write("extlib/src/ext.cpp", "#include <extlib.h>\nint ext_link_fn() { return ext_val(); }\n");

    sandbox.write(
        "ws/nomake.toml",
        "[workspace]\nprimary = \"app\"\nmembers = [\"app\", \"plugin\", \"helper\", \"suite\"]\n\
         [workspace.dependencies]\nextlib = { path = \"../extlib\" }\n",
    );
    sandbox.write(
        "ws/plugin/nomake.toml",
        "[package]\nname = \"plugin\"\ntype = \"shared\"\n\
         [build]\npublic_defines = [\"PLUGIN_LEAK=1\"]\noutput_subdir = \"plugins\"\n",
    );
    let plugin_src = if cfg!(windows) {
        "extern \"C\" __declspec(dllexport) int plugin_fn() { return 7; }\n"
    } else {
        "extern \"C\" int plugin_fn() { return 7; }\n"
    };
    sandbox.write("ws/plugin/src/p.cpp", plugin_src);

    sandbox.write(
        "ws/helper/nomake.toml",
        "[package]\nname = \"helper\"\ntype = \"executable\"\n[build]\noutput_subdir = \"tools\"\n",
    );
    sandbox.write("ws/helper/src/h.cpp", "int main() { return 25; }\n");

    sandbox.write(
        "ws/suite/nomake.toml",
        "[package]\nname = \"suite\"\ntype = \"test\"\n[dependencies]\nextlib = { workspace = true }\n",
    );
    sandbox.write(
        "ws/suite/src/t.cpp",
        "#include <nomake/tests.h>\n#include <extlib.h>\nTEST(ok) { TEST_CHECK(ext_val() == 10); }\n",
    );

    sandbox.write(
        "ws/app/nomake.toml",
        "[package]\nname = \"app\"\ntype = \"executable\"\n\
         [dependencies]\n\
         extlib = { workspace = true }\n\
         plugin = { workspace = true, link = false }\n\
         helper = { workspace = true, link = false }\n",
    );
    let app_src = if cfg!(windows) {
        "#ifdef PLUGIN_LEAK\n#error \"plugin must not leak\"\n#endif\n\
         #include <extlib.h>\n\
         #define WIN32_LEAN_AND_MEAN\n#include <windows.h>\n#include <cstring>\n#include <cstdio>\n\
         int ext_link_fn();\n\
         int main() {\n\
             char path[MAX_PATH];\n\
             DWORD n = GetModuleFileNameA(NULL, path, MAX_PATH);\n\
             if (n == 0) return 1;\n\
             char* sep = std::strrchr(path, '\\\\');\n\
             if (!sep) return 1;\n\
             std::strcpy(sep + 1, \"plugins\\\\plugin.dll\");\n\
             HMODULE mod = LoadLibraryA(path);\n\
             if (!mod) return 2;\n\
             typedef int (*Fn)();\n\
             Fn fn = (Fn)GetProcAddress(mod, \"plugin_fn\");\n\
             if (!fn) return 3;\n\
             int pv = fn();\n\
             FreeLibrary(mod);\n\
             std::strcpy(sep + 1, \"tools\\\\helper.exe\");\n\
             STARTUPINFOA si = {}; si.cb = sizeof(si);\n\
             PROCESS_INFORMATION pi = {};\n\
             if (!CreateProcessA(path, NULL, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 4;\n\
             WaitForSingleObject(pi.hProcess, 5000);\n\
             DWORD code = 0;\n\
             GetExitCodeProcess(pi.hProcess, &code);\n\
             CloseHandle(pi.hThread); CloseHandle(pi.hProcess);\n\
             int sum = ext_link_fn() + pv + (int)code;\n\
             std::printf(\"sum=%d\\n\", sum);\n\
             return sum == 42 ? 0 : 5;\n\
         }\n"
    } else {
        let plugin_rel = if cfg!(target_os = "macos") {
            "plugins/libplugin.dylib"
        } else {
            "plugins/libplugin.so"
        };
        format!(
            "#ifdef PLUGIN_LEAK\n#error \"plugin must not leak\"\n#endif\n\
             #include <extlib.h>\n\
             #include <dlfcn.h>\n#include <sys/wait.h>\n#include <unistd.h>\n\
             #include <cstring>\n#include <cstdio>\n\
             int ext_link_fn();\n\
             int main(int argc, char** argv) {{\n\
                 char path[4096];\n\
                 const char* self = argv[0];\n\
                 std::snprintf(path, sizeof(path), \"%s\", self);\n\
                 char* sep = std::strrchr(path, '/');\n\
                 if (!sep) return 1;\n\
                 std::strcpy(sep + 1, \"{plugin_rel}\");\n\
                 void* mod = dlopen(path, RTLD_NOW);\n\
                 if (!mod) return 2;\n\
                 typedef int (*Fn)();\n\
                 Fn fn = (Fn)dlsym(mod, \"plugin_fn\");\n\
                 if (!fn) return 3;\n\
                 int pv = fn();\n\
                 dlclose(mod);\n\
                 std::strcpy(sep + 1, \"tools/helper\");\n\
                 pid_t pid = fork();\n\
                 if (pid < 0) return 4;\n\
                 if (pid == 0) {{ execl(path, path, (char*)NULL); _exit(127); }}\n\
                 int status = 0;\n\
                 if (waitpid(pid, &status, 0) != pid) return 4;\n\
                 int hv = WIFEXITED(status) ? WEXITSTATUS(status) : -1;\n\
                 int sum = ext_link_fn() + pv + hv;\n\
                 std::printf(\"sum=%d\\n\", sum);\n\
                 return sum == 42 ? 0 : 5;\n\
             }}\n"
        )
        .leak()
    };
    sandbox.write("ws/app/src/main.cpp", app_src);

    let run = sandbox.nomake("ws", &["run"], None);
    if text(&run).contains("no C++ compiler found") {
        return;
    }
    assert!(run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("sum=42"), "{}", text(&run));

    let cfg_dir = fs::read_dir(sandbox.root.join("ws/build"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir() && p.file_name().is_some_and(|n| n != "vs"))
        .unwrap();
    let plugin_file = if cfg!(windows) {
        "plugins/plugin.dll"
    } else if cfg!(target_os = "macos") {
        "plugins/libplugin.dylib"
    } else {
        "plugins/libplugin.so"
    };
    let helper_file = if cfg!(windows) {
        "tools/helper.exe"
    } else {
        "tools/helper"
    };
    let suite_file = if cfg!(windows) {
        "tests/suite.exe"
    } else {
        "tests/suite"
    };
    assert!(cfg_dir.join(plugin_file).is_file());
    assert!(cfg_dir.join(helper_file).is_file());
    assert!(!cfg_dir.join(suite_file).exists());

    let tested = sandbox.nomake("ws", &["test"], None);
    assert!(tested.status.success(), "{}", text(&tested));
    assert!(cfg_dir.join(suite_file).is_file());

    assert!(sandbox.nomake("ws", &["clean", "plugin"], None).status.success());
    assert!(!cfg_dir.join(plugin_file).exists());
    assert!(sandbox.nomake("ws", &["clean", "suite"], None).status.success());
    assert!(!cfg_dir.join(suite_file).exists());
}

#[test]
fn quiet_non_tty_build_caps_error_output_and_verbose_shows_all() {
    let sandbox = Sandbox::new("quiet error cap");
    sandbox.write(
        "app/nomake.toml",
        "[package]\nname = \"app\"\ntype = \"executable\"\n",
    );
    let mut bad = String::new();
    for i in 0..60 {
        bad.push_str(&format!("int fn_{i}(void) {{ return unknown_sym_{i}; }}\n"));
    }
    bad.push_str("int main(void) { return 0; }\n");
    sandbox.write("app/src/main.c", &bad);

    let quiet = sandbox.nomake("app", &["build"], None);
    let qout = text(&quiet);
    if qout.contains("no C++ compiler found") {
        return;
    }
    assert!(!quiet.status.success(), "{qout}");
    assert!(qout.contains("FAILED:"), "{qout}");
    assert!(qout.contains("more lines omitted)"), "{qout}");
    assert!(qout.contains("Build failed."), "{qout}");
    assert!(!qout.contains("[1/"), "quiet mode should not print step headers:\n{qout}");

    let verbose = sandbox.nomake("app", &["build", "-v"], None);
    let vout = text(&verbose);
    assert!(!verbose.status.success(), "{vout}");
    assert!(vout.contains("[1/"), "verbose mode should print step headers:\n{vout}");
    assert!(!vout.contains("more lines omitted)"), "verbose mode must not truncate:\n{vout}");
}
