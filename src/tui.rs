//! The TUI: an overall bar, one row per task grouped by category, and a log.
//! gruvbox dark, medium contrast.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{LeaveAlternateScreen, disable_raw_mode};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::cmd::Log;
use crate::config;
use crate::engine::{LockSet, Task, execute};
use crate::report::{self, Record, RunLog};
use crate::result::Status;
use crate::util::{self, size, thousands};

const BG0: Color = Color::Rgb(0x28, 0x28, 0x28);
const BG1: Color = Color::Rgb(0x3c, 0x38, 0x36);
const BG2: Color = Color::Rgb(0x50, 0x49, 0x45);
const FG1: Color = Color::Rgb(0xeb, 0xdb, 0xb2);
const FG4: Color = Color::Rgb(0xa8, 0x99, 0x84);
const GRAY: Color = Color::Rgb(0x92, 0x83, 0x74);
const RED: Color = Color::Rgb(0xfb, 0x49, 0x34);
const GREEN: Color = Color::Rgb(0xb8, 0xbb, 0x26);
const YELLOW: Color = Color::Rgb(0xfa, 0xbd, 0x2f);
const BLUE: Color = Color::Rgb(0x83, 0xa5, 0x98);
const PURPLE: Color = Color::Rgb(0xd3, 0x86, 0x9b);
const ORANGE: Color = Color::Rgb(0xfe, 0x80, 0x19);

/// Caps memory: ~100 tasks streaming build output adds up fast.
const MAX_LOG: usize = 2000;
const NAME_WIDTH: usize = 28;

#[derive(Clone, Copy, PartialEq)]
enum RowState {
    Idle,
    Running,
    Done(Status),
}

struct Row {
    name: String,
    subcategory: String,
    state: RowState,
    result: String,
}

#[derive(Default)]
struct State {
    rows: Vec<Row>,
    log: VecDeque<String>,
    completed: usize,
    freed: u64,
    files: u64,
    pkgs: u64,
    title: String,
}

impl State {
    fn push_log(&mut self, line: String) {
        self.log.push_back(line);
        while self.log.len() > MAX_LOG {
            self.log.pop_front();
        }
    }

    fn refresh_title(&mut self) {
        let pkgs = if self.pkgs > 0 { format!("  ·  {} libs", self.pkgs) } else { String::new() };
        let prefix = if config::dry_run() { "Dry run" } else { config::APP };
        self.title = format!("{prefix}  ·  {} / {}{pkgs}", self.completed, self.rows.len());
    }
}

static IN_TUI: AtomicBool = AtomicBool::new(false);

fn restore() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), ratatui::crossterm::event::DisableMouseCapture, LeaveAlternateScreen);
}

/// A panic inside a task is caught and shown as that task's "error"; the
/// default hook would print it over the screen. A panic anywhere else
/// restores the terminal first.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let main = std::thread::current().name() == Some("main");
        if IN_TUI.load(Ordering::Relaxed) && !main {
            return;
        }
        if IN_TUI.swap(false, Ordering::Relaxed) {
            restore();
        }
        default(info);
    }));
}

pub async fn run(tasks: Vec<Task>) -> i32 {
    let mut terminal = ratatui::init();
    // After init: ratatui's own hook restores the terminal on any panic, which
    // must not happen for one caught inside a task.
    install_panic_hook();
    let _ = execute!(io::stdout(), ratatui::crossterm::event::EnableMouseCapture);
    IN_TUI.store(true, Ordering::Relaxed);
    let (code, details) = app(&mut terminal, tasks).await;
    IN_TUI.store(false, Ordering::Relaxed);
    restore();
    ratatui::restore();
    println!("{details}");
    code
}

enum Input {
    Quit,
    Scroll(i32),
    Home,
    End,
}

