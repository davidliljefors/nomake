use std::io::{self, IsTerminal, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ratatui::crossterm::cursor::{Hide, MoveToColumn, Show};
use ratatui::crossterm::queue;
use ratatui::crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use ratatui::crossterm::terminal::{self, Clear, ClearType};

use crate::dag::{Graph, Node, NodeKind};

pub const MAX_QUIET_FAILED_STEPS: usize = 3;
pub const MAX_QUIET_LINES_PER_STEP: usize = 40;

const BUILDING_PREFIX: &str = "    Building ";
const MIN_DRAW_INTERVAL: Duration = Duration::from_millis(33);
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Interactive,
    Quiet,
    Verbose,
}

impl Mode {
    pub fn detect(verbose: bool) -> Self {
        if verbose {
            Mode::Verbose
        } else if io::stderr().is_terminal() {
            Mode::Interactive
        } else {
            Mode::Quiet
        }
    }
}

struct UiState {
    started: usize,
    done: usize,
    total: usize,
    in_flight: Vec<(usize, String)>,
    bar_visible: bool,
    cursor_hidden: bool,
    last_draw: Option<Instant>,
    buf: Vec<u8>,
    quiet_failed_shown: usize,
    quiet_failed_omitted: usize,
}

pub struct Progress<'a> {
    graph: &'a Graph,
    mode: Mode,
    state: Mutex<UiState>,
}

impl<'a> Progress<'a> {
    pub fn new(graph: &'a Graph, est_total: usize, mode: Mode) -> Self {
        Self {
            graph,
            mode,
            state: Mutex::new(UiState {
                started: 0,
                done: 0,
                total: est_total,
                in_flight: Vec::new(),
                bar_visible: false,
                cursor_hidden: false,
                last_draw: None,
                buf: Vec::with_capacity(256),
                quiet_failed_shown: 0,
                quiet_failed_omitted: 0,
            }),
        }
    }

    pub fn add_total(&self, delta: usize) {
        let mut st = self.state.lock().unwrap();
        st.total += delta;
    }

    pub fn on_start(&self, idx: usize) {
        let node = &self.graph.nodes[idx];
        let mut st = self.state.lock().unwrap();
        st.started += 1;
        match self.mode {
            Mode::Verbose => {
                println!(
                    "[{}/{}] {}\n{}",
                    st.started,
                    st.total,
                    node.desc,
                    node.command_line()
                );
            }
            Mode::Interactive => {
                let mut err = io::stderr().lock();
                st.in_flight.push((idx, node_label(self.graph, node)));
                draw_bar_locked(&mut err, &mut st, false);
            }
            Mode::Quiet => {}
        }
    }

    pub fn on_output(&self, text: &str) {
        match self.mode {
            Mode::Verbose => {
                eprint!("{text}");
            }
            Mode::Interactive => {
                let mut st = self.state.lock().unwrap();
                let mut err = io::stderr().lock();
                clear_bar_locked(&mut err, &mut st);
                let _ = err.write_all(text.as_bytes());
                if !text.ends_with('\n') {
                    let _ = err.write_all(b"\n");
                }
                if !st.in_flight.is_empty() {
                    draw_bar_locked(&mut err, &mut st, true);
                } else {
                    let _ = err.flush();
                }
            }
            Mode::Quiet => {}
        }
    }

    pub fn on_fail(&self, idx: usize, detail: &str) {
        let node = &self.graph.nodes[idx];
        let mut st = self.state.lock().unwrap();
        remove_in_flight(&mut st.in_flight, idx);
        st.done += 1;
        match self.mode {
            Mode::Verbose => {
                eprint!("FAILED: {}\n{}\n{}", node.desc, node.command_line(), detail);
                if !detail.is_empty() && !detail.ends_with('\n') {
                    eprintln!();
                }
            }
            Mode::Interactive => {
                let mut err = io::stderr().lock();
                clear_bar_locked(&mut err, &mut st);
                let _ = queue!(
                    err,
                    SetAttribute(Attribute::Bold),
                    SetForegroundColor(Color::Red),
                    Print("FAILED:"),
                    ResetColor,
                    SetAttribute(Attribute::Reset),
                    Print(format!(" {}\n{}\n{}", node.desc, node.command_line(), detail)),
                );
                if !detail.is_empty() && !detail.ends_with('\n') {
                    let _ = err.write_all(b"\n");
                }
                if !st.in_flight.is_empty() {
                    draw_bar_locked(&mut err, &mut st, true);
                } else {
                    let _ = err.flush();
                }
            }
            Mode::Quiet => {
                if st.quiet_failed_shown < MAX_QUIET_FAILED_STEPS {
                    st.quiet_failed_shown += 1;
                    let capped = cap_lines(detail, MAX_QUIET_LINES_PER_STEP);
                    eprint!("FAILED: {}\n{}", node.desc, capped);
                    if !capped.is_empty() && !capped.ends_with('\n') {
                        eprintln!();
                    }
                } else {
                    st.quiet_failed_omitted += 1;
                }
            }
        }
    }

