//! Linux (tuned for Ubuntu): the task table, root-only tasks, systemd timer.

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use regex::Regex;

use crate::cmd::{Log, Sink, argv, run_cmd, run_series};
use crate::common::*;
use crate::config::{self, CMD_TIMEOUT, DAY, SLOW_TIMEOUT};
use crate::engine::{Task, collect};
use crate::fs::{self as tfs, in_pool};
use crate::report::{Record, Totals};
use crate::result::{TaskResult, fail_note};
use crate::util::{self, expand, has};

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

/// Prefix cmd with a non-interactive sudo unless we already are root.
fn root(cmd: &[&str]) -> Vec<String> {
    if config::euid() == 0 { argv(cmd) } else { [&["sudo", "-n"][..], cmd].concat().iter().map(|s| s.to_string()).collect() }
}

/// A task that needs root: skipped unless sudo was settled up front.
fn root_task<F, Fut>(id: &str, name: &str, sub: &str, f: F) -> Task
where
    F: Fn(Log) -> Fut + Send + Sync + Clone + 'static,
    Fut: std::future::Future<Output = TaskResult> + Send + 'static,
{
    Task::new(id, name, sub, move |log: Log| {
        let f = f.clone();
        async move {
            if !config::sudo_ok() && !config::dry_run() {
                log("needs root — run tidy from a terminal (it asks once) or as root");
                return TaskResult::skipped_because("needs sudo");
            }
            f(log).await
        }
    })
}

// ── User-level sweeps ────────────────────────────────────────────────────────

/// The freedesktop trash in $HOME, plus the per-user one on every mounted
/// volume — files deleted from a USB disk land there, not in $HOME.
fn trash_patterns() -> Vec<String> {
    let home = config::home();
    let mut roots = vec![home.join(".local/share/Trash")];
    let user = util::name_of(home);
    for mounts in [Path::new("/media").join(&user), Path::new("/run/media").join(&user), PathBuf::from("/mnt")] {
        if let Ok(rd) = fs::read_dir(&mounts) {
            for vol in rd.flatten() {
                let trash = vol.path().join(format!(".Trash-{}", config::uid()));
                if trash.is_dir() {
                    roots.push(trash);
                }
            }
        }
    }
    roots
        .iter()
        .flat_map(|r| ["files", "info", "expunged"].map(|sub| format!("{}/{sub}/*", r.display())))
        .collect()
}

/// ~/.cache entries the blanket sweep leaves alone: either a dedicated task
/// cleans them more carefully (uv prunes, pip purges, hf/torch hold models
/// that take hours to re-download), or has its own row — sweeping those here
/// too would bill the same bytes twice in a dry run — or they are live state
/// that merely happens to live under .cache.
const DOT_CACHE_KEEP: &[&str] = &[
    "uv", "pip", "huggingface", "torch", "pre-commit", "lm-studio", "thumbnails", "mozilla", "zen", "librewolf",
    "BraveSoftware", "google-chrome", "google-chrome-beta", "chromium", "microsoft-edge", "vivaldi", "opera", "yarn",
    "node-gyp", "electron", "JetBrains", "spotify", "keyring", "gnome-software", "ibus", "ibus-table", "tracker3",
    "evolution", "ubuntu-pro", "update-manager-core", "claude", "opencode", "claude-cli-nodejs",
    "motd.legal-displayed",
];

/// ~/.cache is the XDG cache root — the Linux ~/Library/Caches.
fn dot_cache_paths() -> Vec<String> {
    let base = config::home().join(".cache");
    fs::read_dir(&base)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !DOT_CACHE_KEEP.contains(&n.as_str()))
                .map(|n| base.join(n).to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Snaps and flatpaks each get a private $HOME, so their caches never land in
/// ~/.cache. Apps with a dedicated row are left to it.
const SNAP_OWN_ROW: &[&str] = &[
    "firefox", "chromium", "brave", "opera", "code", "slack", "discord", "signal-desktop", "obsidian", "postman",
    "insomnia", "teams-for-linux", "spotify", "telegram-desktop", "libreoffice",
];
const FLATPAK_OWN_ROW: &[&str] = &[
    "org.mozilla.firefox", "org.chromium.Chromium", "com.brave.Browser", "com.google.Chrome", "com.microsoft.Edge",
    "com.vivaldi.Vivaldi", "app.zen_browser.zen", "io.gitlab.librewolf-community", "com.visualstudio.code",
    "com.slack.Slack", "com.discordapp.Discord", "org.signal.Signal", "md.obsidian.Obsidian", "com.spotify.Client",
    "org.telegram.desktop", "com.valvesoftware.Steam", "org.libreoffice.LibreOffice",
];

fn sandbox_paths() -> Vec<String> {
    let home = config::home();
    let mut paths = Vec::new();
    for (base, own, subs) in [
        (home.join("snap"), SNAP_OWN_ROW, &["common/.cache", "current/.cache"][..]),
        (home.join(".var/app"), FLATPAK_OWN_ROW, &["cache"][..]),
    ] {
        let Ok(rd) = fs::read_dir(&base) else { continue };
        for app in rd.flatten() {
            let name = app.file_name().to_string_lossy().into_owned();
            if !own.contains(&name.as_str()) && app.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                paths.extend(subs.iter().map(|s| format!("{}/{s}/*", app.path().display())));
            }
        }
    }
    paths
}

