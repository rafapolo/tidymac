//! macOS: the task table, the guarded sweeps and the report-only scans.

pub mod agent;
pub mod apps;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use rayon::prelude::*;
use regex::Regex;

use crate::cmd::{Log, Sink, argv, run_cmd, run_series};
use crate::common::*;
use crate::config::{self, CMD_TIMEOUT, DAY, SLOW_TIMEOUT};
use crate::engine::{Task, collect};
use crate::fs::{self as tfs, Tally, in_pool};
use crate::report::{Record, Totals};
use crate::result::{Series, TaskResult, fail_note};
use crate::util::{self, expand, has, name_of, size, thousands, tilde};

const SYS: &str = "System";
const BROWSERS: &str = "Browsers";
const JS: &str = "Dev — JS/Node";
const JVM: &str = "Dev — JVM";
const PY: &str = "Dev — Python";
const GO: &str = "Dev — Go";
const RUST: &str = "Dev — Rust";
const RUBY: &str = "Dev — Ruby/PHP";
const OTHER: &str = "Dev — Other";
const IDE: &str = "IDEs & Editors";
const APPS: &str = "Apps";
const REPORT: &str = "Report only";

pub fn app_dirs() -> [PathBuf; 3] {
    [PathBuf::from("/Applications"), PathBuf::from("/System/Applications"), config::home().join("Applications")]
}

/// True if the bundle exists — user-installed apps also live in ~/Applications.
fn installed(app: &str) -> bool {
    let p = Path::new(app);
    let bundle = p.file_name().unwrap_or_default();
    p.exists() || app_dirs().iter().any(|d| d.join(bundle).exists())
}

/// Path task included only if one of the .app bundles is installed.
fn app_task(id: &str, name: &str, sub: &str, paths: Vec<String>, apps: &[&str]) -> Option<Task> {
    apps.iter().any(|a| installed(a)).then(|| path_task(id, name, sub, paths))
}

fn app(id: &str, name: &str, sub: &str, paths: &[&str], apps: &[&str]) -> Option<Task> {
    app_task(id, name, sub, strings(paths), apps)
}

/// Path task for caches an app keeps open: included if check matches, and
/// skipped at run time while any process command line contains one of running.
fn closed_app_task(id: &str, name: &str, sub: &str, paths: Vec<String>, check: &str, running: &[&str]) -> Option<Task> {
    if tfs::iter_matches(check).is_empty() {
        return None;
    }
    let locks = locks_for(&paths);
    let running: Vec<String> = strings(running);
    let label = name.to_string();
    Some(
        Task::new(id, name, sub, move |log: Log| {
            let (paths, running, label) = (paths.clone(), running.clone(), label.clone());
            async move {
                let pats: Vec<&str> = running.iter().map(String::as_str).collect();
                if util::running(&pats).await {
                    log(&format!("{label} is running — its caches stay until it is closed"));
                    return TaskResult::skipped_because("app running");
                }
                tfs::clean_paths(paths, &*log, 0.0).await
            }
        })
        .locks(&locks),
    )
}

/// True if tool is on PATH and did not come from Homebrew. The Homebrew task
/// already upgrades brew-installed copies, and a self-update would overwrite a
/// file brew owns.
fn self_updating(tool: &str) -> bool {
    let Some(path) = util::which(tool) else { return false };
    let real = fs::canonicalize(&path).unwrap_or(path).to_string_lossy().into_owned();
    !real.contains("/Cellar/") && !real.contains("/Caskroom/")
}

/// `<editor> --update-extensions` for each installed VS Code-family app.
fn editor_clis() -> Vec<Vec<String>> {
    let mut cmds = Vec::new();
    for (app, cli) in [
        ("Visual Studio Code.app", "code"),
        ("Cursor.app", "cursor"),
        ("Windsurf.app", "windsurf"),
        ("VSCodium.app", "codium"),
    ] {
        for d in app_dirs() {
            let path = d.join(app).join("Contents/Resources/app/bin").join(cli);
            if util::is_executable(&path) {
                cmds.push(vec![path.to_string_lossy().into_owned(), "--update-extensions".into()]);
                break;
            }
        }
    }
    cmds
}

static RE_SESSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap());
static RE_SNAPSHOT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"com\.apple\.TimeMachine\.([\d-]+)\.local").unwrap());
static RE_PIPX_FAILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)following package\(s\) failed to upgrade:\s*(.+)$").unwrap());
static RE_RUSTUP_FAILED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\S+) update failed").unwrap());

fn claude_dir() -> PathBuf {
    config::home().join(".claude")
}

fn claude_tmp() -> PathBuf {
    PathBuf::from(format!("/private/tmp/claude-{}", config::uid()))
}

fn opencode_snapshots() -> PathBuf {
    config::home().join(".local/share/opencode/snapshot")
}

fn wallpaper() -> PathBuf {
    config::home().join("Library/Application Support/com.apple.wallpaper")
}

/// Editor extension roots → the app whose running process rewrites .obsolete.
const EDITOR_EXT_DIRS: &[(&str, &str)] = &[
    ("~/.vscode/extensions", "Visual Studio Code.app"),
    ("~/.vscode-insiders/extensions", "Visual Studio Code - Insiders.app"),
    ("~/.vscode-oss/extensions", "VSCodium.app"),
    ("~/.cursor/extensions", "Cursor.app"),
    ("~/.windsurf/extensions", "Windsurf.app"),
];

/// A filesystem task that logs a line per item it touched.
fn fs_task<F>(id: &str, name: &str, sub: &str, work: F) -> Task
where
    F: Fn() -> (Tally, Vec<String>) + Send + Sync + Clone + 'static,
{
    Task::new(id, name, sub, move |log: Log| {
        let work = work.clone();
        async move {
            let (t, notes) = in_pool(work).await;
            for line in notes {
                log(&line);
            }
            TaskResult::cleaned(t.freed, t.files)
        }
    })
}

/// A filesystem task that logs only its total.
fn tally_task<F>(id: &str, name: &str, sub: &str, work: F) -> Task
where
    F: Fn() -> Tally + Send + Sync + Clone + 'static,
{
    tally_task_on(id, name, sub, work, false)
}

/// tally_task, on the scan pool when the work walks a whole tree.
fn tally_task_on<F>(id: &str, name: &str, sub: &str, work: F, scan: bool) -> Task
where
    F: Fn() -> Tally + Send + Sync + Clone + 'static,
{
    Task::new(id, name, sub, move |log: Log| {
        let work = work.clone();
        async move {
            let t = if scan { tfs::in_scan_pool(work).await } else { in_pool(work).await };
            tfs::log_freed(t, &*log);
            TaskResult::cleaned(t.freed, t.files)
        }
    })
}