/// Terminal input on its own thread: crossterm's reads block.
fn spawn_input(tx: mpsc::UnboundedSender<Input>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if !event::poll(Duration::from_millis(100)).unwrap_or(false) {
                continue;
            }
            let msg = match event::read() {
                Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => match k.code {
                    KeyCode::Char('q') | KeyCode::Esc => Some(Input::Quit),
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => Some(Input::Quit),
                    KeyCode::Up | KeyCode::Char('k') => Some(Input::Scroll(-1)),
                    KeyCode::Down | KeyCode::Char('j') => Some(Input::Scroll(1)),
                    KeyCode::PageUp => Some(Input::Scroll(-10)),
                    KeyCode::PageDown | KeyCode::Char(' ') => Some(Input::Scroll(10)),
                    KeyCode::Home | KeyCode::Char('g') => Some(Input::Home),
                    KeyCode::End | KeyCode::Char('G') => Some(Input::End),
                    _ => None,
                },
                Ok(Event::Mouse(m)) => match m.kind {
                    MouseEventKind::ScrollUp => Some(Input::Scroll(-3)),
                    MouseEventKind::ScrollDown => Some(Input::Scroll(3)),
                    _ => None,
                },
                _ => None,
            };
            if let Some(m) = msg
                && tx.send(m).is_err()
            {
                return;
            }
        }
    });
}

