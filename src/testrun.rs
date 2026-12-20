//! `nomake test`: builds the packages of type `test` and runs each one. A test passes when it exits with 0.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::cursor::{MoveToColumn, MoveUp};
use ratatui::crossterm::queue;
use ratatui::crossterm::style::{Color, ResetColor, SetForegroundColor};
use ratatui::crossterm::terminal::{self, Clear, ClearType};

use crate::commands::{self, BuildOpts};
use crate::config::{TestConfig, DEFAULT_TEST_TIMEOUT};
use crate::toolchain::Launch;
use crate::workspace::Project;
use crate::Result;

/// Maximum time to wait for stdout/stderr drain threads after a test process exits normally.
/// On a normal direct exit the OS closes the pipe immediately and readers hit EOF within
/// microseconds; this cap prevents a descendant that inherited stdio handles from stalling
/// parallel test execution.
const NORMAL_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Maximum time to wait for stdout/stderr drain threads after killing a timed-out test.
const TIMEOUT_DRAIN_GRACE: Duration = Duration::from_millis(50);

/// Refresh cadence for the live TTY progress view.
const LIVE_TICK: Duration = Duration::from_millis(80);

/// Minimum interval between non-forced event-driven redraws to prevent flicker under rapid completions.
const MIN_DRAW_INTERVAL: Duration = Duration::from_millis(33);

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const MIN_LIVE_COLS: u16 = 20;
const MIN_LIVE_ROWS: u16 = 2;

pub struct Test {
    pub name: String,
    pub dir: PathBuf,
    pub config: TestConfig,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Passed,
    Failed(Option<i32>),
    TimedOut(u64),
    LaunchFailed(String),
}

impl Outcome {
    fn passed(&self) -> bool {
        matches!(self, Outcome::Passed)
    }

    fn status_label(&self) -> &'static str {
        match self {
            Outcome::Passed => "PASS",
            Outcome::Failed(_) | Outcome::LaunchFailed(_) => "FAIL",
            Outcome::TimedOut(_) => "TIMEOUT",
        }
    }
}

struct TestSpec<'a> {
    name: &'a str,
    dir: &'a Path,
    artifact: &'a Path,
    launch: &'a Launch,
    args: &'a [String],
    timeout: u64,
}

struct TestResult {
    outcome: Outcome,
    output: String,
    elapsed: Duration,
}

enum Event {
    Started { index: usize, started_at: Instant },
    Finished { index: usize, result: TestResult },
}

type Sink = Arc<Mutex<Vec<u8>>>;

fn drain<R: Read + Send + 'static>(
    mut from: R,
    sink: Sink,
    done: mpsc::Sender<()>,
    stopped: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while !stopped.load(Ordering::Relaxed) {
            match from.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&chunk[..count]);
                }
            }
        }
        let _ = done.send(());
    });
}

