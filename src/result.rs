//! What a task accomplished.

use crate::util::{size, thousands, truncate_chars};

#[derive(Debug, Default, Clone)]
pub struct TaskResult {
    pub freed: u64,
    pub files: u64,
    pub pkgs: u64,
    pub skipped: bool,
    pub failed: bool,
    pub note: String,
    /// Which command failed, and the tail of what it printed. Without these a
    /// failed task says only that something failed, and the output that would
    /// explain it is gone: the TUI log is capped and dies with the app.
    pub failed_cmd: String,
    pub failed_tail: Vec<String>,
}

impl TaskResult {
    pub fn skipped() -> Self {
        TaskResult { skipped: true, ..Default::default() }
    }

    pub fn skipped_because(note: &str) -> Self {
        TaskResult { skipped: true, note: note.into(), ..Default::default() }
    }

    pub fn note(note: impl Into<String>) -> Self {
        TaskResult { note: note.into(), ..Default::default() }
    }

    pub fn cleaned(freed: u64, files: u64) -> Self {
        TaskResult { freed, files, ..Default::default() }
    }

    pub fn from_series(series: &Series) -> Self {
        TaskResult {
            failed: series.failures > 0,
            note: fail_note(series),
            failed_cmd: series.cmd.clone(),
            failed_tail: series.tail.clone(),
            ..Default::default()
        }
    }

    /// One-line summary for the task row. A skipped task shows its reason, if
    /// it has one.
    pub fn label(&self) -> String {
        if self.skipped {
            return if self.note.is_empty() { "skipped".into() } else { format!("skipped · {}", self.note) };
        }
        let mut parts = Vec::new();
        if self.pkgs > 0 {
            parts.push(format!("{} upgraded", thousands(self.pkgs)));
        }
        if self.freed > 0 {
            parts.push(format!("freed {}", size(self.freed)));
        }
        if self.files > 0 {
            parts.push(format!("{} files", thousands(self.files)));
        }
        if !self.note.is_empty() {
            parts.push(self.note.clone());
        }
        if parts.is_empty() { "done".into() } else { parts.join(" · ") }
    }
}

/// How a run of commands went: how many failed, and detail on the first.
#[derive(Debug, Default, Clone)]
pub struct Series {
    pub failures: u32,
    pub cmd: String,
    pub tail: Vec<String>,
}

/// Name the command that failed. A bare count sends you log-digging.
pub fn fail_note(series: &Series) -> String {
    if series.failures == 0 {
        return String::new();
    }
    let more = if series.failures > 1 { format!(" (+{} more)", series.failures - 1) } else { String::new() };
    // The note lands in a one-line label; the untruncated command line and its
    // output are in the run report.
    format!("failed: {}{more}", truncate_chars(&series.cmd, 60))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Skipped,
    Failed,
    Error,
    Timeout,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Skipped => "skipped",
            Status::Failed => "failed",
            Status::Error => "error",
            Status::Timeout => "timeout",
        }
    }

    pub fn mark(self) -> &'static str {
        match self {
            Status::Ok => "\u{2713}",
            Status::Skipped => "\u{2014}",
            Status::Failed => "\u{26a0}",
            Status::Error | Status::Timeout => "\u{2717}",
        }
    }
}