    pub fn on_finish_ok(&self, idx: usize) {
        let mut st = self.state.lock().unwrap();
        remove_in_flight(&mut st.in_flight, idx);
        st.done += 1;
        if self.mode == Mode::Interactive {
            let mut err = io::stderr().lock();
            draw_bar_locked(&mut err, &mut st, false);
        }
    }

    pub fn finish(&self) {
        let mut st = self.state.lock().unwrap();
        match self.mode {
            Mode::Interactive => {
                let mut err = io::stderr().lock();
                st.buf.clear();
                if st.bar_visible {
                    let _ = queue!(st.buf, MoveToColumn(0), Clear(ClearType::CurrentLine));
                    st.bar_visible = false;
                }
                if st.cursor_hidden {
                    let _ = queue!(st.buf, Show);
                    st.cursor_hidden = false;
                }
                if !st.buf.is_empty() {
                    let _ = err.write_all(&st.buf);
                    let _ = err.flush();
                }
            }
            Mode::Quiet => {
                if st.quiet_failed_omitted > 0 {
                    eprintln!(
                        "... {} more failed step(s) omitted (re-run with -v for full output)",
                        st.quiet_failed_omitted
                    );
                }
            }
            Mode::Verbose => {}
        }
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        if self.mode != Mode::Interactive {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            if st.cursor_hidden {
                let mut err = io::stderr().lock();
                st.buf.clear();
                let _ = queue!(st.buf, Show);
                let _ = err.write_all(&st.buf);
                let _ = err.flush();
                st.cursor_hidden = false;
            }
        }
    }
}

fn remove_in_flight(in_flight: &mut Vec<(usize, String)>, idx: usize) {
    if let Some(pos) = in_flight.iter().position(|(id, _)| *id == idx) {
        in_flight.remove(pos);
    }
}