async fn app(terminal: &mut DefaultTerminal, tasks: Vec<Task>) -> (i32, String) {
    let state = Arc::new(Mutex::new(State {
        rows: tasks
            .iter()
            .map(|t| Row {
                name: t.name.clone(),
                subcategory: t.subcategory.clone(),
                state: RowState::Idle,
                result: String::new(),
            })
            .collect(),
        ..Default::default()
    }));
    {
        let mut s = state.lock().unwrap();
        s.refresh_title();
        if config::dry_run() {
            s.push_log("DRY RUN — nothing will be deleted and no commands will run".into());
        }
    }
    let stream = RunLog::open();
    let started = util::local_now("%Y-%m-%dT%H:%M:%S");
    let disk_before = util::disk_free("/");
    let locks = Arc::new(LockSet::default());
    let records: Arc<Mutex<Vec<Record>>> = Arc::default();

    let mut set = JoinSet::new();
    for (i, task) in tasks.into_iter().enumerate() {
        let (state, stream, locks, records) = (state.clone(), stream.clone(), locks.clone(), records.clone());
        set.spawn(async move {
            let name = task.name.clone();
            let (st, sm) = (state.clone(), stream.clone());
            let log: Log = Arc::new(move |msg: &str| {
                sm.write(&name, msg);
                st.lock().unwrap().push_log(format!("{name}: {msg}"));
            });
            // Running only once the task actually holds its locks.
            let on_start = || state.lock().unwrap().rows[i].state = RowState::Running;
            let (res, elapsed, status) = execute(&task, &locks, log, on_start).await;
            records.lock().unwrap().push(report::record(&task, &res, elapsed, status));
            let suffix = if elapsed >= 1.0 && !res.skipped { format!(" · {elapsed:.0}s") } else { String::new() };
            let mut s = state.lock().unwrap();
            s.freed += res.freed;
            s.files += res.files;
            s.pkgs += res.pkgs;
            s.completed += 1;
            let row = &mut s.rows[i];
            row.state = RowState::Done(status);
            row.result = if res.skipped { res.note.clone() } else { format!("{}{suffix}", res.label()) };
            s.refresh_title();
        });
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let stop = Arc::new(AtomicBool::new(false));
    spawn_input(tx, stop.clone());
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    let mut frame_no: usize = 0;
    let mut scroll: i32 = 0;
    let mut running = true;
    let exit_code;
    let mut epilogue: Vec<String> = Vec::new();

    loop {
        tokio::select! {
            _ = tick.tick() => {
                frame_no = frame_no.wrapping_add(1);
                let s = state.lock().unwrap();
                let _ = terminal.draw(|f| draw(f, &s, frame_no, &mut scroll));
            }
            Some(input) = rx.recv() => match input {
                Input::Quit => {
                    epilogue.push("interrupted".into());
                    exit_code = 130;
                    break;
                }
                Input::Scroll(n) => scroll += n,
                Input::Home => scroll = 0,
                Input::End => scroll = i32::MAX / 2,
            },
            joined = set.join_next(), if running => {
                if joined.is_none() {
                    running = false;
                }
            }
        }
        if !running {
            // Quitting mid-run still leaves what ran on disk, which is the point.
            stream.close();
            let recs = records.lock().unwrap().clone();
            let totals = report::totals(&recs, &started, util::disk_free("/").saturating_sub(disk_before));
            exit_code = if totals.failed > 0 { 1 } else { 0 };
            let summary = report::summary_line(&totals);
            let done = if config::dry_run() { "Dry run done" } else { "Done ✓" };
            let path = report::write_report(&recs, &totals);
            let after = crate::platform::after_run(&recs, path.as_deref(), &totals).await;
            epilogue.push(if summary.is_empty() { done.into() } else { format!("{done}  ·  {summary}") });
            if let Some(p) = &path {
                epilogue.push(format!("report: {}", p.display()));
            }
            epilogue.extend(after);
            report::notify(&summary).await;
            // Everything is done: leave the screen and print the details.
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    stream.close();
    // Dropping the set cancels whatever still runs, and that kills its
    // children's process groups.
    set.abort_all();
    let details = details(&state.lock().unwrap(), &epilogue);
    (exit_code, details)
}

/// What stays in the terminal after the TUI closes: every finished task,
/// grouped like the screen, then the summary lines.
fn details(s: &State, epilogue: &[String]) -> String {
    const DIM: &str = "\x1b[2m";
    const RESET: &str = "\x1b[0m";
    let mut out = String::new();
    let mut group = "";
    for row in &s.rows {
        let RowState::Done(status) = row.state else { continue };
        if row.subcategory != group {
            group = &row.subcategory;
            out.push_str(&format!("\n\x1b[1m{group}{RESET}\n"));
        }
        let (color, dim) = match status {
            Status::Ok => ("\x1b[32m", ""),
            Status::Skipped => ("\x1b[90m", DIM),
            Status::Failed => ("\x1b[33m", ""),
            _ => ("\x1b[31m", ""),
        };
        out.push_str(&format!("  {color}{}{RESET} {dim}{:<NAME_WIDTH$} {}{RESET}\n", status.mark(), row.name, row.result));
    }
    let left = s.rows.iter().filter(|r| !matches!(r.state, RowState::Done(_))).count();
    if left > 0 {
        out.push_str(&format!("\n{left} tasks did not finish\n"));
    }
    out.push('\n');
    out.push_str(&epilogue.join("\n"));
    out
}

fn draw(f: &mut Frame, s: &State, frame_no: usize, scroll: &mut i32) {
    let area = f.area();
    f.render_widget(Block::default().style(Style::default().bg(BG0).fg(FG1)), area);
    let [header, overall, list, log, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(4),
        Constraint::Min(5),
        Constraint::Length(10),
        Constraint::Length(1),
    ])
    .areas(area);

    // Header
    f.render_widget(
        Paragraph::new(Line::from(s.title.clone()).centered())
            .style(Style::default().bg(BG2).fg(PURPLE).add_modifier(Modifier::BOLD)),
        header,
    );

    // Overall progress and totals
    let inner = Rect { x: overall.x + 2, y: overall.y + 1, width: overall.width.saturating_sub(4), height: 2 };
    let total = s.rows.len().max(1);
    let pct = (s.completed * 100 / total) as u16;
    let label = format!(" {pct:>3}%");
    let bar_w = (inner.width as usize).saturating_sub(label.len());
    let filled = bar_w * s.completed / total;
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("━".repeat(filled), Style::default().fg(GREEN)),
            Span::styled("━".repeat(bar_w - filled), Style::default().fg(BG2)),
            Span::styled(label, Style::default().fg(PURPLE)),
        ])),
        Rect { height: 1, ..inner },
    );
    let mut parts = vec![format!("{} / {} tasks done", s.completed, s.rows.len())];
    if s.pkgs > 0 {
        parts.push(format!("{} libs upgraded", thousands(s.pkgs)));
    }
    if s.files > 0 {
        parts.push(format!("{} files removed", thousands(s.files)));
    }
    if s.freed > 0 {
        parts.push(format!("{} freed", size(s.freed)));
    }
    f.render_widget(
        Paragraph::new(parts.join("  ·  ")).style(Style::default().fg(FG4)),
        Rect { y: inner.y + 1, height: 1, ..inner },
    );

    // Task list
    let list_area = Rect { x: list.x + 2, width: list.width.saturating_sub(4), ..list };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BG2))
        .style(Style::default().bg(BG1));
    let list_inner = block.inner(list_area);
    f.render_widget(block, list_area);
    let width = list_inner.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    let mut current = "";
    for row in &s.rows {
        if row.subcategory != current {
            if !current.is_empty() {
                lines.push(Line::default());
            }
            current = &row.subcategory;
            let text = format!(" {current}");
            lines.push(
                Line::from(format!("{text:<width$}"))
                    .style(Style::default().bg(BG2).fg(PURPLE).add_modifier(Modifier::BOLD)),
            );
        }
        lines.push(task_line(row, width, frame_no));
    }
    let max_scroll = (lines.len() as i32 - list_inner.height as i32).max(0);
    *scroll = (*scroll).clamp(0, max_scroll);
    f.render_widget(Paragraph::new(lines).scroll((*scroll as u16, 0)), list_inner);

    // Log
    let log_area = Rect { x: log.x + 2, width: log.width.saturating_sub(4), ..log };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BG2))
        .style(Style::default().bg(BG1));
    let log_inner = block.inner(log_area);
    f.render_widget(block, log_area);
    let w = (log_inner.width as usize).max(1);
    let h = log_inner.height as usize;
    let mut wrapped: Vec<Line> = Vec::new();
    for entry in s.log.iter().rev() {
        let mut chunks = wrap(entry, w);
        while let Some(chunk) = chunks.pop() {
            wrapped.push(log_line(chunk));
        }
        if wrapped.len() >= h {
            break;
        }
    }
    wrapped.truncate(h);
    wrapped.reverse();
    f.render_widget(Paragraph::new(wrapped), log_inner);

    // Footer
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" q ", Style::default().fg(ORANGE).add_modifier(Modifier::BOLD)),
            Span::styled("Quit  ", Style::default().fg(FG4)),
            Span::styled(" ↑↓ ", Style::default().fg(ORANGE).add_modifier(Modifier::BOLD)),
            Span::styled("Scroll", Style::default().fg(FG4)),
        ]))
        .style(Style::default().bg(BG1)),
        footer,
    );
}