/// Runs one test executable in its package folder with stdout/stderr captured and bounded
/// timeout + pipe-drain handling. Launch errors are returned as `Outcome::LaunchFailed` so
/// sibling tests still complete.
fn run_one(spec: &TestSpec<'_>, extra: &[String]) -> TestResult {
    let start = Instant::now();
    let launch_err = |msg: String| TestResult {
        outcome: Outcome::LaunchFailed(msg),
        output: String::new(),
        elapsed: start.elapsed(),
    };
    let mut command = match spec.launch.command() {
        Ok(cmd) => cmd,
        Err(err) => return launch_err(err.to_string()),
    };
    command
        .args(spec.args)
        .args(extra)
        .current_dir(spec.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return launch_err(format!("cannot start {}: {err}", spec.artifact.display())),
    };
    let sink: Sink = Arc::default();
    let (done_tx, done_rx) = mpsc::channel();
    let stopped = Arc::new(AtomicBool::new(false));
    drain(
        child.stdout.take().unwrap(),
        sink.clone(),
        done_tx.clone(),
        stopped.clone(),
    );
    drain(
        child.stderr.take().unwrap(),
        sink.clone(),
        done_tx,
        stopped.clone(),
    );
    let limit = spec.timeout;
    let deadline = Instant::now() + Duration::from_secs(limit);
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Outcome::Passed
                } else {
                    Outcome::Failed(status.code())
                };
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                break Outcome::LaunchFailed(format!(
                    "failed waiting for {}: {err}",
                    spec.artifact.display()
                ));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Outcome::TimedOut(limit);
        }
        thread::sleep(Duration::from_millis(10));
    };
    let grace = if matches!(outcome, Outcome::TimedOut(_)) {
        TIMEOUT_DRAIN_GRACE
    } else {
        NORMAL_DRAIN_GRACE
    };
    // Wait briefly for buffered trailing output; if a descendant kept stdout/stderr open,
    // stop waiting after the grace period so this worker slot is not stalled.
    let drain_deadline = Instant::now() + grace;
    for _ in 0..2 {
        let Some(rem) = drain_deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if done_rx.recv_timeout(rem).is_err() {
            break;
        }
    }
    stopped.store(true, Ordering::Relaxed);
    let output = String::from_utf8_lossy(&sink.lock().unwrap()).into_owned();
    TestResult {
        outcome,
        output,
        elapsed: start.elapsed(),
    }
}

fn effective_jobs(requested: Option<usize>, test_count: usize) -> usize {
    let default_jobs = || thread::available_parallelism().map_or(1, |count| count.get());
    requested
        .unwrap_or_else(default_jobs)
        .max(1)
        .min(test_count.max(1))
}

fn detect_terminal_caps() -> (bool, bool) {
    let ci = std::env::var("CI")
        .ok()
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    let dumb = std::env::var("TERM")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("dumb"));
    if !io::stdout().is_terminal() || ci || dumb {
        return (false, false);
    }
    let live =
        terminal::size().is_ok_and(|(cols, rows)| cols >= MIN_LIVE_COLS && rows >= MIN_LIVE_ROWS);
    let color = !std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    (live, color)
}

fn format_mins(secs: f64) -> String {
    let total_tenths = (secs * 10.0).round() as u64;
    let mins = total_tenths / 600;
    let rem = (total_tenths % 600) as f64 / 10.0;
    format!("{mins}m{rem:04.1}s")
}

fn format_live_elapsed(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 59.95 {
        format!("{secs:.1}s")
    } else {
        format_mins(secs)
    }
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis())
    } else if secs < 59.995 {
        format!("{secs:.2}s")
    } else {
        format_mins(secs)
    }
}

fn truncate_cols(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if text.chars().count() <= max_cols {
        return text.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_cols - 1).collect();
    out.push('…');
    out
}

/// Renders the inline live status block (header + one spinner line per visible running test).
/// Each line is truncated to `cols - 1` so terminal auto-wrap cannot corrupt cursor-up redraws.
fn render_live_frame(
    total: usize,
    finished: usize,
    running: &[(&str, Duration)],
    name_width: usize,
    tick: usize,
    cols: u16,
    rows: u16,
) -> Vec<String> {
    let max_cols = cols.saturating_sub(1) as usize;
    let queued = total.saturating_sub(finished + running.len());
    let header = format!(
        "Tests  {finished}/{total} finished · {} running · {queued} queued",
        running.len()
    );
    let mut lines = vec![truncate_cols(&header, max_cols)];
    let avail_rows = (rows as usize).saturating_sub(1);
    if running.is_empty() || avail_rows == 0 {
        return lines;
    }
    let overflow = running.len() > avail_rows;
    let shown = if overflow {
        avail_rows - 1
    } else {
        running.len()
    };
    let spinner = SPINNER[tick % SPINNER.len()];
    let capped_name_w = name_width.min(max_cols.saturating_sub(14));
    for &(name, elapsed) in &running[..shown] {
        let line = format!(
            "  {spinner} {name:<capped_name_w$}  {}",
            format_live_elapsed(elapsed)
        );
        lines.push(truncate_cols(&line, max_cols));
    }
    if overflow {
        let tail = if shown == 0 {
            format!("  ... {} running", running.len())
        } else {
            format!("  ... and {} more running", running.len() - shown)
        };
        lines.push(truncate_cols(&tail, max_cols));
    }
    lines
}