fn node_label(graph: &Graph, node: &Node) -> String {
    let pkg_name = graph
        .pkgs
        .get(node.pkg as usize)
        .map_or("", |pkg| pkg.name.as_str());
    let item = match node.kind {
        NodeKind::Link => "LINK".to_string(),
        NodeKind::Archive => "AR".to_string(),
        _ => node
            .inputs
            .first()
            .and_then(|p| p.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .or_else(|| node.desc.split_whitespace().last().map(ToString::to_string))
            .unwrap_or_default(),
    };
    if pkg_name.is_empty() {
        item
    } else if item.is_empty() {
        pkg_name.to_string()
    } else {
        format!("{pkg_name} ({item})")
    }
}

fn clear_bar_locked(err: &mut impl Write, st: &mut UiState) {
    if st.bar_visible {
        st.buf.clear();
        let _ = queue!(st.buf, MoveToColumn(0), Clear(ClearType::CurrentLine));
        let _ = err.write_all(&st.buf);
        st.bar_visible = false;
    }
}

fn write_status_line(err: &mut impl Write, verb: &str, rest: &str, color: Color) {
    let _ = queue!(
        err,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(color),
        Print(verb),
        ResetColor,
        SetAttribute(Attribute::Reset),
        Print(format!(" {rest}\n")),
    );
}

fn term_width() -> usize {
    terminal::size().map_or(80, |(cols, _)| cols as usize)
}

fn draw_bar_locked(err: &mut impl Write, st: &mut UiState, force: bool) {
    if !force
        && st.done < st.total
        && st.last_draw.is_some_and(|t| t.elapsed() < MIN_DRAW_INTERVAL)
    {
        return;
    }
    let width = term_width();
    let full = format_bar(st.done, st.total, &st.in_flight, width);
    let (prefix, rest) = if let Some(rest) = full.strip_prefix(BUILDING_PREFIX) {
        (BUILDING_PREFIX.trim_end(), rest)
    } else {
        ("", full.as_str())
    };
    st.buf.clear();
    let _ = st.buf.write_all(SYNC_BEGIN);
    if !st.cursor_hidden {
        let _ = queue!(st.buf, Hide);
        st.cursor_hidden = true;
    }
    let _ = queue!(st.buf, MoveToColumn(0));
    if !prefix.is_empty() {
        let _ = queue!(
            st.buf,
            SetAttribute(Attribute::Bold),
            SetForegroundColor(Color::Cyan),
            Print(prefix),
            ResetColor,
            SetAttribute(Attribute::Reset),
            Print(" "),
        );
    }
    let _ = queue!(st.buf, Print(rest), Clear(ClearType::UntilNewLine));
    let _ = st.buf.write_all(SYNC_END);
    let _ = err.write_all(&st.buf);
    let _ = err.flush();
    st.bar_visible = true;
    st.last_draw = Some(Instant::now());
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

pub fn format_bar(done: usize, total: usize, in_flight: &[(usize, String)], width: usize) -> String {
    let max_width = width.saturating_sub(1);
    let inner = if width < 60 {
        width.saturating_sub(36).clamp(4, 26)
    } else {
        26
    };
    let denom = total.max(1);
    let filled = done.saturating_mul(inner).checked_div(denom).unwrap_or(0).min(inner);
    let mut bar = String::with_capacity(inner);
    for _ in 0..filled {
        bar.push('=');
    }
    if done < total && filled < inner {
        bar.push('>');
        for _ in 0..(inner - filled - 1) {
            bar.push(' ');
        }
    } else {
        for _ in 0..(inner - filled) {
            bar.push('=');
        }
    }

    let head = format!("{BUILDING_PREFIX}[{bar}] {done}/{total}");
    let head_len = head.chars().count();
    let Some((_, label)) = in_flight.last() else {
        return truncate_chars(&head, max_width);
    };
    if max_width <= head_len + 2 {
        return truncate_chars(&head, max_width);
    }
    let suffix = if in_flight.len() > 1 {
        format!("{label} (+{})", in_flight.len() - 1)
    } else {
        label.clone()
    };
    let avail = max_width - head_len - 2; // ": "
    let truncated = truncate_chars(&suffix, avail);
    format!("{head}: {truncated}")
}

pub fn cap_lines(detail: &str, max_lines: usize) -> String {
    let mut lines = detail.lines();
    let mut out = String::new();
    let mut shown = 0;
    for line in &mut lines {
        if shown >= max_lines {
            let omitted = 1 + lines.count();
            out.push_str(&format!("... ({omitted} more lines omitted)\n"));
            return out;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    out
}

pub fn print_finished(
    mode: Mode,
    profile: &str,
    arch: &str,
    compiler: &str,
    ran: usize,
    elapsed: Duration,
) {
    match mode {
        Mode::Interactive => {
            let mut err = io::stderr().lock();
            let rest = if ran == 0 {
                format!("`{profile}` [{arch}, {compiler}] (up to date) in {elapsed:.2?}")
            } else {
                format!("`{profile}` [{arch}, {compiler}] ({ran} steps) in {elapsed:.2?}")
            };
            write_status_line(&mut err, "    Finished", &rest, Color::Green);
            let _ = err.flush();
        }
        Mode::Quiet | Mode::Verbose => {
            if ran == 0 {
                println!("Finished {profile} [{arch}, {compiler}] (up to date)");
            } else {
                println!("Finished {profile} [{arch}, {compiler}] ({ran} steps) in {elapsed:.2?}");
            }
        }
    }
}

pub fn print_failed(mode: Mode) {
    match mode {
        Mode::Interactive => {
            let mut err = io::stderr().lock();
            write_status_line(&mut err, "       Error", "build failed", Color::Red);
            let _ = err.flush();
        }
        Mode::Quiet | Mode::Verbose => {
            eprintln!("Build failed.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bar_shows_progress_and_extra_in_flight() {
        let in_flight = vec![
            (1, "mathx (vec.cpp)".to_string()),
            (2, "renderer (mesh.cpp)".to_string()),
            (3, "app (main.cpp)".to_string()),
        ];
        let line = format_bar(12, 24, &in_flight, 100);
        assert!(line.starts_with("    Building [=============>"), "{line}");
        assert!(line.contains("] 12/24: app (main.cpp) (+2)"), "{line}");
        assert!(line.chars().count() < 100, "{line}");
    }

    #[test]
    fn format_bar_falls_back_when_latest_removed() {
        let mut in_flight = vec![
            (1, "mathx (vec.cpp)".to_string()),
            (2, "renderer (mesh.cpp)".to_string()),
        ];
        remove_in_flight(&mut in_flight, 2);
        let line = format_bar(10, 20, &in_flight, 100);
        assert!(line.ends_with(": mathx (vec.cpp)"), "{line}");
        assert!(!line.contains("(+"), "{line}");
    }

    #[test]
    fn format_bar_truncates_narrow_width_with_unicode_safely() {
        let in_flight = vec![(1, "pkg (αβγδεζηθικλμνξοπ.cpp)".to_string())];
        let line = format_bar(1, 2, &in_flight, 48);
        assert!(line.chars().count() <= 47, "len={} line={line:?}", line.chars().count());
        assert!(line.ends_with("..."), "{line:?}");
    }

    #[test]
    fn cap_lines_truncates_beyond_limit() {
        let mut text = String::new();
        for i in 1..=45 {
            text.push_str(&format!("line {i}\n"));
        }
        let capped = cap_lines(&text, MAX_QUIET_LINES_PER_STEP);
        assert!(capped.contains("line 40\n"), "{capped}");
        assert!(!capped.contains("line 41"), "{capped}");
        assert!(capped.contains("... (5 more lines omitted)\n"), "{capped}");
    }

    #[test]
    fn cap_lines_leaves_short_text_intact() {
        let text = "err 1\nerr 2\n";
        assert_eq!(cap_lines(text, MAX_QUIET_LINES_PER_STEP), text);
    }
}