// ── Root-only tasks ──────────────────────────────────────────────────────────

static RE_APT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+) upgraded, ").unwrap());
static RE_APT_FREED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"After this operation, ([\d.,]+) ([kMG]B) disk space will be freed").unwrap());
static RE_FWUPD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:Successfully installed|Downloading .* for )").unwrap());
static RE_SNAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\S+) .*\brefreshed\b").unwrap());
static RE_SNAP_DISABLED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\S+)\s+\S+\s+(\d+)\s+.*\bdisabled\b").unwrap());
static RE_JOURNAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Vacuuming done, freed ([\d.]+)([BKMGT])").unwrap());
static RE_FLATPAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\.\s+(?:\[.\]\s+)?\S+\s+\S+\s+[ui]\s").unwrap());
static RE_CARGO_UPD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^Overall updated (\d+) packages?").unwrap());

fn dpkg_residual() -> Vec<String> {
    util::capture(&["dpkg-query", "-W", "-f", "${db:Status-Abbrev} ${Package}\\n"], 60)
        .map(|out| {
            out.lines()
                .filter(|l| l.starts_with("rc") && l.split_whitespace().count() == 2)
                .filter_map(|l| l.split_whitespace().nth(1).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

async fn apt(log: Sink<'_>) -> TaskResult {
    let pkgs = AtomicU64::new(0);
    let freed = AtomicU64::new(0);
    let counted = |msg: &str| {
        log(msg);
        if let Some(n) = RE_APT.captures(msg).and_then(|m| m[1].parse::<u64>().ok()) {
            pkgs.fetch_max(n, Ordering::Relaxed);
        }
        if let Some(m) = RE_APT_FREED.captures(msg) {
            let mult = match &m[2] {
                "kB" => 1e3,
                "MB" => 1e6,
                _ => 1e9,
            };
            if let Ok(v) = m[1].replace(',', "").parse::<f64>() {
                freed.fetch_add((v * mult) as u64, Ordering::Relaxed);
            }
        }
    };
    let opts = ["-y", "-o", "Dpkg::Options::=--force-confdef", "-o", "Dpkg::Options::=--force-confold"];
    let mut cmds = vec![
        root(&["apt-get", "update"]),
        // full-upgrade, not upgrade: plain upgrade holds back anything whose
        // dependencies changed, which on Ubuntu is every kernel update.
        root(&[&["apt-get", "full-upgrade"][..], &opts].concat()),
        root(&[&["apt-get", "autoremove", "--purge"][..], &opts].concat()),
    ];
    // Packages removed without --purge leave their config behind in state
    // "rc"; nothing uses it, and it clutters every dpkg listing.
    let residual = in_pool(dpkg_residual).await;
    if !residual.is_empty() {
        let mut purge: Vec<&str> = vec!["apt-get", "purge"];
        purge.extend(opts);
        purge.extend(residual.iter().map(String::as_str));
        cmds.push(root(&purge));
    }
    let series = run_series(&cmds, log, Some(&counted), None).await;
    let archives = in_pool(|| tfs::dir_bytes(Path::new("/var/cache/apt/archives"))).await;
    // clean, not autoclean: the .debs are re-downloadable, and autoclean keeps
    // every one still in the archive, which is nearly all of them.
    let clean = run_series(&[root(&["apt-get", "clean"])], log, None, None).await;
    let first = if series.failures > 0 { &series } else { &clean };
    let mut notes = Vec::new();
    if first.failures > 0 {
        notes.push(fail_note(first));
    }
    if !residual.is_empty() {
        notes.push(format!("{} residual configs", residual.len()));
    }
    if Path::new("/run/reboot-required").exists() {
        notes.push("reboot required".into());
    }
    TaskResult {
        pkgs: pkgs.into_inner(),
        freed: if clean.failures == 0 { freed.into_inner() + archives } else { 0 },
        failed: series.failures > 0 || clean.failures > 0,
        note: notes.join(" · "),
        failed_cmd: first.cmd.clone(),
        failed_tail: first.tail.clone(),
        ..Default::default()
    }
}

/// fwupdmgr exits 2 for "nothing to do", which is the usual, healthy outcome.
const FWUPD_NOTHING: i32 = 2;

async fn firmware(log: Sink<'_>) -> TaskResult {
    let counter = AtomicU64::new(0);
    let mut failures: Vec<(String, Vec<String>)> = Vec::new();
    for cmd in [
        &["fwupdmgr", "refresh", "--force"][..],
        &["fwupdmgr", "update", "-y", "--no-reboot-check", "--offline"][..],
    ] {
        let full = root(cmd);
        log(&format!("$ {}", full.join(" ")));
        let tail = Mutex::new(std::collections::VecDeque::new());
        let keep = |msg: &str| {
            log(msg);
            if RE_FWUPD.is_match(msg) {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            let mut t = tail.lock().unwrap();
            t.push_back(msg.to_string());
            if t.len() > config::FAIL_TAIL_LINES {
                t.pop_front();
            }
        };
        let rc = run_cmd(&full, &keep).await;
        if rc != 0 && rc != FWUPD_NOTHING {
            failures.push((full.join(" "), tail.into_inner().unwrap().into_iter().collect()));
        }
    }
    let n = counter.into_inner();
    if let Some((cmd, tail)) = failures.into_iter().next() {
        return TaskResult {
            pkgs: n,
            failed: true,
            note: format!("failed: {cmd}"),
            failed_cmd: cmd,
            failed_tail: tail,
            ..Default::default()
        };
    }
    TaskResult { pkgs: n, note: if n > 0 { "staged for next boot".into() } else { String::new() }, ..Default::default() }
}

/// Root-owned leftovers: rotated logs (logrotate's .1/.gz generations),
/// systemd coredumps, apport crash files of every user, and snapd's download
/// cache (hardlinks to installed snaps — dropping them frees what nothing
/// else still links to). find prints each size before deleting it, so the
/// task can bill exactly what went.
const ROOT_SWEEPS: &[&[&str]] = &[
    &[
        "/var/log", "-type", "f", "(", "-name", "*.gz", "-o", "-name", "*.xz", "-o", "-name", "*.old", "-o", "-regex",
        r".*\.[0-9]+", ")",
    ],
    &["/var/lib/systemd/coredump", "-type", "f"],
    &["/var/crash", "-type", "f"],
    &["/var/lib/snapd/cache", "-type", "f", "-links", "1"],
];

async fn root_sweep(log: Sink<'_>) -> TaskResult {
    let freed = AtomicU64::new(0);
    let files = AtomicU64::new(0);
    let tally = |msg: &str| {
        if !msg.is_empty() && msg.bytes().all(|b| b.is_ascii_digit()) {
            freed.fetch_add(msg.parse().unwrap_or(0), Ordering::Relaxed);
            files.fetch_add(1, Ordering::Relaxed);
        } else {
            log(msg);
        }
    };
    let cmds: Vec<Vec<String>> = ROOT_SWEEPS
        .iter()
        .filter(|a| Path::new(a[0]).is_dir())
        .map(|a| root(&[&["find"][..], a, &["-printf", "%s\\n", "-delete"]].concat()))
        .collect();
    let series = run_series(&cmds, log, Some(&tally), None).await;
    let t = tfs::Tally { freed: freed.into_inner(), files: files.into_inner() };
    tfs::log_freed(t, log);
    TaskResult { freed: t.freed, files: t.files, ..TaskResult::from_series(&series) }
}

/// Refresh snaps, then drop the disabled revisions snapd keeps as rollback
/// copies — two per snap by default, often gigabytes in total.
async fn snap(log: Sink<'_>) -> TaskResult {
    let counter = AtomicU64::new(0);
    let counted = |msg: &str| {
        log(msg);
        if RE_SNAP.is_match(msg) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    };
    let series = run_series(&[root(&["snap", "refresh"])], log, Some(&counted), None).await;
    // Listing is read-only, so it runs even in a dry run: the log should say
    // what would go.
    let out = in_pool(|| util::capture(&["snap", "list", "--all"], 60).unwrap_or_default()).await;
    let old: Vec<(String, String)> =
        out.lines().filter_map(|l| RE_SNAP_DISABLED.captures(l)).map(|m| (m[1].to_string(), m[2].to_string())).collect();
    let freed: u64 = old
        .iter()
        .filter_map(|(name, rev)| fs::metadata(format!("/var/lib/snapd/snaps/{name}_{rev}.snap")).ok())
        .map(|m| m.len())
        .sum();
    let removals: Vec<Vec<String>> =
        old.iter().map(|(name, rev)| root(&["snap", "remove", name, &format!("--revision={rev}")])).collect();
    let removed = run_series(&removals, log, None, None).await;
    let failures = series.failures + removed.failures;
    let first = if series.failures > 0 { &series } else { &removed };
    let note = if failures > 0 {
        fail_note(first)
    } else if !old.is_empty() {
        format!("{} old revisions", old.len())
    } else {
        String::new()
    };
    TaskResult {
        pkgs: counter.into_inner(),
        freed: if removed.failures == 0 { freed } else { 0 },
        failed: failures > 0,
        note,
        failed_cmd: first.cmd.clone(),
        failed_tail: first.tail.clone(),
        ..Default::default()
    }
}

async fn journal(log: Sink<'_>) -> TaskResult {
    let freed = AtomicU64::new(0);
    let tee = |msg: &str| {
        log(msg);
        if let Some(m) = RE_JOURNAL.captures(msg) {
            let mult: u64 = match &m[2] {
                "B" => 1,
                "K" => 1 << 10,
                "M" => 1 << 20,
                "G" => 1 << 30,
                _ => 1 << 40,
            };
            if let Ok(v) = m[1].parse::<f64>() {
                freed.fetch_add((v * mult as f64) as u64, Ordering::Relaxed);
            }
        }
    };
    let series =
        run_series(&[root(&["journalctl", "--vacuum-time=30d", "--vacuum-size=500M"])], log, Some(&tee), None).await;
    TaskResult { freed: freed.into_inner(), ..TaskResult::from_series(&series) }
}

// ── Builders for apps that live natively, as snaps and as flatpaks ───────────

fn snap_root(snap: &str, rel: &str) -> String {
    format!("~/snap/{snap}/current/{rel}")
}

fn flatpak_root(app_id: &str, rel: &str) -> String {
    format!("~/.var/app/{app_id}/{rel}")
}

/// Path task over whichever install roots exist. One app can live natively
/// (~/.config/X), as a snap and as a flatpak — each keeps its own copy of the
/// same cache layout, so the patterns are stamped out per root present.
fn roots_task(id: &str, name: &str, sub: &str, roots: &[String], patterns: impl Fn(&str) -> Vec<String>) -> Option<Task> {
    let present: Vec<&String> = roots.iter().filter(|r| expand(r).is_dir()).collect();
    if present.is_empty() {
        return None;
    }
    Some(path_task(id, name, sub, present.iter().flat_map(|r| patterns(r)).collect()))
}

/// Chromium splits its caches on Linux just as on macOS: the HTTP and code
/// caches go to ~/.cache/<browser>, everything else beside the profile.
fn chromium_task(id: &str, name: &str, config_dir: &str, snap: Option<&str>, flatpak: Option<&str>) -> Option<Task> {
    let mut pairs = vec![(format!("~/.config/{config_dir}"), format!("~/.cache/{config_dir}"))];
    if let Some(s) = snap {
        pairs.push((format!("~/snap/{s}/common/{s}"), format!("~/snap/{s}/common/.cache/{s}")));
    }
    if let Some(fp) = flatpak {
        pairs.push((flatpak_root(fp, &format!("config/{config_dir}")), flatpak_root(fp, &format!("cache/{config_dir}"))));
    }
    let paths: Vec<String> = pairs
        .iter()
        .filter(|(support, _)| expand(support).is_dir())
        .flat_map(|(support, cache)| chromium(support, cache))
        .collect();
    (!paths.is_empty()).then(|| path_task(id, name, BROWSERS, paths))
}

/// Gecko keeps its disk cache per profile, outside the profile itself.
fn gecko(cache: &str) -> Vec<String> {
    vec![format!("{cache}/*/cache2/*"), format!("{cache}/*/startupCache/*")]
}

fn electron_task(
    id: &str,
    name: &str,
    sub: &str,
    config_dir: &str,
    snap: Option<&str>,
    flatpak: Option<&str>,
    extra: &[&str],
) -> Option<Task> {
    let mut roots = vec![format!("~/.config/{config_dir}")];
    if let Some(s) = snap {
        roots.push(snap_root(s, &format!(".config/{config_dir}")));
    }
    if let Some(fp) = flatpak {
        roots.push(flatpak_root(fp, &format!("config/{config_dir}")));
    }
    let extra: Vec<String> = strings(extra);
    roots_task(id, name, sub, &roots, |r| {
        let mut v = electron(r);
        v.extend(extra.iter().map(|e| format!("{r}/{e}")));
        v
    })
}

/// A distro-packaged npm or ruby installs globals under /usr, where an
/// unprivileged update can only fail — only drive the ones living in $HOME.
fn user_owned(cmd: &str) -> bool {
    util::which(cmd)
        .and_then(|p| fs::canonicalize(p).ok())
        .is_some_and(|p| p.starts_with(config::home()))
}

fn m_cargo(line: &str, c: &mut u64) {
    if let Some(n) = RE_CARGO_UPD.captures(line).and_then(|m| m[1].parse().ok()) {
        *c = n;
    }
}

/// One row per ref in flatpak's plan table: "1. [✓] org.x.App  stable  u  flathub".
fn m_flatpak(line: &str, c: &mut u64) {
    if RE_FLATPAK.is_match(line) {
        *c += 1;
    }
}

pub async fn after_run(_records: &[Record], _report: Option<&Path>, _totals: &Totals) -> Vec<String> {
    vec![]
}

fn p(paths: &[&str]) -> Vec<String> {
    strings(paths)
}

pub fn all_tasks() -> Vec<Task> {
    let up = Upgrade::default;
    let uid = config::uid();
    let mut python_cmds = Vec::new();
    if has("pipupgrade") {
        python_cmds.push(argv(&["pipupgrade", "-y", "-u"]));
    }
    if has("pipx") {
        python_cmds.push(argv(&["pipx", "upgrade-all"]));
    }
    if has("uv") {
        python_cmds.push(argv(&["uv", "tool", "upgrade", "--all"]));
    }
    let gh_ext = fs::read_dir(config::home().join(".local/share/gh/extensions"))
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(false);
    collect([
        // ── Upgrades ─────────────────────────────────────────────────────────
        has("apt-get").then(|| {
            root_task("apt", "APT packages", "Upgrades", |log: Log| async move { apt(&*log).await })
                .timeout(SLOW_TIMEOUT)
                .locks(&["apt"])
        }),
        has("snap").then(|| {
            root_task("snap", "Snaps", "Upgrades", |log: Log| async move { snap(&*log).await })
                .timeout(SLOW_TIMEOUT)
                .locks(&["snap"])
        }),
        upgrade(
            "flatpak",
            "Flatpak",
            vec![argv(&["flatpak", "update", "-y", "--noninteractive"])],
            Upgrade { matcher: Some(m_flatpak), locks: vec!["flatpak"], timeout: SLOW_TIMEOUT, ..up() },
        ),
        has("fwupdmgr").then(|| {
            root_task("firmware", "Firmware (fwupd)", "Upgrades", |log: Log| async move { firmware(&*log).await })
                .timeout(SLOW_TIMEOUT)
        }),
        brew_task(),
        upgrade(
            "cargo_bins",
            "Cargo binaries",
            vec![argv(&["cargo", "install-update", "-a"])],
            Upgrade { matcher: Some(m_cargo), require: strings(&["cargo-install-update"]), locks: vec!["rust"], ..up() },
        ),
        upgrade(
            "gh_ext",
            "gh extensions",
            vec![argv(&["gh", "extension", "upgrade", "--all"])],
            Upgrade { when: has("gh") && gh_ext, ..up() },
        ),
        omz_task(),
        upgrade(
            "python",
            "Python tools",
            python_cmds,
            Upgrade {
                matcher: Some(m_python),
                require: strings(&["pipx", "uv", "pipupgrade"]),
                locks: vec!["python"],
                ..up()
            },
        ),
        upgrade(
            "node",
            "Node globals",
            vec![argv(&["npm", "-g", "update"])],
            Upgrade { matcher: Some(m_npm), locks: vec!["npm"], when: user_owned("npm"), ..up() },
        ),
        upgrade("rust", "Rust", vec![argv(&["rustup", "update"])], Upgrade { matcher: Some(m_rustup), locks: vec!["rust"], ..up() }),
        upgrade(
            "ruby",
            "Ruby gems",
            vec![argv(&["gem", "update", "--system"]), argv(&["gem", "update"])],
            Upgrade { matcher: Some(m_gem), locks: vec!["gem"], when: user_owned("gem"), ..up() },
        ),
        // ── System ───────────────────────────────────────────────────────────
        Some(
            Task::new("dotcache", "User Caches (~/.cache)", SYS, |log: Log| async move {
                tfs::clean_paths(dot_cache_paths(), &*log, 0.0).await
            })
            .locks(&["dot-cache"]),
        ),
        Some(path_task("thumbs", "Thumbnails", SYS, p(&["~/.cache/thumbnails/*", "~/.thumbnails/*"]))),
        Some(path_task(
            "crash",
            "Crash Reports",
            SYS,
            vec![format!("/var/crash/*.{uid}.crash"), format!("/var/crash/*.{uid}.upload*")],
        )),
        // min_age: don't yank temp files out from under processes running now.
        Some(aged_path_task("tmp", "Temp Dirs", SYS, p(&["/tmp/*", "/var/tmp/*"]), DAY)),
        Some(path_task("xsession", "X Session Logs", SYS, p(&["~/.xsession-errors.old", "~/.local/share/xorg/*.old"]))),
        Some(path_task("incomplete", "Incomplete Downloads", SYS, p(&["~/Downloads/*.crdownload", "~/Downloads/*.part"]))),
        Some(path_task("shellres", "Shell History Residue", SYS, p(&["~/.zsh_history.bak*", "~/.zcompdump*"]))),
        Some(
            Task::new("trash", "Trash", SYS, |log: Log| async move { tfs::clean_paths(trash_patterns(), &*log, 0.0).await })
                .locks(&["dot-share"]),
        ),
        Some(Task::new("sandbox", "Snap & Flatpak Caches", SYS, |log: Log| async move {
            tfs::clean_paths(sandbox_paths(), &*log, 0.0).await
        })),
        Some(home_sweep_task()),
        has("journalctl").then(|| {
            root_task("journal", "systemd Journal (30d)", SYS, |log: Log| async move { journal(&*log).await })
                .timeout(CMD_TIMEOUT)
        }),
        has("find").then(|| {
            root_task("rootsweep", "Old Logs, Cores & Crashes", SYS, |log: Log| async move { root_sweep(&*log).await })
                .timeout(CMD_TIMEOUT)
        }),
        has("flatpak").then(|| {
            cmds_task(
                "flatpak_cl",
                "Flatpak Unused",
                SYS,
                vec![argv(&["flatpak", "uninstall", "--unused", "-y", "--noninteractive"])],
            )
            .timeout(CMD_TIMEOUT)
            .locks(&["flatpak"])
        }),
        brew_cleanup_task(),
        has("docker").then(|| {
            Task::new("docker", "Docker Prune", SYS, |log: Log| async move { container_prune("docker", &*log).await })
                .timeout(CMD_TIMEOUT)
        }),
        has("podman").then(|| {
            cmds_task("podman", "Podman Prune", SYS, vec![argv(&["podman", "system", "prune", "-f"])]).timeout(CMD_TIMEOUT)
        }),
        has("resolvectl").then(|| cmds_task("dns", "DNS Cache", SYS, vec![argv(&["resolvectl", "flush-caches"])])),
        // ── Browsers ─────────────────────────────────────────────────────────
        chromium_task("chrome", "Chrome", "google-chrome", None, Some("com.google.Chrome")),
        chromium_task("canary", "Chrome Beta", "google-chrome-beta", None, None),
        chromium_task("chromium", "Chromium", "chromium", Some("chromium"), Some("org.chromium.Chromium")),
        chromium_task("brave", "Brave", "BraveSoftware/Brave-Browser", Some("brave"), Some("com.brave.Browser")),
        chromium_task("edge", "Edge", "microsoft-edge", None, Some("com.microsoft.Edge")),
        chromium_task("vivaldi", "Vivaldi", "vivaldi", None, Some("com.vivaldi.Vivaldi")),
        chromium_task("opera", "Opera", "opera", Some("opera"), None),
        roots_task(
            "firefox",
            "Firefox",
            BROWSERS,
            &p(&[
                "~/.cache/mozilla/firefox",
                "~/snap/firefox/common/.cache/mozilla/firefox",
                "~/.var/app/org.mozilla.firefox/cache/mozilla/firefox",
            ]),
            gecko,
        ),
        roots_task("zen", "Zen", BROWSERS, &p(&["~/.cache/zen", "~/.var/app/app.zen_browser.zen/cache/zen"]), gecko),
        roots_task(
            "librewolf",
            "LibreWolf",
            BROWSERS,
            &p(&["~/.cache/librewolf", "~/.var/app/io.gitlab.librewolf-community/cache/librewolf"]),
            gecko,
        ),
        dir_task(
            "tor",
            "Tor Browser",
            BROWSERS,
            &["~/.local/share/torbrowser/tbb/*/tor-browser/Browser/TorBrowser/Data/Browser/Caches/*"],
            &["~/.local/share/torbrowser"],
        ),
        // ── Dev — JS/Node ────────────────────────────────────────────────────
        npm_task(),
        cmd_task("yarn", "Yarn", JS, &["~/.cache/yarn/*"], &["yarn"]),
        pnpm_task(),
        cmd_task("bun", "Bun", JS, &["~/.bun/install/cache/*"], &["bun"]),
        dir_task("nodegyp", "node-gyp", JS, &["~/.cache/node-gyp/*", "~/.node-gyp/*"], &["~/.cache/node-gyp", "~/.node-gyp"]),
        dir_task("turbo", "Turbo", JS, &["~/.turbo/*"], &["~/.turbo"]),
        dir_task("electron", "Electron", JS, &["~/.cache/electron/*", "~/.electron/*"], &["~/.cache/electron", "~/.electron"]),
        cmd_task("npx", "npx cache", JS, &["~/.npm/_npx/*"], &["npm"]),
        dir_task("nvmcache", "nvm cache", JS, &["~/.nvm/.cache/*"], &["~/.nvm/.cache"]),
        // ── Dev — JVM ────────────────────────────────────────────────────────
        cmd_task("gradle", "Gradle", JVM, &["~/.gradle/caches/*", "~/.gradle/daemon/*"], &["gradle"]),
        // ~/.m2/repository is the local repository, not a cache. These are
        // the stale resolution markers and partial downloads, pure junk.
        cmd_task(
            "maven",
            "Maven metadata",
            JVM,
            &[
                "~/.m2/repository/**/*.lastUpdated",
                "~/.m2/repository/**/_remote.repositories",
                "~/.m2/repository/**/resolver-status.properties",
                "~/.m2/repository/**/*.part",
                "~/.m2/repository/**/*.lock",
            ],
            &["mvn"],
        ),
        // ── Dev — Python ─────────────────────────────────────────────────────
        pip_task(),
        cmd_task("pyenv", "pyenv", PY, &["~/.pyenv/cache/*"], &["pyenv"]),
        cmd_task("conda", "Conda", PY, &["~/.conda/pkgs/*"], &["conda", "mamba"]),
        uv_cache_task(),
        dir_task("precommit", "pre-commit", PY, &["~/.cache/pre-commit/*"], &["~/.cache/pre-commit"]),
        dir_task(
            "jupyter",
            "Jupyter runtime",
            PY,
            &["~/.local/share/jupyter/runtime/*"],
            &["~/.local/share/jupyter/runtime"],
        ),
        // ── Dev — Go ─────────────────────────────────────────────────────────
        go_build_task(),
        cmd_task("gomod", "Go module cache", GO, &["~/go/pkg/mod/cache/*"], &["go"]),
        // ── Dev — Rust ───────────────────────────────────────────────────────
        cmd_task("cargo", "Cargo registry", RUST, &["~/.cargo/registry/cache/*"], &["cargo"]),
        cmd_task("rustup", "Rustup downloads", RUST, &["~/.rustup/downloads/*", "~/.rustup/tmp/*"], &["rustup"]),
        cmd_task("cargosrc", "Cargo sources", RUST, &["~/.cargo/registry/src/*"], &["cargo"]),
        // ── Dev — Ruby/PHP ───────────────────────────────────────────────────
        // ~/.gem/ruby/<ver>/gems holds *installed* gems — only the downloaded
        // .gem archives and the remote spec cache are safe to drop.
        cmd_task(
            "gem",
            "Gem cache",
            RUBY,
            &["~/.gem/ruby/*/cache/*", "~/.gem/specs/*", "~/.local/share/gem/specs/*", "~/.local/share/gem/ruby/*/cache/*"],
            &["gem"],
        ),
        cmd_task("bundler", "Bundler", RUBY, &["~/.bundle/cache/*"], &["bundle"]),
        // ── Dev — Other ──────────────────────────────────────────────────────
        nuget_task(),
        dir_task("torch", "PyTorch", OTHER, &["~/.cache/torch/*"], &["~/.cache/torch"]),
        dir_task("hf", "Hugging Face", OTHER, &["~/.cache/huggingface/*"], &["~/.cache/huggingface"]),
        cmd_task("kubectl", "kubectl", OTHER, &["~/.kube/cache/*"], &["kubectl"]),
        cmd_task("aws", "AWS CLI", OTHER, &["~/.aws/cli/cache/*"], &["aws"]),
        cmd_task("terraform", "Terraform", OTHER, &["~/.terraform.d/plugin-cache/*"], &["terraform", "tofu"]),
        cmd_task("ccache", "ccache", OTHER, &["~/.ccache/*"], &["ccache"]),
        dir_task("gcloud", "gcloud logs", OTHER, &["~/.config/gcloud/logs/*"], &["~/.config/gcloud/logs"]),
        dir_task("ansible", "Ansible tmp", OTHER, &["~/.ansible/tmp/*"], &["~/.ansible/tmp"]),
        dir_task("ollamalog", "Ollama logs", OTHER, &["~/.ollama/logs/*"], &["~/.ollama/logs"]),
        dir_task("lxd", "LXD images", OTHER, &["~/snap/lxd/common/config/cache/*"], &["~/snap/lxd/common/config/cache"]),
        // ── IDEs & Editors ───────────────────────────────────────────────────
        dir_task("jetbrains", "JetBrains logs", IDE, &["~/.cache/JetBrains/*/log/*"], &["~/.cache/JetBrains"]),
        electron_task("vscode", "VS Code", IDE, "Code", Some("code"), Some("com.visualstudio.code"), &["CachedData/*", "logs/*"]),
        electron_task("cursor", "Cursor", IDE, "Cursor", None, None, &["CachedData/*", "logs/*"]),
        electron_task("windsurf", "Windsurf", IDE, "Windsurf", None, None, &["CachedData/*", "logs/*"]),
        dir_task("zedlogs", "Zed logs", IDE, &["~/.local/share/zed/logs/*"], &["~/.local/share/zed/logs"]),
        dir_task("androidsdk", "Android SDK", IDE, &["~/.android/cache/*", "~/.android/build-cache/*"], &["~/.android"]),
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
        electron_task("slack", "Slack", APPS, "Slack", Some("slack"), Some("com.slack.Slack"), &[]),
        electron_task("discord", "Discord", APPS, "discord", Some("discord"), Some("com.discordapp.Discord"), &[]),
        electron_task("signal", "Signal", APPS, "Signal", Some("signal-desktop"), Some("org.signal.Signal"), &[]),
        electron_task("obsidian", "Obsidian", APPS, "obsidian", Some("obsidian"), Some("md.obsidian.Obsidian"), &[]),
        electron_task("postman", "Postman", APPS, "Postman", Some("postman"), None, &[]),
        electron_task("insomnia", "Insomnia", APPS, "Insomnia", Some("insomnia"), None, &[]),
        electron_task("claudeapp", "Claude", APPS, "Claude", None, None, &[]),
        electron_task("ghdesktop", "GitHub Desktop", APPS, "GitHub Desktop", None, None, &[]),
        electron_task("teams", "Teams", APPS, "teams-for-linux", Some("teams-for-linux"), None, &[]),
        // Media caches: both apps re-download whatever they need on demand.
        roots_task(
            "telegram",
            "Telegram",
            APPS,
            &[
                "~/.local/share/TelegramDesktop".into(),
                snap_root("telegram-desktop", ".local/share/TelegramDesktop"),
                flatpak_root("org.telegram.desktop", "data/TelegramDesktop"),
            ],
            |r| vec![format!("{r}/tdata/user_data*/cache/*"), format!("{r}/tdata/user_data*/media_cache/*")],
        ),
        roots_task(
            "spotify",
            "Spotify",
            APPS,
            &["~/.cache/spotify".into(), snap_root("spotify", ".cache/spotify"), flatpak_root("com.spotify.Client", "cache/spotify")],
            |r| vec![format!("{r}/Data/*"), format!("{r}/Storage/*")],
        ),
        roots_task(
            "steam",
            "Steam",
            APPS,
            &["~/.local/share/Steam".into(), flatpak_root("com.valvesoftware.Steam", ".local/share/Steam")],
            |r| vec![format!("{r}/appcache/httpcache/*"), format!("{r}/depotcache/*"), format!("{r}/logs/*")],
        ),
        dir_task("dropbox", "Dropbox", APPS, &["~/Dropbox/.dropbox.cache/*"], &["~/Dropbox/.dropbox.cache"]),
        roots_task(
            "libreoffice",
            "LibreOffice",
            APPS,
            &[
                "~/.config/libreoffice".into(),
                snap_root("libreoffice", ".config/libreoffice"),
                flatpak_root("org.libreoffice.LibreOffice", "config/libreoffice"),
            ],
            |r| vec![format!("{r}/4/cache/*")],
        ),
    ])
}

// ── systemd user timer ───────────────────────────────────────────────────────
const AGENT_UNIT: &str = "tidy";

/// Write a weekly systemd user timer. Deliberately does not enable it — that
/// is the user's call, and the command to do it is printed.
pub fn install_agent() -> std::io::Result<()> {
    let unit_dir = config::home().join(".config/systemd/user");
    fs::create_dir_all(&unit_dir)?;
    let logdir = config::report_dir();
    fs::create_dir_all(&logdir)?;
    let exe = std::env::current_exe()?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe).to_string_lossy().into_owned();
    let exe = if exe.contains(' ') { format!("\"{exe}\"") } else { exe };
    let service = unit_dir.join(format!("{AGENT_UNIT}.service"));
    let timer = unit_dir.join(format!("{AGENT_UNIT}.timer"));
    let logdir = logdir.display();
    fs::write(
        &service,
        format!(
            "[Unit]\nDescription=tidy — weekly upgrade + cleanup\n\n[Service]\nType=oneshot\nExecStart={exe} --headless\n\
             Nice=5\nIOSchedulingClass=idle\nStandardOutput=append:{logdir}/agent.out.log\n\
             StandardError=append:{logdir}/agent.err.log\n"
        ),
    )?;
    fs::write(
        &timer,
        "[Unit]\nDescription=Run tidy every Sunday at 11:00\n\n[Timer]\nOnCalendar=Sun 11:00\nPersistent=true\n\n\
         [Install]\nWantedBy=timers.target\n",
    )?;
    println!("wrote {}\nwrote {}", service.display(), timer.display());
    println!("\nIt is not enabled yet. To enable the Sunday 11:00 run:");
    println!("  systemctl --user daemon-reload && systemctl --user enable --now {AGENT_UNIT}.timer");
    println!("To disable it again:");
    println!("  systemctl --user disable --now {AGENT_UNIT}.timer");
    println!("Root-only tasks (apt, snap, journal) skip under the timer unless sudo needs no password.");
    Ok(())
}

/// Settle sudo once, before any task starts. Children run with stdin on
/// /dev/null and can never prompt, so the one chance to type a password is
/// here, in the foreground.
pub fn authenticate() -> bool {
    if config::euid() == 0 {
        return true;
    }
    if !has("sudo") {
        return false;
    }
    if util::status_ok(&["sudo", "-n", "true"], 10) == Some(true) {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    println!("tidy: apt, snap and the journal need root — sudo asks once, or Ctrl-C to skip them.");
    util::sudo_validate()
}