/// Physical terminal rows occupied by previously written logical lines after any terminal width
/// reflow, so `MoveUp` still reaches the top of the live block when the terminal narrows.
fn physical_rows(widths: &[usize], cols: u16) -> u16 {
    let c = (cols as usize).max(1);
    widths
        .iter()
        .map(|&w| w.max(1).div_ceil(c))
        .sum::<usize>()
        .min(u16::MAX as usize) as u16
}

/// Owns the inline live redraw region on stdout without changing persistent terminal modes
/// (no cursor hide/show, so Ctrl+C or abort never leaves the terminal in a broken state).
struct LiveTerminal {
    enabled: bool,
    prev_widths: Vec<usize>,
    last_draw: Option<Instant>,
    buf: Vec<u8>,
}

impl LiveTerminal {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            prev_widths: Vec::new(),
            last_draw: None,
            buf: Vec::with_capacity(512),
        }
    }

    fn draw(&mut self, lines: &[String], cols: u16, force: bool) {
        if !self.enabled || lines.is_empty() {
            return;
        }
        if !force && self.last_draw.is_some_and(|t| t.elapsed() < MIN_DRAW_INTERVAL) {
            return;
        }
        if self.draw_to(&mut io::stdout().lock(), lines, cols).is_err() {
            let _ = self.clear(cols);
            self.enabled = false;
        } else {
            self.last_draw = Some(Instant::now());
        }
    }

    fn draw_to(&mut self, out: &mut impl Write, lines: &[String], cols: u16) -> io::Result<()> {
        self.buf.clear();
        self.buf.write_all(SYNC_BEGIN)?;
        if !self.prev_widths.is_empty() {
            let up = physical_rows(&self.prev_widths, cols).saturating_sub(1);
            if up > 0 {
                queue!(self.buf, MoveUp(up))?;
            }
            queue!(self.buf, MoveToColumn(0))?;
        }
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                self.buf.write_all(b"\r\n")?;
            }
            self.buf.write_all(line.as_bytes())?;
            queue!(self.buf, Clear(ClearType::UntilNewLine))?;
        }
        queue!(self.buf, Clear(ClearType::FromCursorDown))?;
        self.buf.write_all(SYNC_END)?;
        out.write_all(&self.buf)?;
        out.flush()?;
        self.prev_widths = lines.iter().map(|l| l.chars().count()).collect();
        Ok(())
    }

    fn clear(&mut self, cols: u16) -> io::Result<()> {
        self.clear_to(&mut io::stdout().lock(), cols)
    }

    fn clear_to(&mut self, out: &mut impl Write, cols: u16) -> io::Result<()> {
        if self.prev_widths.is_empty() {
            return Ok(());
        }
        self.buf.clear();
        self.buf.write_all(SYNC_BEGIN)?;
        let up = physical_rows(&self.prev_widths, cols).saturating_sub(1);
        if up > 0 {
            queue!(self.buf, MoveUp(up))?;
        }
        queue!(self.buf, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        self.buf.write_all(SYNC_END)?;
        out.write_all(&self.buf)?;
        out.flush()?;
        self.prev_widths.clear();
        Ok(())
    }
}

impl Drop for LiveTerminal {
    fn drop(&mut self) {
        if !self.prev_widths.is_empty() {
            let cols = terminal::size().map_or(80, |(c, _)| c);
            let _ = self.clear(cols);
        }
    }
}