fn task_line(row: &Row, width: usize, frame_no: usize) -> Line<'static> {
    let (icon, color) = match row.state {
        RowState::Idle => ("○", GRAY),
        RowState::Running => ("↻", YELLOW),
        RowState::Done(Status::Ok) => ("✓", GREEN),
        RowState::Done(Status::Skipped) => ("—", GRAY),
        RowState::Done(Status::Failed) => ("⚠", ORANGE),
        RowState::Done(_) => ("✗", RED),
    };
    let name: String = util::truncate_chars(&row.name, NAME_WIDTH);
    let rest = width.saturating_sub(1 + 3 + NAME_WIDTH + 1);
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(format!("{icon}  "), Style::default().fg(color)),
        Span::styled(format!("{name:<NAME_WIDTH$}"), Style::default().fg(FG1)),
    ];
    match row.state {
        RowState::Running => {
            // Indeterminate bar: a segment sweeping back and forth.
            let seg = (rest / 4).max(1);
            let span = rest.saturating_sub(seg).max(1);
            let pos = frame_no % (2 * span);
            let pos = if pos < span { pos } else { 2 * span - pos };
            spans.push(Span::styled("━".repeat(pos), Style::default().fg(BG2)));
            spans.push(Span::styled("━".repeat(seg.min(rest - pos.min(rest))), Style::default().fg(YELLOW)));
            spans.push(Span::styled(
                "━".repeat(rest.saturating_sub(pos + seg)),
                Style::default().fg(BG2),
            ));
        }
        RowState::Done(_) => {
            let text = util::truncate_chars(&row.result, rest);
            spans.push(Span::styled(format!("{text:>rest$}"), Style::default().fg(FG4)));
        }
        RowState::Idle => {}
    }
    Line::from(spans)
}

fn log_line(text: String) -> Line<'static> {
    // Colour the "Task name:" prefix so interleaved output stays readable.
    if let Some((head, tail)) = text.split_once(": ")
        && head.chars().count() <= 40
        && !head.contains('$')
    {
        return Line::from(vec![
            Span::styled(format!("{head}:"), Style::default().fg(BLUE)),
            Span::styled(format!(" {tail}"), Style::default().fg(FG1)),
        ]);
    }
    Line::from(Span::styled(text, Style::default().fg(FG1)))
}

fn wrap(s: &str, w: usize) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let chars: Vec<char> = s.chars().collect();
    chars.chunks(w).map(|c| c.iter().collect()).collect()
}
