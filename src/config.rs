//! Run-wide settings, fixed before any task starts.
//!
//! Every deletion and every child process checks `dry_run()`, so a dry run is
//! inert by construction rather than by each task remembering to ask.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

static DRY_RUN: AtomicBool = AtomicBool::new(false);
static WRITE_REPORT: AtomicBool = AtomicBool::new(true);
static SUDO_OK: AtomicBool = AtomicBool::new(false);
static CLAUDE_HISTORY_DAYS: AtomicU64 = AtomicU64::new(0);

pub fn dry_run() -> bool {
    DRY_RUN.load(Ordering::Relaxed)
}
pub fn set_dry_run(v: bool) {
    DRY_RUN.store(v, Ordering::Relaxed)
}
pub fn write_report() -> bool {
    WRITE_REPORT.load(Ordering::Relaxed)
}
pub fn set_write_report(v: bool) {
    WRITE_REPORT.store(v, Ordering::Relaxed)
}
/// Whether root-only tasks can run: settled once in main(), because children
/// can never prompt — their stdin is /dev/null.
pub fn sudo_ok() -> bool {
    SUDO_OK.load(Ordering::Relaxed)
}
pub fn set_sudo_ok(v: bool) {
    SUDO_OK.store(v, Ordering::Relaxed)
}
/// --claude-history DAYS. Zero leaves Claude Code's session transcripts alone:
/// they are --resume history, not cache.
pub fn claude_history_days() -> u64 {
    CLAUDE_HISTORY_DAYS.load(Ordering::Relaxed)
}
pub fn set_claude_history_days(v: u64) {
    CLAUDE_HISTORY_DAYS.store(v, Ordering::Relaxed)
}

/// The program's name: tidymac on macOS, tidy on Linux.
pub const APP: &str = if cfg!(target_os = "macos") { "tidymac" } else { "tidy" };

pub fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .or_else(crate::util::passwd_home)
            .unwrap_or_else(|| PathBuf::from("/"))
    })
}

pub fn home_str() -> &'static str {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| home().to_string_lossy().into_owned())
}

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn report_dir() -> PathBuf {
    home().join(".local/state").join(APP)
}

pub const KEEP_REPORTS: usize = 20;
/// Lines of a failing command's output kept for the run report.
pub const FAIL_TAIL_LINES: usize = 20;

pub const LOG_TIMEOUT: Duration = Duration::from_secs(600); // filesystem tasks
pub const CMD_TIMEOUT: Duration = Duration::from_secs(1800); // ordinary tool upgrades
pub const SLOW_TIMEOUT: Duration = Duration::from_secs(3600); // brew / OS updates

pub const DAY: f64 = 86400.0;

/// Directories never worth descending into during whole-home sweeps: either
/// enormous (package caches, VCS metadata) or handled by a dedicated task.
#[cfg(target_os = "macos")]
pub const WALK_SKIP: &[&str] = &[
    ".Trash", ".bun", ".bundle", ".cache", ".cargo", ".git", ".gradle", ".hg", ".m2",
    ".mypy_cache", ".npm", ".nvm", ".pub-cache", ".pyenv", ".pytest_cache", ".rustup", ".rvm",
    ".svn", ".tox", ".venv", "DerivedData", "Library", "Pods", "__pycache__", "node_modules",
    "venv",
];
#[cfg(not(target_os = "macos"))]
pub const WALK_SKIP: &[&str] = &[
    ".Trash", ".bun", ".bundle", ".cache", ".cargo", ".git", ".gradle", ".hg", ".m2",
    ".mypy_cache", ".npm", ".nvm", ".pub-cache", ".pyenv", ".pytest_cache", ".rustup", ".rvm",
    ".svn", ".tox", ".venv", ".local", ".var", ".steam", ".config", ".mozilla", "snap", "Pods",
    "__pycache__", "node_modules", "venv",
];

/// Regenerable build/test droppings swept out of the whole home tree. Every
/// one of these is rebuilt on the next run of the tool that made it.
pub const CRUFT_DIRS: &[&str] =
    &[".ipynb_checkpoints", ".mypy_cache", ".pytest_cache", ".ruff_cache", "__pycache__"];

/// Signed bundles. Deleting anything inside one breaks its seal, and real
/// .app/.bundle payloads (updaters, helpers) live under Application Support.
pub const BUNDLE_SUFFIXES: &[&str] = &[".app", ".bundle", ".framework", ".plugin", ".kext"];

pub fn is_bundle(name: &str) -> bool {
    BUNDLE_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// Non-interactive, low-noise environment for every child process. These
/// configure the user's tools (Homebrew, pip, git, apt), not this program.
pub const CHILD_ENV: &[(&str, &str)] = &[
    ("NONINTERACTIVE", "1"),
    ("HOMEBREW_NO_AUTO_UPDATE", "1"),
    ("HOMEBREW_NO_ENV_HINTS", "1"),
    ("HOMEBREW_NO_INSTALL_CLEANUP", "1"),
    ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
    ("PYTHONUNBUFFERED", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    // Ubuntu's needrestart otherwise waits on a dialog.
    #[cfg(not(target_os = "macos"))]
    ("NEEDRESTART_MODE", "a"),
    ("TERM", "dumb"),
];