fn case_summary(output: &str) -> Option<&str> {
    output
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("tests: "))
}

fn row_detail(outcome: &Outcome, output: &str) -> String {
    let summary = case_summary(output);
    let with_summary = |tag: String| match summary {
        Some(s) => format!("{s} ({tag})"),
        None => tag,
    };
    match outcome {
        Outcome::Passed => summary.unwrap_or_default().to_string(),
        Outcome::Failed(Some(code)) => with_summary(format!("exit code {code}")),
        Outcome::Failed(None) => with_summary("terminated by signal".into()),
        Outcome::TimedOut(limit) => with_summary(format!("timed out after {limit}s")),
        Outcome::LaunchFailed(msg) => msg.clone(),
    }
}

/// Writes aligned workspace-ordered rows, failed (or `-v`) output blocks, and the aggregate
/// summary directly to `out`/`err`. Returns `true` when every test passed.
fn write_report<W: Write, E: Write>(
    names: &[&str],
    results: &[TestResult],
    wall_elapsed: Duration,
    verbose: bool,
    color: bool,
    out: &mut W,
    err: &mut E,
) -> io::Result<bool> {
    let name_w = names.iter().map(|n| n.len()).max().unwrap_or(0);
    let durations: Vec<String> = results.iter().map(|r| format_duration(r.elapsed)).collect();
    let dur_w = durations.iter().map(|d| d.len()).max().unwrap_or(0).max(6);

    let mut passed_count = 0usize;
    let mut failed_count = 0usize;
    let mut timeout_count = 0usize;
    let mut failed_names = Vec::new();

    for ((&name, res), dur) in names.iter().zip(results).zip(&durations) {
        let passed = res.outcome.passed();
        write!(out, "  ")?;
        if color {
            let fg = if passed { Color::Green } else { Color::Red };
            queue!(out, SetForegroundColor(fg))?;
            write!(out, "{:<7}", res.outcome.status_label())?;
            queue!(out, ResetColor)?;
        } else {
            write!(out, "{:<7}", res.outcome.status_label())?;
        }
        let detail = row_detail(&res.outcome, &res.output);
        if detail.is_empty() {
            writeln!(out, "  {name:<name_w$}  {dur:>dur_w$}")?;
        } else {
            writeln!(out, "  {name:<name_w$}  {dur:>dur_w$}  {detail}")?;
        }
        match &res.outcome {
            Outcome::Passed => passed_count += 1,
            Outcome::TimedOut(_) => {
                timeout_count += 1;
                failed_names.push(name);
            }
            Outcome::Failed(_) | Outcome::LaunchFailed(_) => {
                failed_count += 1;
                failed_names.push(name);
            }
        }
    }

    for (&name, res) in names.iter().zip(results) {
        let trimmed = res.output.trim_end();
        if (!res.outcome.passed() || verbose) && !trimmed.is_empty() {
            writeln!(out, "\n---- {name} output ----\n{trimmed}\n----")?;
        }
    }

    let total = names.len();
    let wall = format_duration(wall_elapsed);
    let all_passed = failed_count == 0 && timeout_count == 0;
    writeln!(out)?;
    out.flush()?;
    if all_passed {
        writeln!(out, "nomake: {total} test(s) passed in {wall}")?;
        out.flush()?;
    } else {
        let mut parts = vec![format!("{passed_count} passed")];
        if failed_count > 0 {
            parts.push(format!("{failed_count} failed"));
        }
        if timeout_count > 0 {
            parts.push(format!("{timeout_count} timed out"));
        }
        writeln!(
            err,
            "nomake: {} ({total} test(s)) in {wall}: {}",
            parts.join(", "),
            failed_names.join(", ")
        )?;
        err.flush()?;
    }
    Ok(all_passed)
}