fn report_task<F>(id: &str, name: &str, work: F) -> Task
where
    F: Fn(Sink<'_>) -> TaskResult + Send + Sync + Clone + 'static,
{
    report_task_on(id, name, work, false)
}

/// report_task, on the scan pool when the scan walks a whole tree.
fn report_task_on<F>(id: &str, name: &str, work: F, scan: bool) -> Task
where
    F: Fn(Sink<'_>) -> TaskResult + Send + Sync + Clone + 'static,
{
    Task::new(id, name, REPORT, move |log: Log| {
        let work = work.clone();
        async move {
            let lines = Mutex::new(Vec::new());
            let job = move || {
                let res = work(&|m: &str| lines.lock().unwrap().push(m.to_string()));
                (res, lines.into_inner().unwrap())
            };
            let res = if scan { tfs::in_scan_pool(job).await } else { in_pool(job).await };
            for line in res.1 {
                log(&line);
            }
            res.0
        }
    })
}

// ── Guarded sweeps ───────────────────────────────────────────────────────────

fn clean_old_logs() -> Tally {
    // Only ~/Library/Logs: /var/log is root-owned, and tidymac never runs as root.
    let cutoff = util::now() - 30.0 * DAY;
    let total = Mutex::new(Tally::default());
    let dry = config::dry_run();
    tfs::walk(&config::home().join("Library/Logs"), true, &|dir, level| {
        let mut t = Tally::default();
        for e in &level.others {
            if e.mtime < cutoff {
                if !dry && fs::remove_file(dir.join(&e.name)).is_err() {
                    continue;
                }
                t += Tally { freed: e.len, files: 1 };
            }
        }
        *total.lock().unwrap() += t;
    });
    total.into_inner().unwrap()
}

fn clean_lang_packs() -> Tally {
    const KEEP: &[&str] = &["en.lproj", "en_GB.lproj", "Base.lproj", "en_US.lproj"];
    let total = Mutex::new(Tally::default());
    tfs::walk(&config::home().join("Library/Application Support"), false, &|dir, level| {
        let mut t = Tally::default();
        // Bundles first: their Resources hold .lproj we must not touch. Then
        // prune every .lproj: purged ones are gone, kept ones hold no nested
        // .lproj.
        level.dirs.retain(|d| {
            let n = d.name.to_string_lossy();
            if config::is_bundle(&n) {
                return false;
            }
            if n.ends_with(".lproj") {
                if !KEEP.contains(&n.as_ref()) {
                    t += tfs::purge_tree(&dir.join(&d.name));
                }
                return false;
            }
            true
        });
        *total.lock().unwrap() += t;
    });
    total.into_inner().unwrap()
}

fn trash_patterns() -> Vec<String> {
    let mut roots = vec![config::home().join(".Trash")];
    if let Ok(rd) = fs::read_dir("/Volumes") {
        for vol in rd.flatten() {
            let trash = vol.path().join(".Trashes").join(config::uid().to_string());
            if trash.is_dir() {
                roots.push(trash);
            }
        }
    }
    roots.iter().map(|r| format!("{}/*", r.display())).collect()
}

fn app_running(bundle: &str) -> bool {
    // If pgrep can't answer, assume it is running and leave its files alone.
    util::status_ok(&["pgrep", "-f", &format!("/{bundle}/")], 10).unwrap_or(true)
}

/// Extension versions VS Code and its forks have themselves marked obsolete.
///
/// Each update leaves the old folder behind, listed in extensions/.obsolete
/// for deletion at some later start that often never comes. Only names in
/// that list go — guessing "older" from version strings would also hit
/// side-by-side builds the editor still loads — and never while the editor
/// runs, since it rewrites that file on exit.
fn clean_obsolete_extensions() -> (Tally, Vec<String>) {
    let mut t = Tally::default();
    let mut notes = Vec::new();
    for (root, bundle) in EDITOR_EXT_DIRS {
        let base = expand(root);
        let Ok(text) = fs::read_to_string(base.join(".obsolete")) else { continue };
        let Ok(serde_json::Value::Object(names)) = serde_json::from_str(&text) else { continue };
        if app_running(bundle) {
            notes.push(format!("{bundle} is running, skipped {root}"));
            continue;
        }
        for name in names.keys() {
            let target = base.join(name);
            // Keys are bare folder names; anything else is not ours to follow.
            if name.contains('/') || name.starts_with('.') || !util::is_real_dir(&target) {
                continue;
            }
            t += tfs::purge_tree(&target);
            notes.push(format!("{root}/{name}"));
        }
    }
    (t, notes)
}

fn darwin_user_temp_dir() -> Option<PathBuf> {
    let mut buf = vec![0u8; 1024];
    let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    if n == 0 || n > buf.len() {
        return None;
    }
    let s = std::ffi::CStr::from_bytes_until_nul(&buf).ok()?.to_string_lossy().into_owned();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// Copies of an app bundle macOS makes in $TMPDIR/../X at each launch.
///
/// Chromium browsers and a few Electron apps get a fresh
/// <bundle-id>.code_sign_clone/code_sign_clone.XXXXXX (~0.5–1.5 GB) per
/// launch, and one that is killed instead of quit never removes its own. The
/// running copy is the one with files open: lsof decides, and if lsof can't
/// answer nothing goes. An hour's grace covers an app mid-launch.
fn clean_code_sign_clones() -> (Tally, Vec<String>) {
    let Some(tmp) = darwin_user_temp_dir() else { return Default::default() };
    let tmp = tmp.to_string_lossy().trim_end_matches('/').to_string();
    let root = Path::new(&tmp).parent().map(|p| p.join("X")).unwrap_or_default();
    let clones: Vec<PathBuf> = tfs::iter_matches(&format!("{}/*.code_sign_clone/code_sign_clone.*", root.display()))
        .into_iter()
        .filter(|c| util::is_real_dir(c))
        .collect();
    if clones.is_empty() {
        return Default::default();
    }
    let root_s = root.to_string_lossy().into_owned();
    let Some(out) = util::capture(&["lsof", "-Fn", "+D", &root_s], 120) else {
        return (Tally::default(), vec!["lsof failed, nothing removed".into()]);
    };
    let held: Vec<String> = out
        .lines()
        .filter_map(|l| l.strip_prefix('n'))
        .map(|p| fs::canonicalize(p).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string()))
        .collect();
    let stop = util::now() - 3600.0;
    let mut t = Tally::default();
    let mut notes = Vec::new();
    for clone in clones {
        let label = format!("{}/{}", name_of(clone.parent().unwrap_or(Path::new(""))), name_of(&clone));
        let real = fs::canonicalize(&clone).unwrap_or(clone.clone()).to_string_lossy().into_owned();
        if held.iter().any(|p| *p == real || p.starts_with(&format!("{real}/"))) {
            notes.push(format!("in use, kept {label}"));
            continue;
        }
        if fs::metadata(&clone).map(|m| util::mtime(&m) > stop).unwrap_or(false) {
            continue;
        }
        let f = tfs::purge_tree(&clone);
        t += f;
        notes.push(format!("{label}  {}", size(f.freed)));
    }
    (t, notes)
}

/// Downloaded aerial videos (~500 MB each) no wallpaper or screen saver uses.
///
/// Kept: any video whose asset ID the wallpaper store mentions, and any
/// played in the last 30 days, which covers "default" choices that name no
/// asset. If the store can't be read, nothing goes.
fn clean_aerials() -> (Tally, Vec<String>) {
    // Raw bytes on purpose: the asset IDs sit inside nested binary plists, and
    // a substring test survives format changes a structural walk would not.
    let Ok(store) = fs::read(wallpaper().join("Store/Index.plist")) else {
        return (Tally::default(), vec!["wallpaper store unreadable, keeping every aerial".into()]);
    };
    let referenced = store.to_ascii_uppercase();
    let cutoff = util::now() - 30.0 * DAY;
    let mut t = Tally::default();
    let mut kept = Vec::new();
    let Ok(rd) = fs::read_dir(wallpaper().join("aerials/videos")) else { return Default::default() };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("mov") {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let stem = p.file_stem().unwrap_or_default().to_string_lossy().to_ascii_uppercase();
        let name = name_of(&p);
        if !stem.is_empty() && referenced.windows(stem.len()).any(|w| w == stem.as_bytes()) {
            kept.push(format!("kept {name} (selected)"));
            continue;
        }
        if util::atime(&m).max(util::mtime(&m)) > cutoff {
            kept.push(format!("kept {name} (played recently)"));
            continue;
        }
        t += tfs::remove_entry(&p);
    }
    (t, kept)
}

/// ~/.cache entries a dedicated task already handles (some deliberately
/// gently: uv is pruned, never wiped), plus model stores — downloaded weights
/// are data that costs gigabytes to fetch again, not cache.
const DOT_CACHE_KEEP: &[&str] = &[
    "esbuild", "gh", "huggingface", "lm-studio", "nvim", "nx", "ollama", "org.swift.swiftpm", "pre-commit",
    "puppeteer", "torch", "uv", "vite", "webpack", "whisper", "yt-dlp", "zed", "zig",
];

/// ~/.cache directories nothing has touched in 30 days, judged deep. Each
/// directory is judged and purged in parallel.
fn clean_stale_dot_cache() -> (Tally, Vec<String>) {
    let cutoff = util::now() - 30.0 * DAY;
    let entries: Vec<PathBuf> = fs::read_dir(config::home().join(".cache"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    !DOT_CACHE_KEEP.contains(&e.file_name().to_string_lossy().as_ref())
                        && e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    let done: Vec<(Tally, String)> = entries
        .par_iter()
        .filter(|p| tfs::newest_use(p, cutoff) <= cutoff)
        .map(|p| {
            let f = tfs::purge_tree(p);
            (f, format!("{}: {}", name_of(p), size(f.freed)))
        })
        .collect();
    let t = done.iter().fold(Tally::default(), |a, (f, _)| a + *f);
    (t, done.into_iter().map(|(_, n)| n).collect())
}

/// IDs of sessions whose transcript moved since cutoff — possibly live.
fn claude_recent_sessions(cutoff: f64) -> std::collections::HashSet<String> {
    tfs::iter_matches(&format!("{}/projects/*/*.jsonl", claude_dir().display()))
        .into_iter()
        .filter(|p| fs::metadata(p).map(|m| util::mtime(&m) > cutoff).unwrap_or(false))
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect()
}

fn session_of(name: &str) -> Option<&str> {
    RE_SESSION.find(name).map(|m| m.as_str())
}

/// Claude Code's per-session scratch: debug logs, shell snapshots, paste
/// cache, todos and /rewind file history. Live sessions read these, so
/// anything tied to a session whose transcript moved in the last 30 days
/// stays, and the rest must itself be 30 days old.
fn clean_claude_state() -> Tally {
    let cutoff = util::now() - 30.0 * DAY;
    let recent = claude_recent_sessions(cutoff);
    let mut entries = Vec::new();
    for sub in ["debug", "file-history", "paste-cache", "shell-snapshots", "todos"] {
        if let Ok(rd) = fs::read_dir(claude_dir().join(sub)) {
            entries.extend(rd.flatten().map(|e| e.path()));
        }
    }
    entries
        .par_iter()
        .filter(|p| !session_of(&name_of(p)).is_some_and(|s| recent.contains(s)))
        .filter(|p| tfs::newest_use(p, cutoff) <= cutoff)
        .map(|p| tfs::remove_entry(p))
        .reduce(Tally::default, |a, b| a + b)
}

/// Session transcripts (--resume history) older than --claude-history days.
/// Only session-named entries go — each project's memory/ directory stays.
fn clean_claude_history() -> Tally {
    let cutoff = util::now() - config::claude_history_days() as f64 * DAY;
    tfs::iter_matches(&format!("{}/projects/*/*", claude_dir().display()))
        .par_iter()
        .filter(|p| session_of(&name_of(p)).is_some())
        .filter(|p| tfs::newest_use(p, cutoff) <= cutoff)
        .map(|p| tfs::remove_entry(p))
        .reduce(Tally::default, |a, b| a + b)
}

/// Claude Code's per-session scratchpads under /private/tmp/claude-<uid>. A
/// scratchpad goes once it and its session's transcript have both sat still
/// for a day.
fn clean_claude_scratch() -> Tally {
    let cutoff = util::now() - DAY;
    let recent = claude_recent_sessions(cutoff);
    tfs::iter_matches(&format!("{}/*/*", claude_tmp().display()))
        .par_iter()
        .filter(|p| {
            let name = name_of(p);
            session_of(&name).is_some_and(|s| !recent.contains(s)) && p.is_dir()
        })
        .filter(|p| tfs::newest_use(p, cutoff) <= cutoff)
        .map(|p| tfs::remove_entry(p))
        .reduce(Tally::default, |a, b| a + b)
}

/// opencode's per-project undo repos, once 30 days stale. `global` is shared,
/// so it stays. Age counts writes only: anything that walks git repos reads
/// every `description`, so atime proves nothing.
fn clean_opencode_snapshots() -> (Tally, Vec<String>) {
    let cutoff = util::now() - 30.0 * DAY;
    let entries: Vec<PathBuf> = fs::read_dir(opencode_snapshots())
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name() != "global" && e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    let done: Vec<(Tally, String)> = entries
        .par_iter()
        .filter(|p| tfs::newest_write(p, cutoff) <= cutoff)
        .map(|p| {
            let f = tfs::purge_tree(p);
            (f, format!("{}: {}", util::prefix_chars(&name_of(p), 12), size(f.freed)))
        })
        .collect();
    let t = done.iter().fold(Tally::default(), |a, (f, _)| a + *f);
    (t, done.into_iter().map(|(_, n)| n).collect())
}

// ── Report-only scans ────────────────────────────────────────────────────────

/// node_modules in projects nobody has installed into for 90 days, from the
/// shared walk of $HOME.
fn node_modules_task() -> Task {
    Task::new("rep_nodemods", "Stale node_modules (90d)", REPORT, |log: Log| async move {
        let scan = home_scan().await;
        let cutoff = util::now() - 90.0 * DAY;
        let hits = tfs::in_scan_pool(move || {
            scan.node_modules
                .par_iter()
                .filter(|(_, newest)| *newest > 0.0 && *newest < cutoff)
                .map(|(root, _)| (tfs::dir_bytes(&root.join("node_modules")), tilde(&root.to_string_lossy())))
                .collect()
        })
        .await;
        tfs::found(hits, &*log, "stale node_modules")
    })
}

/// iPhone/iPad backups. Never deleted: they may be the only copy.
fn report_ios_backups(log: Sink<'_>) -> TaskResult {
    let base = config::home().join("Library/Application Support/MobileSync/Backup");
    let entries = match fs::read_dir(&base) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return TaskResult::note("needs Full Disk Access to size");
        }
        Err(_) => vec![],
    };
    let items = entries
        .par_iter()
        .map(|e| {
            let when = fs::metadata(e).map(|m| util::local_date(util::mtime(&m))).unwrap_or_default();
            (tfs::dir_bytes(e), format!("{}…  last backup {when}", util::prefix_chars(&name_of(e), 12)))
        })
        .collect();
    tfs::found(items, log, "device backups")
}

/// Files over 500 MB in ~/Downloads untouched for 30 days.
fn report_downloads(log: Sink<'_>) -> TaskResult {
    let cutoff = util::now() - 30.0 * DAY;
    let hits = Mutex::new(Vec::new());
    tfs::walk(&config::home().join("Downloads"), true, &|dir, level| {
        level.dirs.retain(|d| !config::is_bundle(&d.name.to_string_lossy()));
        for e in &level.others {
            if e.len >= 500 << 20 && e.mtime.max(e.atime) < cutoff {
                hits.lock().unwrap().push((e.len, tilde(&dir.join(&e.name).to_string_lossy())));
            }
        }
    });
    tfs::found(hits.into_inner().unwrap(), log, "big old downloads")
}

/// macOS installer apps. Often kept on purpose for bootable USB installers.
fn report_installers(log: Sink<'_>) -> TaskResult {
    let items = app_dirs()
        .iter()
        .flat_map(|d| tfs::iter_matches(&format!("{}/Install macOS *.app", d.display())))
        .map(|p| (tfs::dir_bytes(&p), p.to_string_lossy().into_owned()))
        .collect();
    tfs::found(items, log, "macOS installers")
}

/// Where upgraders and caches write as you. Anything root-owned in here was
/// left by a run under sudo, and makes the next upgrade fail with EACCES.
const OWNED_DIRS: &[&str] = &[
    "~/.local", "~/.cache", "~/.config", "~/.npm", "~/.nvm", "~/.rvm", "~/.gem", "~/.cargo", "~/.rustup", "~/.bun",
    "~/.deno", "~/.oh-my-zsh", "~/.vscode", "~/.cursor", "~/Library/Caches", "~/Library/Logs",
    "~/Library/Application Support/Code", "/opt/homebrew", "/usr/local/Homebrew", "/usr/local/Cellar",
];

/// Root-owned paths under bases, grouped by the base's direct child. A
/// root-owned directory is counted once and not entered: the fix is one
/// recursive chown of the group, whatever is inside.
pub fn root_owned(bases: &[&str]) -> HashMap<String, u64> {
    let groups = Mutex::new(HashMap::new());
    bases.par_iter().for_each(|b| {
        let base = expand(b);
        let Ok(m) = fs::symlink_metadata(&base) else { return };
        if m.uid() == 0 {
            *groups.lock().unwrap().entry(base.to_string_lossy().into_owned()).or_insert(0) += 1;
            return;
        }
        scan_root_owned(&base, &base, &groups);
    });
    groups.into_inner().unwrap()
}

fn scan_root_owned(base: &Path, dir: &Path, groups: &Mutex<HashMap<String, u64>>) {
    let Ok(entries) = crate::scan::read_dir(dir, true) else { return };
    let mut subdirs = Vec::new();
    let mut local: HashMap<String, u64> = HashMap::new();
    for e in entries {
        if e.uid == 0 {
            let path = dir.join(&e.name);
            let first = path.strip_prefix(base).ok().and_then(|r| r.components().next());
            let top = match first {
                Some(c) => base.join(c),
                None => path.clone(),
            };
            *local.entry(top.to_string_lossy().into_owned()).or_insert(0) += 1;
        } else if e.is_dir() {
            subdirs.push(dir.join(&e.name));
        }
    }
    if !local.is_empty() {
        let mut g = groups.lock().unwrap();
        for (k, v) in local {
            *g.entry(k).or_insert(0) += v;
        }
    }
    subdirs.par_iter().for_each(|d| scan_root_owned(base, d, groups));
}

/// Owner only: files root creates inherit the directory's group, so that is
/// already right — and Homebrew's Cellar is group admin, not your own.
fn chown_command(paths: &[&String]) -> String {
    let mut sorted: Vec<&&String> = paths.iter().collect();
    sorted.sort();
    let quoted: Vec<String> = sorted.iter().map(|p| util::shell_quote(p)).collect();
    format!("sudo chown -R {} {}", util::user_name(), quoted.join(" "))
}

fn report_root_owned(log: Sink<'_>) -> TaskResult {
    let groups = root_owned(OWNED_DIRS);
    if groups.is_empty() {
        return TaskResult::note("nothing found");
    }
    let mut items: Vec<(&String, &u64)> = groups.iter().collect();
    items.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    for (top, n) in &items {
        log(&format!("{:>7}  {}", thousands(**n), tilde(top)));
    }
    let keys: Vec<&String> = groups.keys().collect();
    let fix = chown_command(&keys);
    log("fix with:");
    log(&format!("  {fix}"));
    let total: u64 = groups.values().sum();
    TaskResult {
        failed: true,
        note: format!("{} root-owned paths — fix in log", thousands(total)),
        failed_cmd: fix,
        failed_tail: items.iter().map(|(t, n)| format!("{}  {t}", thousands(**n))).collect(),
        ..Default::default()
    }
}

// ── Upgrades with repair logic ───────────────────────────────────────────────

/// pipx venvs fail every upgrade with "'pip' is a package and cannot be
/// directly executed" when pipx's shared pip breaks (a Homebrew python
/// upgrade, a run under sudo). `pipx upgrade-shared` rebuilds it and the retry
/// then works; only what still fails gets the heavier reinstall.
const PIPX_DIRS: &[&str] = &["~/.local/pipx", "~/.local/share/pipx"];

async fn python_upgrade(log: Sink<'_>) -> TaskResult {
    let mut cmds = Vec::new();
    if has("pipupgrade") {
        cmds.push(argv(&["pipupgrade", "-y", "-u"]));
    }
    if has("pipx") {
        cmds.push(argv(&["pipx", "upgrade-all"]));
    }
    if has("uv") {
        cmds.push(argv(&["uv", "tool", "upgrade", "--all"]));
    }
    let counter = Mutex::new(0u64);
    let broken: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let counted = |msg: &str| {
        log(msg);
        m_python(msg, &mut counter.lock().unwrap());
        if let Some(m) = RE_PIPX_FAILED.captures(msg) {
            broken.lock().unwrap().extend(m[1].split(',').map(str::trim).filter(|p| !p.is_empty()).map(String::from));
        }
    };
    let pipx_all = argv(&["pipx", "upgrade-all"]);
    let mut total = Series::default();
    let mut notes: Vec<String> = Vec::new();
    let is_broken = || !broken.lock().unwrap().is_empty();
    for cmd in &cmds {
        let mut series = run_series(std::slice::from_ref(cmd), log, Some(&counted), None).await;
        let pipx = *cmd == pipx_all;
        // reinstall = uninstall + install: over root-owned files the uninstall
        // can stop halfway and lose the package. Fix owners first.
        if series.failures > 0 && pipx && is_broken() && !in_pool(|| root_owned(PIPX_DIRS)).await.is_empty() {
            log("pipx has root-owned files — not reinstalling; see Root-owned Files");
            notes.push("pipx has root-owned files".into());
            broken.lock().unwrap().clear();
        }
        if series.failures > 0 && pipx && is_broken() {
            log("rebuilding pipx shared libraries, then retrying");
            broken.lock().unwrap().clear();
            series = run_series(&[argv(&["pipx", "upgrade-shared"]), cmd.clone()], log, Some(&counted), None).await;
            if series.failures == 0 {
                notes.push("pipx shared libraries rebuilt".into());
            }
        }
        if series.failures > 0 && pipx && is_broken() {
            let pkgs = broken.lock().unwrap().clone();
            log(&format!("reinstalling {} pipx package(s) that failed to upgrade", pkgs.len()));
            let reinstall: Vec<Vec<String>> = pkgs.iter().map(|p| argv(&["pipx", "reinstall", p])).collect();
            series = run_series(&reinstall, log, None, None).await;
            let fixed = pkgs.len() as u32 - series.failures;
            if fixed > 0 {
                notes.push(format!("{fixed} pipx venv(s) rebuilt"));
            }
        }
        if series.failures > 0 {
            total.failures += series.failures;
            if total.cmd.is_empty() {
                total.cmd = series.cmd;
                total.tail = series.tail;
            }
        }
    }
    if total.failures > 0 {
        notes.push(fail_note(&total));
    }
    TaskResult {
        pkgs: counter.into_inner().unwrap(),
        failed: total.failures > 0,
        note: notes.join(" · "),
        failed_cmd: total.cmd,
        failed_tail: total.tail,
        ..Default::default()
    }
}

/// rustup update, where a nightly that can't update is a note, not a failure.
/// Nightlies routinely ship without a component you have installed; rustup
/// then keeps the current one and exits non-zero.
async fn rust_upgrade(log: Sink<'_>) -> TaskResult {
    let counter = Mutex::new(0u64);
    let failed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let counted = |msg: &str| {
        log(msg);
        m_rustup(msg, &mut counter.lock().unwrap());
        if let Some(m) = RE_RUSTUP_FAILED.captures(msg) {
            failed.lock().unwrap().push(m[1].to_string());
        }
    };
    let series = run_series(&[argv(&["rustup", "update"])], log, Some(&counted), None).await;
    let pkgs = counter.into_inner().unwrap();
    let failed = failed.into_inner().unwrap();
    if series.failures > 0 && !failed.is_empty() && failed.iter().all(|t| t.starts_with("nightly")) {
        return TaskResult { pkgs, note: "nightly not updated, kept the current one".into(), ..Default::default() };
    }
    TaskResult { pkgs, ..TaskResult::from_series(&series) }
}

/// Unavailable simulators, then runtime images unused for 90 days.
async fn sim_runtimes(log: Sink<'_>) -> TaskResult {
    let mut res = simple_cmds(&[argv(&["xcrun", "simctl", "delete", "unavailable"])], log).await;
    let quiet = AtomicBool::new(false);
    let tee = |msg: &str| {
        log(msg);
        if msg.to_lowercase().contains("no matching images") {
            quiet.store(true, Ordering::Relaxed);
        }
    };
    let rc = run_cmd(&argv(&["xcrun", "simctl", "runtime", "delete", "--notUsedSinceDays", "90"]), &tee).await;
    // Exit 2 with "No matching images" just means nothing was old enough.
    if rc != 0 && !(rc == 2 && quiet.into_inner()) {
        res.failed = true;
        if res.note.is_empty() {
            res.note = "failed: simctl runtime delete".into();
        }
    }
    res
}

/// Apple's `container`: stopped containers and dangling images. Its service
/// is usually down, and that is when stopped containers pile up. Bring it up
/// just for the prune, never installing a kernel, and put it back down.
async fn apple_container_prune(log: Sink<'_>) -> TaskResult {
    let was_up = run_cmd(&argv(&["container", "system", "status"]), &crate::cmd::quiet).await == 0;
    if !was_up && run_cmd(&argv(&["container", "system", "start", "--disable-kernel-install"]), log).await != 0 {
        log("container service would not start, skipping");
        return TaskResult::skipped();
    }
    // Container disks are sparse: count allocated blocks, not what they advertise.
    let root = config::home().join("Library/Application Support/com.apple.container");
    let r = root.clone();
    let before = in_pool(move || tfs::tree_size(&r)).await;
    run_series(&[argv(&["container", "prune"]), argv(&["container", "image", "prune"])], log, None, None).await;
    if !was_up {
        run_cmd(&argv(&["container", "system", "stop"]), log).await;
    }
    let after = in_pool(move || tfs::tree_size(&root)).await;
    TaskResult::cleaned(before.saturating_sub(after), 0)
}

// ── Time Machine local snapshots ─────────────────────────────────────────────

async fn snapshot_dates(log: Sink<'_>) -> Vec<String> {
    let dates = Mutex::new(Vec::new());
    let collect = |msg: &str| {
        log(msg);
        if let Some(m) = RE_SNAPSHOT.captures(msg) {
            dates.lock().unwrap().push(m[1].to_string());
        }
    };
    run_cmd(&argv(&["tmutil", "listlocalsnapshots", "/"]), &collect).await;
    dates.into_inner().unwrap()
}

/// Delete Time Machine's local snapshots — often the biggest single win.
/// Opt-in (--snapshots) because it throws away the local restore points
/// "Enter Time Machine" offers between backups.
pub fn snapshots_task() -> Task {
    Task::new("snapshots", "TM Local Snapshots", SYS, |log: Log| async move {
        if !config::sudo_ok() && !config::dry_run() {
            log("tmutil deletelocalsnapshots is root-only — run tidymac from a terminal so sudo can ask for the password");
            return TaskResult::skipped_because("needs sudo");
        }
        let dates = snapshot_dates(&*log).await;
        if dates.is_empty() {
            return TaskResult::note("none found");
        }
        let mut failures = 0;
        for date in &dates {
            if run_cmd(&argv(&["sudo", "-n", "tmutil", "deletelocalsnapshots", date]), &*log).await != 0 {
                failures += 1;
            }
        }
        TaskResult {
            failed: failures > 0,
            note: format!("{}/{} snapshots deleted", dates.len() - failures, dates.len()),
            ..Default::default()
        }
    })
    .timeout(SLOW_TIMEOUT)
}

/// Explain a run that freed gigabytes but left the free-space number flat.
///
/// Blocks a local snapshot still references stay allocated after the files
/// are deleted, so the disk only gives the space back once the snapshots age
/// out (macOS thins them within about a day, or sooner under pressure).
async fn snapshot_hint(t: &Totals) -> Option<String> {
    if config::dry_run() || t.freed < 1 << 30 || t.disk_freed * 2 > t.freed {
        return None;
    }
    let dates = snapshot_dates(&crate::cmd::quiet).await;
    (!dates.is_empty()).then(|| {
        format!(
            "{} Time Machine local snapshots still hold the freed space; macOS releases it within about a day, or re-run with --snapshots",
            dates.len()
        )
    })
}

pub fn claude_history_task() -> Task {
    tally_task(
        "claudehist",
        &format!("Claude Transcripts ({}d+)", config::claude_history_days()),
        OTHER,
        clean_claude_history,
    )
}

/// What to print after a run: the comparison with the last one, and why the
/// free-space number may not have moved.
pub async fn after_run(records: &[Record], report: Option<&Path>, totals: &Totals) -> Vec<String> {
    let mut lines = crate::report::vs_last_run(records, report);
    if let Some(hint) = snapshot_hint(totals).await {
        lines.push(hint);
    }
    lines
}

// ── Task table ───────────────────────────────────────────────────────────────

fn p(paths: &[&str]) -> Vec<String> {
    strings(paths)
}

fn chrome(support: &str, cache: &str) -> Vec<String> {
    chromium(support, cache)
}

fn electron_plus(base: &str, extra: &[&str]) -> Vec<String> {
    let mut v = electron(base);
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

pub fn all_tasks() -> Vec<Task> {
    let home = config::home();
    let up = Upgrade::default;
    let editor_cmds = editor_clis();
    let mut tasks = collect([
        // ── Upgrades ─────────────────────────────────────────────────────────
        brew_task(),
        omz_task(),
        upgrade("mas", "Mac App Store", vec![argv(&["mas", "upgrade"])], Upgrade { matcher: Some(m_mas), ..up() }),
        util::has_any(&["pipx", "uv", "pipupgrade"]).then(|| {
            Task::new("python", "Python tools", "Upgrades", |log: Log| async move { python_upgrade(&*log).await })
                .timeout(CMD_TIMEOUT)
                .locks(&["python"])
        }),
        upgrade(
            "node",
            "Node globals",
            vec![argv(&["npm", "-g", "update"])],
            Upgrade { matcher: Some(m_npm), locks: vec!["npm"], ..up() },
        ),
        has("rustup").then(|| {
            Task::new("rust", "Rust", "Upgrades", |log: Log| async move { rust_upgrade(&*log).await })
                .timeout(CMD_TIMEOUT)
                .locks(&["rust"])
        }),
        upgrade(
            "ruby",
            "Ruby gems",
            vec![argv(&["gem", "update", "--system"]), argv(&["gem", "update"])],
            Upgrade { matcher: Some(m_gem), locks: vec!["gem"], ..up() },
        ),
        upgrade(
            "macos",
            "macOS updates",
            vec![argv(&["softwareupdate", "-ia"])],
            Upgrade { matcher: Some(m_swu), timeout: SLOW_TIMEOUT, ..up() },
        ),
        // Self-updaters, only for copies Homebrew doesn't own. `claude update`
        // swaps the binary under running sessions; they keep the old one until
        // restarted, which is fine.
        upgrade("claude", "Claude Code CLI", vec![argv(&["claude", "update"])], Upgrade { when: self_updating("claude"), ..up() }),
        upgrade("bunup", "Bun", vec![argv(&["bun", "upgrade"])], Upgrade { when: self_updating("bun"), ..up() }),
        upgrade("denoup", "Deno", vec![argv(&["deno", "upgrade"])], Upgrade { when: self_updating("deno"), ..up() }),
        upgrade(
            "mise",
            "mise tools",
            if self_updating("mise") {
                vec![argv(&["mise", "upgrade"]), argv(&["mise", "self-update", "--yes"])]
            } else {
                vec![argv(&["mise", "upgrade"])]
            },
            Upgrade { locks: vec!["mise"], ..up() },
        ),
        upgrade("asdf", "asdf plugins", vec![argv(&["asdf", "plugin", "update", "--all"])], up()),
        upgrade("gcloud", "gcloud components", vec![argv(&["gcloud", "components", "update", "--quiet"])], up()),
        // Left out on purpose: `flutter upgrade` can break projects pinned to
        // a channel or version.
        upgrade(
            "editorext",
            "Editor extensions",
            editor_cmds.clone(),
            Upgrade { require: editor_cmds.iter().map(|c| c[0].clone()).collect(), when: !editor_cmds.is_empty(), ..up() },
        ),
        // ── System ───────────────────────────────────────────────────────────
        Some(path_task("caches", "User Caches", SYS, p(&["~/Library/Caches/*"]))),
        Some(path_task("crash", "Crash Reports", SYS, p(&["~/Library/Application Support/CrashReporter/*"]))),
        // min_age: don't yank temp files out from under processes running now.
        Some(aged_path_task("tmp", "Temp Dirs", SYS, p(&["/tmp/*", "/var/tmp/*"]), DAY)),
        Some(path_task("quicklook", "QuickLook Cache", SYS, p(&["~/Library/Caches/com.apple.QuickLook.thumbnailcache/*"]))),
        Some(path_task("savedstate", "Saved App State", SYS, p(&["~/Library/Saved Application State/*"]))),
        Some(path_task("diag", "Diagnostic Reports", SYS, p(&["~/Library/DiagnosticReports/*"]))),
        Some(path_task("identity", "Identity Caches", SYS, p(&["~/Library/IdentityCaches/*"]))),
        Some(path_task("maildown", "Mail Downloads", SYS, p(&["~/Library/Mail Downloads/*"]))),
        Some(path_task(
            "incomplete",
            "Incomplete Downloads",
            SYS,
            p(&["~/Downloads/*.download", "~/Downloads/*.crdownload", "~/Downloads/*.part"]),
        )),
        Some(path_task("shellres", "Shell History Residue", SYS, p(&["~/.zsh_history.bak*", "~/.zcompdump*"]))),
        Some(tally_task("oldlogs", "Old Logs (30d+)", SYS, clean_old_logs).locks(&["lib-logs"])),
        Some(Task::new("trash", "Trash", SYS, |log: Log| async move {
            tfs::clean_paths(trash_patterns(), &*log, 0.0).await
        })),
        Some(tally_task_on("langpacks", "Non-English Lang Packs", SYS, clean_lang_packs, true).locks(&["app-support"])),
        Some(home_sweep_task()),
        // Sandboxed apps keep their caches out of ~/Library/Caches, so the
        // sweep above never sees them — on a busy Mac this is usually the
        // biggest single win after Xcode.
        Some(path_task("containers", "Sandboxed App Caches", SYS, p(&["~/Library/Containers/*/Data/Library/Caches/*"]))),
        Some(path_task("groupcache", "Group Container Caches", SYS, p(&["~/Library/Group Containers/*/Library/Caches/*"]))),
        Some(path_task("appsupcache", "App Support Caches", SYS, p(&["~/Library/Application Support/Caches/*"]))),
        // Docker Desktop's updater stages a whole Docker.app here and can
        // leave it behind. The bundle keeps its build date, so age the dir.
        Some(aged_path_task(
            "dockerinst",
            "Docker Update Staging",
            SYS,
            p(&["~/Library/Application Support/com.docker.install/in_progress"]),
            DAY,
        )),
        Some(fs_task("codesign", "App Code-Sign Clones", SYS, clean_code_sign_clones)),
        Some(path_task(
            "ipsw",
            "Device Software Updates",
            SYS,
            p(&["~/Library/iTunes/iPhone Software Updates/*", "~/Library/iTunes/iPad Software Updates/*"]),
        )),
        wallpaper()
            .join("aerials/videos")
            .is_dir()
            .then(|| fs_task("aerials", "Unused Aerial Videos", SYS, clean_aerials).locks(&["app-support"])),
        home.join(".cache")
            .is_dir()
            .then(|| fs_task("dotcache", "Stale ~/.cache (30d+)", SYS, clean_stale_dot_cache).locks(&["dot-cache"])),
        brew_cleanup_task(),
        has("docker").then(|| {
            Task::new("docker", "Docker Prune", SYS, |log: Log| async move { container_prune("docker", &*log).await })
                .timeout(CMD_TIMEOUT)
        }),
        has("podman").then(|| {
            Task::new("podman", "Podman Prune", SYS, |log: Log| async move { container_prune("podman", &*log).await })
                .timeout(CMD_TIMEOUT)
        }),
        has("container").then(|| {
            Task::new("applecont", "Apple container Prune", SYS, |log: Log| async move {
                apple_container_prune(&*log).await
            })
            .timeout(CMD_TIMEOUT)
            .locks(&["app-support"])
        }),
        Some(cmds_task("dns", "DNS Cache", SYS, vec![argv(&["dscacheutil", "-flushcache"])])),
        has("atsutil").then(|| {
            cmds_task("fontcache", "Font Caches", SYS, vec![argv(&["atsutil", "databases", "-removeUser"])])
                .timeout(CMD_TIMEOUT)
        }),
        // ── Browsers ─────────────────────────────────────────────────────────
        app(
            "safari",
            "Safari",
            BROWSERS,
            &[
                "~/Library/Caches/com.apple.Safari/*",
                "~/Library/Containers/com.apple.Safari/Data/Library/Caches/*",
                "~/Library/Safari/History.db-shm",
            ],
            &["/Applications/Safari.app"],
        ),
        app_task(
            "chrome",
            "Chrome",
            BROWSERS,
            chrome("~/Library/Application Support/Google/Chrome", "~/Library/Caches/Google/Chrome"),
            &["/Applications/Google Chrome.app"],
        ),
        app_task(
            "canary",
            "Chrome Canary",
            BROWSERS,
            chrome("~/Library/Application Support/Google/Chrome Canary", "~/Library/Caches/Google/Chrome Canary"),
            &["/Applications/Google Chrome Canary.app"],
        ),
        app_task(
            "chromium",
            "Chromium",
            BROWSERS,
            chrome("~/Library/Application Support/Chromium", "~/Library/Caches/Chromium"),
            &["/Applications/Chromium.app"],
        ),
        // terminal-browser: a Chromium profile in Application Support, whose
        // HTTP, code and service-worker caches reach gigabytes.
        closed_app_task(
            "termbrowser",
            "terminal-browser",
            BROWSERS,
            electron("~/Library/Application Support/terminal-browser-*"),
            "~/Library/Application Support/terminal-browser-*",
            &["/terminal-browser/app/", "Application Support/terminal-browser-"],
        ),
        app_task(
            "brave",
            "Brave",
            BROWSERS,
            chrome(
                "~/Library/Application Support/BraveSoftware/Brave-Browser",
                "~/Library/Caches/BraveSoftware/Brave-Browser",
            ),
            &["/Applications/Brave Browser.app"],
        ),
        app_task(
            "edge",
            "Edge",
            BROWSERS,
            chrome("~/Library/Application Support/Microsoft Edge", "~/Library/Caches/Microsoft Edge"),
            &["/Applications/Microsoft Edge.app"],
        ),
        app_task(
            "vivaldi",
            "Vivaldi",
            BROWSERS,
            chrome("~/Library/Application Support/Vivaldi", "~/Library/Caches/Vivaldi"),
            &["/Applications/Vivaldi.app"],
        ),
        app_task(
            "opera",
            "Opera",
            BROWSERS,
            chrome("~/Library/Application Support/com.operasoftware.Opera", "~/Library/Caches/com.operasoftware.Opera"),
            &["/Applications/Opera.app"],
        ),
        app_task(
            "dia",
            "Dia",
            BROWSERS,
            chrome("~/Library/Application Support/Dia", "~/Library/Caches/Dia"),
            &["/Applications/Dia.app"],
        ),
        app_task(
            "arc",
            "Arc",
            BROWSERS,
            chrome("~/Library/Application Support/Arc/User Data", "~/Library/Caches/Arc"),
            &["/Applications/Arc.app"],
        ),
        // Gecko keeps its disk cache per profile under ~/Library/Caches.
        app(
            "firefox",
            "Firefox",
            BROWSERS,
            &["~/Library/Caches/Firefox/Profiles/*/cache2/*", "~/Library/Caches/Firefox/Profiles/*/startupCache/*"],
            &["/Applications/Firefox.app"],
        ),
        app(
            "zen",
            "Zen",
            BROWSERS,
            &["~/Library/Caches/zen/Profiles/*/cache2/*", "~/Library/Caches/zen/Profiles/*/startupCache/*"],
            &["/Applications/Zen Browser.app", "/Applications/Zen.app"],
        ),
        app("librewolf", "LibreWolf", BROWSERS, &["~/Library/Caches/LibreWolf/Profiles/*/cache2/*"], &["/Applications/LibreWolf.app"]),
        app(
            "tor",
            "Tor Browser",
            BROWSERS,
            &["~/Library/Caches/TorBrowser-Data/Browser/Caches/*"],
            &["/Applications/Tor Browser.app"],
        ),
        app("orion", "Orion", BROWSERS, &["~/Library/Caches/com.kagi.kagimacOS/*"], &["/Applications/Orion.app"]),
        // Chrome's updater keeps every extension/component download it has
        // fetched; losing it only means full rather than delta downloads.
        dir_task(
            "gupdater",
            "Google Updater cache",
            BROWSERS,
            &["~/Library/Application Support/Google/GoogleUpdater/crx_cache/*"],
            &["~/Library/Application Support/Google/GoogleUpdater/crx_cache"],
        ),
        // ── Dev — JS/Node ────────────────────────────────────────────────────
        npm_task(),
        cmd_task("yarn", "Yarn", JS, &["~/Library/Caches/Yarn/*"], &["yarn"]),
        pnpm_task(),
        cmd_task("bun", "Bun", JS, &["~/.bun/install/cache/*"], &["bun"]),
        dir_task("nodegyp", "node-gyp", JS, &["~/.node-gyp/*"], &["~/.node-gyp"]),
        dir_task("webpack", "Webpack", JS, &["~/.cache/webpack/*"], &["~/.cache/webpack"]),
        dir_task("vite", "Vite", JS, &["~/.cache/vite/*"], &["~/.cache/vite"]),
        dir_task("turbo", "Turbo", JS, &["~/.turbo/*"], &["~/.turbo"]),
        dir_task("puppeteer", "Puppeteer", JS, &["~/.cache/puppeteer/*"], &["~/.cache/puppeteer"]),
        dir_task("electron", "Electron", JS, &["~/.electron/*"], &["~/.electron"]),
        cmd_task("npx", "npx cache", JS, &["~/.npm/_npx/*"], &["npm"]),
        dir_task("nvmcache", "nvm cache", JS, &["~/.nvm/.cache/*"], &["~/.nvm/.cache"]),
        dir_task("cypress", "Cypress", JS, &["~/Library/Caches/Cypress/*"], &["~/Library/Caches/Cypress"]),
        dir_task("esbuild", "esbuild", JS, &["~/.cache/esbuild/*"], &["~/.cache/esbuild"]),
        dir_task("nx", "Nx", JS, &["~/.cache/nx/*"], &["~/.cache/nx"]),
        // ── Dev — JVM ────────────────────────────────────────────────────────
        cmd_task("gradle", "Gradle", JVM, &["~/.gradle/caches/*", "~/.gradle/daemon/*"], &["gradle"]),
        // ~/.m2/repository is the local repository, not a cache: wiping it
        // re-downloads every dependency of every project. These are the stale
        // resolution markers and partial downloads, which are pure junk.
        cmd_task("maven", "Maven metadata", JVM, MAVEN_JUNK, &["mvn"]),
        // ── Dev — Python ─────────────────────────────────────────────────────
        pip_task(),
        cmd_task("poetry", "Poetry", PY, &["~/Library/Caches/pypoetry/*"], &["poetry"]),
        cmd_task("pyenv", "pyenv", PY, &["~/.pyenv/cache/*"], &["pyenv"]),
        cmd_task("conda", "Conda", PY, &["~/.conda/pkgs/*"], &["conda", "mamba"]),
        uv_cache_task(),
        dir_task("precommit", "pre-commit", PY, &["~/.cache/pre-commit/*"], &["~/.cache/pre-commit"]),
        dir_task("pipxcache", "pipx cache", PY, &["~/Library/Caches/pipx/*"], &["~/Library/Caches/pipx"]),
        dir_task("jupyter", "Jupyter runtime", PY, &["~/Library/Jupyter/runtime/*"], &["~/Library/Jupyter/runtime"]),
        // ── Dev — Go ─────────────────────────────────────────────────────────
        go_build_task(),
        cmd_task("gomod", "Go module cache", GO, &["~/go/pkg/mod/cache/*"], &["go"]),
        cmd_task("gopls", "gopls cache", GO, &["~/Library/Caches/gopls/*"], &["gopls"]),
        // ── Dev — Rust ───────────────────────────────────────────────────────
        cmd_task("cargo", "Cargo registry", RUST, &["~/.cargo/registry/cache/*"], &["cargo"]),
        cmd_task("rustup", "Rustup downloads", RUST, &["~/.rustup/downloads/*", "~/.rustup/tmp/*"], &["rustup"]),
        cmd_task("cargosrc", "Cargo sources", RUST, &["~/.cargo/registry/src/*"], &["cargo"]),
        dir_task("sccache", "sccache", RUST, &["~/Library/Caches/Mozilla.sccache/*"], &["~/Library/Caches/Mozilla.sccache"]),
        // ── Dev — Ruby/PHP ───────────────────────────────────────────────────
        // ~/.gem/ruby/<ver>/gems holds *installed* gems — only the downloaded
        // .gem archives and the remote spec cache are safe to drop.
        cmd_task("gem", "Gem cache", RUBY, &["~/.gem/ruby/*/cache/*", "~/.gem/specs/*", "~/.gem/cache/*"], &["gem"]),
        cmd_task("bundler", "Bundler", RUBY, &["~/.bundle/cache/*"], &["bundle"]),
        cmd_task("composer", "Composer", RUBY, &["~/Library/Caches/composer/*"], &["composer"]),
        // ── Dev — Other ──────────────────────────────────────────────────────
        nuget_task(),
        cmd_task("swiftpm", "Swift PM", OTHER, &["~/.cache/org.swift.swiftpm/*"], &["swift"]),
        cmd_task("deno", "Deno", OTHER, &["~/Library/Caches/deno/*"], &["deno"]),
        dir_task("torch", "PyTorch", OTHER, &["~/.cache/torch/*"], &["~/.cache/torch"]),
        dir_task("hf", "Hugging Face", OTHER, &["~/.cache/huggingface/*"], &["~/.cache/huggingface"]),
        cmd_task("kubectl", "kubectl", OTHER, &["~/.kube/cache/*"], &["kubectl"]),
        cmd_task("aws", "AWS CLI", OTHER, &["~/.aws/cli/cache/*"], &["aws"]),
        cmd_task("gh", "GitHub CLI", OTHER, &["~/.cache/gh/*"], &["gh"]),
        cmd_task("helm", "Helm", OTHER, &["~/Library/Caches/helm/*"], &["helm"]),
        cmd_task("terraform", "Terraform", OTHER, &["~/.terraform.d/plugin-cache/*"], &["terraform", "tofu"]),
        cmd_task("ccache", "ccache", OTHER, &["~/.ccache/*", "~/Library/Caches/ccache/*"], &["ccache"]),
        dir_task("gcloud", "gcloud logs", OTHER, &["~/.config/gcloud/logs/*"], &["~/.config/gcloud/logs"]),
        dir_task("ansible", "Ansible tmp", OTHER, &["~/.ansible/tmp/*"], &["~/.ansible/tmp"]),
        dir_task("zig", "Zig", OTHER, &["~/.cache/zig/*"], &["~/.cache/zig"]),
        dir_task("ytdlp", "yt-dlp", OTHER, &["~/.cache/yt-dlp/*"], &["~/.cache/yt-dlp"]),
        dir_task("ollamalog", "Ollama logs", OTHER, &["~/.ollama/logs/*"], &["~/.ollama/logs"]),
        dir_task(
            "claudecli",
            "Claude Code",
            OTHER,
            &["~/Library/Caches/claude-cli-nodejs/*"],
            &["~/Library/Caches/claude-cli-nodejs"],
        ),
        claude_dir().is_dir().then(|| tally_task("claudestate", "Claude Code state (30d+)", OTHER, clean_claude_state)),
        claude_tmp()
            .is_dir()
            .then(|| tally_task("claudetmp", "Claude Code scratchpads (1d+)", OTHER, clean_claude_scratch)),
        opencode_snapshots()
            .is_dir()
            .then(|| fs_task("opencodesnap", "opencode snapshots (30d+)", OTHER, clean_opencode_snapshots)),
        // ── IDEs & Editors ───────────────────────────────────────────────────
        app("xcodedev", "Xcode DerivedData", IDE, &["~/Library/Developer/Xcode/DerivedData/*"], XCODE),
        app("xcodearch", "Xcode Archives", IDE, &["~/Library/Developer/Xcode/Archives/*"], XCODE),
        app("xcodedoc", "Xcode DocCache", IDE, &["~/Library/Developer/Xcode/DocumentationCache/*"], XCODE),
        app("xcodelogs", "Xcode Device Logs", IDE, &["~/Library/Developer/Xcode/iOS Device Logs/*"], XCODE),
        // Symbol dumps re-fetched from the device the next time you attach it.
        app(
            "xcodedevsup",
            "Xcode Device Support",
            IDE,
            &[
                "~/Library/Developer/Xcode/iOS DeviceSupport/*",
                "~/Library/Developer/Xcode/watchOS DeviceSupport/*",
                "~/Library/Developer/Xcode/tvOS DeviceSupport/*",
            ],
            XCODE,
        ),
        app("xcodecache", "Xcode Caches", IDE, &["~/Library/Caches/com.apple.dt.Xcode/*"], XCODE),
        app("simulator", "iOS Simulator", IDE, &["~/Library/Developer/CoreSimulator/Caches/*"], XCODE),
        has("xcrun").then(|| {
            Task::new("sim_runtimes", "Sim Runtimes (unused)", IDE, |log: Log| async move { sim_runtimes(&*log).await })
                .timeout(CMD_TIMEOUT)
        }),
        EDITOR_EXT_DIRS
            .iter()
            .any(|(root, _)| expand(root).join(".obsolete").is_file())
            .then(|| fs_task("extobsolete", "Obsolete Extensions", IDE, clean_obsolete_extensions)),
        Path::new("/Applications/Android Studio.app").exists().then(|| {
            Task::new("androidstudio", "Android Studio", IDE, |log: Log| async move {
                let base = config::home().join("Library/Caches/Google");
                let paths: Vec<String> = tfs::iter_matches(&format!("{}/AndroidStudio*", base.display()))
                    .into_iter()
                    .filter(|p| p.is_dir())
                    .map(|p| format!("{}/*", p.display()))
                    .collect();
                tfs::clean_paths(paths, &*log, 0.0).await
            })
            .locks(&["lib-caches"])
        }),
        dir_task(
            "jetbrains",
            "JetBrains",
            IDE,
            &["~/Library/Caches/JetBrains/*", "~/Library/Logs/JetBrains/*"],
            &["~/Library/Caches/JetBrains"],
        ),
        app_task("vscode", "VS Code", IDE, editor("Code"), &["/Applications/Visual Studio Code.app"]),
        app_task("cursor", "Cursor", IDE, editor("Cursor"), &["/Applications/Cursor.app"]),
        app_task("windsurf", "Windsurf", IDE, editor("Windsurf"), &["/Applications/Windsurf.app"]),
        app("zed", "Zed", IDE, &["~/.cache/zed/*", "~/Library/Logs/Zed/*"], &["/Applications/Zed.app"]),
        // Language servers, Node and Prettier Zed downloads on its own and
        // fetches again when a file needs them. Extensions stay: you chose them.
        closed_app_task(
            "zedtools",
            "Zed language servers",
            IDE,
            p(&[
                "~/Library/Application Support/Zed/languages/*",
                "~/Library/Application Support/Zed/node/*",
                "~/Library/Application Support/Zed/prettier/*",
            ]),
            "~/Library/Application Support/Zed/languages",
            &["/Zed.app/"],
        ),
        app(
            "sublime",
            "Sublime Text",
            IDE,
            &["~/Library/Caches/com.sublimetext.4/*", "~/Library/Caches/com.sublimetext.3/*"],
            &["/Applications/Sublime Text.app"],
        ),
        dir_task("nvimcache", "Neovim", IDE, &["~/.cache/nvim/*"], &["~/.cache/nvim"]),
        dir_task("androidsdk", "Android SDK", IDE, &["~/.android/cache/*", "~/.android/build-cache/*"], &["~/.android"]),
        cmd_task("cocoapods", "CocoaPods", IDE, &["~/Library/Caches/CocoaPods/*"], &["pod"]),
        cmd_task("flutter", "Flutter engine", IDE, &["~/Library/Caches/flutter_engine/*"], &["flutter"]),
        // ~/.pub-cache/bin and global_packages hold `pub global activate`
        // tools; only the package sources, which `pub get` re-fetches, go.
        cmd_task(
            "pubcache",
            "Pub cache",
            IDE,
            &["~/.pub-cache/hosted/*/*", "~/.pub-cache/git/*", "~/.pub-cache/_temp/*"],
            &["flutter", "dart"],
        ),
        // ── Apps ─────────────────────────────────────────────────────────────
        electron_app("slack", "Slack", "Slack", "/Applications/Slack.app"),
        electron_app("discord", "Discord", "discord", "/Applications/Discord.app"),
        electron_app("signal", "Signal", "Signal", "/Applications/Signal.app"),
        electron_app("notion", "Notion", "Notion", "/Applications/Notion.app"),
        electron_app("obsidian", "Obsidian", "obsidian", "/Applications/Obsidian.app"),
        electron_app("postman", "Postman", "Postman", "/Applications/Postman.app"),
        electron_app("insomnia", "Insomnia", "Insomnia", "/Applications/Insomnia.app"),
        electron_app("claudeapp", "Claude", "Claude", "/Applications/Claude.app"),
        electron_app("ghdesktop", "GitHub Desktop", "GitHub Desktop", "/Applications/GitHub Desktop.app"),
        app_task(
            "lmstudio",
            "LM Studio",
            APPS,
            electron_plus("~/Library/Application Support/LM Studio", &["~/.cache/lm-studio/*"]),
            &["/Applications/LM Studio.app"],
        ),
        // Media caches: both apps re-download whatever they need on demand.
        app(
            "telegram",
            "Telegram",
            APPS,
            &[
                "~/Library/Application Support/Telegram Desktop/tdata/user_data*/cache/*",
                "~/Library/Application Support/Telegram Desktop/tdata/user_data*/media_cache/*",
            ],
            &["/Applications/Telegram.app", "/Applications/Telegram Desktop.app"],
        ),
        app(
            "spotify",
            "Spotify",
            APPS,
            &["~/Library/Caches/com.spotify.client/*", "~/Library/Application Support/Spotify/PersistentCache/*"],
            &["/Applications/Spotify.app"],
        ),
        app(
            "zoom",
            "Zoom",
            APPS,
            &["~/Library/Caches/us.zoom.xos/*", "~/Library/Caches/us.zoom.xos.AutoUpdater/*"],
            &["/Applications/zoom.us.app"],
        ),
        app_task(
            "teams_classic",
            "Teams (Classic)",
            APPS,
            electron("~/Library/Application Support/Microsoft/Teams"),
            &["/Applications/Microsoft Teams classic.app"],
        ),
        app(
            "teams_new",
            "Teams (New)",
            APPS,
            &["~/Library/Group Containers/UBF8T346G9.com.microsoft.teams/Cache/*"],
            &["/Applications/Microsoft Teams.app"],
        ),
        app(
            "steam",
            "Steam",
            APPS,
            &[
                "~/Library/Application Support/Steam/appcache/*",
                "~/Library/Application Support/Steam/depotcache/*",
                "~/Library/Application Support/Steam/logs/*",
            ],
            &["/Applications/Steam.app"],
        ),
        app("dropbox", "Dropbox", APPS, &["~/Dropbox/.dropbox.cache/*"], &["/Applications/Dropbox.app"]),
        app(
            "adobe",
            "Adobe Media Cache",
            APPS,
            &[
                "~/Library/Application Support/Adobe/Common/Media Cache Files/*",
                "~/Library/Application Support/Adobe/Common/Peak Files/*",
            ],
            &["/Applications/Adobe Creative Cloud.app"],
        ),
        app("dockerlogs", "Docker Desktop", APPS, &["~/Library/Containers/com.docker.docker/Data/log/*"], &["/Applications/Docker.app"]),
        app("vlc", "VLC", APPS, &["~/Library/Caches/org.videolan.vlc/*"], &["/Applications/VLC.app"]),
        app("transmission", "Transmission", APPS, &["~/Library/Caches/org.m0k.transmission/*"], &["/Applications/Transmission.app"]),
        app(
            "whatsapp",
            "WhatsApp",
            APPS,
            &["~/Library/Containers/net.whatsapp.WhatsApp/Data/Library/Caches/*"],
            &["/Applications/WhatsApp.app"],
        ),
        app("utm", "UTM", APPS, &["~/Library/Containers/com.utmapp.UTM/Data/Library/Caches/*"], &["/Applications/UTM.app"]),
        app(
            "libreoffice",
            "LibreOffice",
            APPS,
            &["~/Library/Application Support/LibreOffice/4/cache/*"],
            &["/Applications/LibreOffice.app"],
        ),
    ]);
    // ── Report only ──────────────────────────────────────────────────────────
    // Big, and not ours to delete: listed in the log and report, left in place.
    tasks.extend([
        node_modules_task(),
        report_task("rep_backups", "iOS Device Backups", report_ios_backups),
        report_task("rep_downloads", "Big Old Downloads", report_downloads),
        report_task("rep_installers", "macOS Installers", report_installers),
        report_task_on("rep_rootowned", "Root-owned Files", report_root_owned, true),
    ]);
    tasks
}

const XCODE: &[&str] = &["/Applications/Xcode.app"];

const MAVEN_JUNK: &[&str] = &[
    "~/.m2/repository/**/*.lastUpdated",
    "~/.m2/repository/**/_remote.repositories",
    "~/.m2/repository/**/resolver-status.properties",
    "~/.m2/repository/**/*.part",
    "~/.m2/repository/**/*.lock",
];

/// A VS Code-family editor's Electron caches, cached data and logs.
fn editor(dir: &str) -> Vec<String> {
    let base = format!("~/Library/Application Support/{dir}");
    electron_plus(&base, &[&format!("{base}/CachedData/*"), &format!("{base}/logs/*")])
}

fn electron_app(id: &str, name: &str, dir: &str, bundle: &str) -> Option<Task> {
    app_task(id, name, APPS, electron(&format!("~/Library/Application Support/{dir}")), &[bundle])
}