/// Runs `specs` using `worker_count` parallel workers (1 = serial) with optional live TTY UI.
/// Returns `(results_in_workspace_order, wall_elapsed)`.
fn execute_specs(
    specs: &[TestSpec<'_>],
    extra: &[String],
    worker_count: usize,
    live_enabled: bool,
) -> (Vec<TestResult>, Duration) {
    let total = specs.len();
    let wall_start = Instant::now();
    let next_idx = AtomicUsize::new(0);
    let mut results: Vec<Option<TestResult>> = (0..total).map(|_| None).collect();
    let mut running: Vec<Option<Instant>> = vec![None; total];
    let mut finished = 0usize;
    let name_width = specs.iter().map(|s| s.name.len()).max().unwrap_or(0);

    let mut live = LiveTerminal::new(live_enabled);
    let mut tick = 0usize;

    let redraw = |live: &mut LiveTerminal,
                  finished: usize,
                  running: &[Option<Instant>],
                  tick: usize,
                  force: bool| {
        if !live.enabled {
            return;
        }
        let Ok((cols, rows)) = terminal::size() else {
            let _ = live.clear(80);
            live.enabled = false;
            return;
        };
        if cols < MIN_LIVE_COLS || rows < MIN_LIVE_ROWS {
            let _ = live.clear(cols);
            return;
        }
        let now = Instant::now();
        let active: Vec<(&str, Duration)> = running
            .iter()
            .enumerate()
            .filter_map(|(i, started)| {
                started.map(|t| (specs[i].name, now.saturating_duration_since(t)))
            })
            .collect();
        let frame = render_live_frame(total, finished, &active, name_width, tick, cols, rows);
        live.draw(&frame, cols, force);
    };

    let apply = |evt: Event,
                 running: &mut [Option<Instant>],
                 results: &mut [Option<TestResult>],
                 finished: &mut usize| match evt {
        Event::Started { index, started_at } => running[index] = Some(started_at),
        Event::Finished { index, result } => {
            running[index] = None;
            results[index] = Some(result);
            *finished += 1;
        }
    };

    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<Event>();
        for _ in 0..worker_count {
            let tx = tx.clone();
            let next_idx = &next_idx;
            scope.spawn(move || loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= total {
                    break;
                }
                let _ = tx.send(Event::Started {
                    index: idx,
                    started_at: Instant::now(),
                });
                let result = run_one(&specs[idx], extra);
                let _ = tx.send(Event::Finished { index: idx, result });
            });
        }
        drop(tx);

        redraw(&mut live, finished, &running, tick, true);

        while finished < total {
            let evt = if live.enabled {
                match rx.recv_timeout(LIVE_TICK) {
                    Ok(evt) => evt,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        tick = tick.wrapping_add(1);
                        redraw(&mut live, finished, &running, tick, true);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(evt) => evt,
                    Err(_) => break,
                }
            };
            apply(evt, &mut running, &mut results, &mut finished);
            while let Ok(more) = rx.try_recv() {
                apply(more, &mut running, &mut results, &mut finished);
            }
            redraw(&mut live, finished, &running, tick, finished == total);
        }
    });

    drop(live);

    let wall_elapsed = wall_start.elapsed();
    let final_results = results
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| TestResult {
                outcome: Outcome::LaunchFailed("internal: test worker exited unexpectedly".into()),
                output: String::new(),
                elapsed: Duration::ZERO,
            })
        })
        .collect();
    (final_results, wall_elapsed)
}

/// Builds `tests` as one graph and runs them in parallel (bounded by `-j`, default all cores);
/// `extra` goes to every test after its own `args`. The result is the exit code: 0 when every test passed.
pub fn run(project: &Project, opts: &BuildOpts, tests: &[Test], extra: &[String]) -> Result<i32> {
    if tests.is_empty() {
        bail!("no test packages (set type = \"test\")");
    }
    let test_dirs: Vec<PathBuf> = tests.iter().map(|test| test.dir.clone()).collect();
    let built = commands::build_roots(project, &test_dirs, opts)?;
    if !built.ok {
        return Ok(1);
    }

    let mut specs = Vec::with_capacity(tests.len());
    for test in tests {
        let Some(target) = built
            .targets
            .iter()
            .find(|target| target.pkg_dir == test.dir)
        else {
            bail!("internal: no build output for test '{}'", test.name);
        };
        let Some(launch) = &target.launch else {
            bail!("internal: test '{}' is not runnable", test.name);
        };
        specs.push(TestSpec {
            name: &test.name,
            dir: &test.dir,
            artifact: &target.artifact,
            launch,
            args: &test.config.args,
            timeout: test.config.timeout.unwrap_or(DEFAULT_TEST_TIMEOUT),
        });
    }

    let workers = effective_jobs(opts.jobs, specs.len());
    let (live_enabled, color_enabled) = detect_terminal_caps();

    println!();
    let (results, wall_elapsed) = execute_specs(&specs, extra, workers, live_enabled);

    let names: Vec<&str> = specs.iter().map(|s| s.name).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let all_passed = write_report(
        &names,
        &results,
        wall_elapsed,
        opts.verbose,
        color_enabled,
        &mut stdout,
        &mut stderr,
    )?;

    Ok(if all_passed { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_jobs_clamps_and_bounds_to_test_count() {
        assert_eq!(effective_jobs(Some(1), 5), 1);
        assert_eq!(effective_jobs(Some(0), 5), 1);
        assert_eq!(effective_jobs(Some(8), 3), 3);
        assert_eq!(effective_jobs(Some(2), 10), 2);
        let default = effective_jobs(None, 100);
        assert!(default >= 1);
        assert_eq!(effective_jobs(None, 1), 1);
    }

    #[test]
    fn live_frame_renders_header_spinners_and_truncates_to_terminal_bounds() {
        let running = vec![
            ("alpha", Duration::from_millis(450)),
            ("beta_long_package_name", Duration::from_millis(12_300)),
            ("gamma", Duration::from_millis(62_340)),
        ];
        let lines = render_live_frame(14, 8, &running, 22, 1, 80, 10);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "Tests  8/14 finished · 3 running · 3 queued");
        assert!(lines[1].contains("⠙") && lines[1].contains("alpha") && lines[1].contains("0.5s"));
        assert!(lines[2].contains("beta_long_package_name") && lines[2].contains("12.3s"));
        assert!(lines[3].contains("gamma") && lines[3].contains("1m02.3s"));

        // Height overflow: 3 rows total => header + 1 visible running + 1 overflow line.
        let tight_h = render_live_frame(14, 8, &running, 22, 0, 80, 3);
        assert_eq!(tight_h.len(), 3);
        assert!(tight_h[1].contains("alpha"));
        assert_eq!(tight_h[2], "  ... and 2 more running");

        // Extreme height (2 rows): header + compact running count.
        let two_rows = render_live_frame(14, 8, &running, 22, 0, 80, 2);
        assert_eq!(two_rows.len(), 2);
        assert_eq!(two_rows[1], "  ... 3 running");

        // No running tests: header only.
        let idle = render_live_frame(4, 4, &[], 10, 0, 80, 10);
        assert_eq!(idle, vec!["Tests  4/4 finished · 0 running · 0 queued"]);

        // Width truncation: every line strictly fits in cols - 1 so no terminal auto-wrap occurs.
        let narrow = render_live_frame(14, 8, &running, 22, 0, 24, 5);
        for line in &narrow {
            assert!(
                line.chars().count() <= 23,
                "line exceeded 23 cols: {line:?}"
            );
        }
    }

    #[test]
    fn live_terminal_accounts_for_narrowing_reflow_and_never_hides_cursor() {
        let mut live = LiveTerminal::new(true);
        let wide_frame = vec![
            "Tests  8/14 finished · 2 running · 4 queued".to_string(), // 43 chars
            "  ⠋ short_pkg      0.4s".to_string(),                     // 23 chars
            "  ⠋ longer_pkg_name_here  12.3s".to_string(),             // 31 chars
        ];
        let mut first = Vec::new();
        live.draw_to(&mut first, &wide_frame, 80).unwrap();
        let first_s = String::from_utf8(first).unwrap();
        assert!(first_s.starts_with("\x1b[?2026h"), "{first_s:?}");
        assert!(first_s.ends_with("\x1b[?2026l"), "{first_s:?}");
        assert!(!first_s.contains("\x1b[2K"), "must overwrite in place instead of clearing full line");
        assert!(first_s.contains("\x1b[K") || first_s.contains("\x1b[0K"), "{first_s:?}");
        assert!(!first_s.contains("\x1b[?25l"), "must not hide cursor");
        assert!(!first_s.contains("\x1b[?25h"), "must not toggle cursor");

        // Narrow terminal from 80 -> 30: prior rows reflow to ceil(43/30)=2, ceil(23/30)=1, ceil(31/30)=2
        // => 5 physical rows => MoveUp(4) (`\x1b[4A`), NOT logical MoveUp(2).
        let narrow_frame = vec!["Tests  9/14 finished · 1 running".to_string()];
        let mut second = Vec::new();
        live.draw_to(&mut second, &narrow_frame, 30).unwrap();
        let second_s = String::from_utf8(second).unwrap();
        assert!(
            second_s.starts_with("\x1b[?2026h\x1b[4A"),
            "expected SYNC_BEGIN + MoveUp(4) after reflow, got: {second_s:?}"
        );
        assert!(second_s.ends_with("\x1b[?2026l"), "{second_s:?}");
        assert!(!second_s.contains("\x1b[2K"));
        assert!(second_s.contains("\x1b[J") || second_s.contains("\x1b[0J"));
        assert!(!second_s.contains("\x1b[?25l") && !second_s.contains("\x1b[?25h"));

        // Clear after narrowing further to 20: prior single line (32 chars) reflows to 2 physical rows => MoveUp(1).
        let mut cleared = Vec::new();
        live.clear_to(&mut cleared, 20).unwrap();
        let cleared_s = String::from_utf8(cleared).unwrap();
        assert!(
            cleared_s.starts_with("\x1b[?2026h\x1b[1A"),
            "expected SYNC_BEGIN + MoveUp(1) on clear after reflow, got: {cleared_s:?}"
        );
        assert!(cleared_s.ends_with("\x1b[?2026l"), "{cleared_s:?}");
        assert!(cleared_s.contains("\x1b[J") || cleared_s.contains("\x1b[0J"));
        assert!(live.prev_widths.is_empty());
    }

    #[test]
    fn report_formats_aligned_rows_blocks_and_plain_summary_without_ansi() {
        let names = ["core", "parser_suite", "hang_test", "missing_bin"];
        let results = vec![
            TestResult {
                outcome: Outcome::Passed,
                output: "ok line\ntests: 3 passed, 0 failed, 0 skipped\n".into(),
                elapsed: Duration::from_millis(18),
            },
            TestResult {
                outcome: Outcome::Failed(Some(1)),
                output: "FAIL boom\ntests: 1 passed, 1 failed, 0 skipped\n".into(),
                elapsed: Duration::from_millis(1450),
            },
            TestResult {
                outcome: Outcome::TimedOut(5),
                output: "stuck...\n".into(),
                elapsed: Duration::from_secs(5),
            },
            TestResult {
                outcome: Outcome::LaunchFailed("cannot start missing_bin".into()),
                output: String::new(),
                elapsed: Duration::from_millis(2),
            },
        ];

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let all_passed = write_report(
            &names,
            &results,
            Duration::from_millis(5010),
            false,
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(!all_passed);
        let out_text = String::from_utf8(out).unwrap();
        let err_text = String::from_utf8(err).unwrap();
        assert!(!out_text.contains('\x1b'), "plain output must have no ANSI");
        assert!(!err_text.contains('\x1b'), "plain stderr must have no ANSI");
        assert!(out_text.contains("  PASS     core "));
        assert!(out_text.contains("  FAIL     parser_suite "));
        assert!(out_text.contains("  TIMEOUT  hang_test "));
        assert!(out_text.contains("  FAIL     missing_bin "));
        assert!(!out_text.contains("---- core output ----"));
        assert!(out_text.contains("---- parser_suite output ----"));
        assert!(out_text.contains("---- hang_test output ----"));
        assert_eq!(
            err_text.trim(),
            "nomake: 1 passed, 2 failed, 1 timed out (4 test(s)) in 5.01s: parser_suite, hang_test, missing_bin"
        );

        // Color + verbose mode styles status labels and includes passing output blocks.
        let (mut color_out, mut color_err) = (Vec::new(), Vec::new());
        write_report(
            &names,
            &results,
            Duration::from_millis(5010),
            true,
            true,
            &mut color_out,
            &mut color_err,
        )
        .unwrap();
        let color_text = String::from_utf8(color_out).unwrap();
        assert!(
            color_text.contains('\x1b'),
            "color output should style status"
        );
        assert!(color_text.contains("---- core output ----"));

        // All-passed summary goes to stdout.
        let pass_results = vec![TestResult {
            outcome: Outcome::Passed,
            output: "tests: 2 passed, 0 failed, 0 skipped\n".into(),
            elapsed: Duration::from_millis(42),
        }];
        let (mut p_out, mut p_err) = (Vec::new(), Vec::new());
        let ok = write_report(
            &["only"],
            &pass_results,
            Duration::from_millis(42),
            false,
            false,
            &mut p_out,
            &mut p_err,
        )
        .unwrap();
        assert!(ok);
        assert!(String::from_utf8(p_out)
            .unwrap()
            .contains("nomake: 1 test(s) passed in 42ms"));
        assert!(p_err.is_empty());
    }

    #[test]
    fn launch_errors_are_isolated_and_siblings_still_run() {
        let dir = std::env::temp_dir();
        let missing = dir.join("definitely_nonexistent_nomake_test_binary_12345");
        let unsupported = Launch::Unsupported {
            artifact: PathBuf::from("app.html"),
            reason: "single-file html".into(),
        };
        let missing_launch = Launch::Native(missing.clone());
        let (ok_launch, ok_args): (Launch, Vec<String>) = if cfg!(windows) {
            (
                Launch::Native(PathBuf::from("cmd")),
                vec!["/c".into(), "echo sibling-ok".into()],
            )
        } else {
            (
                Launch::Native(PathBuf::from("sh")),
                vec!["-c".into(), "echo sibling-ok".into()],
            )
        };
        let specs = vec![
            TestSpec {
                name: "bad_unsupported",
                dir: &dir,
                artifact: Path::new("app.html"),
                launch: &unsupported,
                args: &[],
                timeout: 5,
            },
            TestSpec {
                name: "good_sibling",
                dir: &dir,
                artifact: Path::new("sibling"),
                launch: &ok_launch,
                args: &ok_args,
                timeout: 5,
            },
            TestSpec {
                name: "bad_missing",
                dir: &dir,
                artifact: &missing,
                launch: &missing_launch,
                args: &[],
                timeout: 5,
            },
        ];
        let (results, _) = execute_specs(&specs, &[], 3, false);
        assert_eq!(results.len(), 3);
        assert!(
            matches!(results[0].outcome, Outcome::LaunchFailed(ref s) if s.contains("single-file html"))
        );
        assert_eq!(results[1].outcome, Outcome::Passed);
        assert!(results[1].output.contains("sibling-ok"));
        assert!(
            matches!(results[2].outcome, Outcome::LaunchFailed(ref s) if s.contains("cannot start"))
        );
    }
}
