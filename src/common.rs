//! Task building blocks and the tasks macOS and Linux share.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use rayon::prelude::*;
use std::time::Duration;

use regex::Regex;

use crate::cmd::{Log, Sink, argv, run_cmd, run_series};
use crate::config::{self, CMD_TIMEOUT, CRUFT_DIRS, WALK_SKIP};
use crate::engine::Task;
use crate::fs::{self, Tally};
use crate::result::TaskResult;
use crate::util::{self, has};

// ── Package-count matchers ───────────────────────────────────────────────────
// Each tool reports upgrades differently; loose heuristics over-counted badly
// (a ' -> ' or a 'v' matches almost any version string).
pub type Matcher = fn(&str, &mut u64);

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

re!(RE_BREW, r"^==> Upgrading (\S+)");
re!(RE_BREW_OUTDATED, r"^\d+\s+outdated");
re!(RE_PIPX, r"(?i)^upgraded package (\S+)");
re!(RE_UV, r"(?i)^updated (\S+) v\S+ -> v");
re!(RE_PIPUPGRADE, r"(?i)^successfully installed ");
re!(RE_RUSTUP, r"^\s*(\S+) updated - ");
re!(RE_NPM, r"(?i)^(?:changed|added|updated) (\d+) packages?");
re!(RE_MAS, r"(?i)^upgrading (\d+) outdated application");
re!(RE_GEM_SUM, r"(?i)^gems updated:\s*(.+)$");
re!(RE_GEM_INST, r"(?i)^successfully installed ");
re!(RE_SWU, r"(?i)^\s*(?:installing|installed):?\s+\S");
re!(RE_PNPM_FILES, r"(?i)(\d[\d,]*)\s+files?\s+removed");

pub fn m_brew(line: &str, c: &mut u64) {
    // "==> Upgrading 3 outdated packages:" is a header, not a package.
    if RE_BREW.is_match(line) && !RE_BREW_OUTDATED.is_match(&line["==> Upgrading ".len()..]) {
        *c += 1;
    }
}

pub fn m_python(line: &str, c: &mut u64) {
    if RE_PIPX.is_match(line) || RE_UV.is_match(line) || RE_PIPUPGRADE.is_match(line) {
        *c += 1;
    }
}

pub fn m_rustup(line: &str, c: &mut u64) {
    if RE_RUSTUP.is_match(line) {
        *c += 1;
    }
}

fn max_group(re: &Regex, line: &str, c: &mut u64) {
    if let Some(n) = re.captures(line).and_then(|m| m[1].parse::<u64>().ok()) {
        *c = (*c).max(n);
    }
}

/// npm prints a total, not one line per package.
pub fn m_npm(line: &str, c: &mut u64) {
    max_group(&RE_NPM, line, c)
}

pub fn m_mas(line: &str, c: &mut u64) {
    max_group(&RE_MAS, line, c)
}

pub fn m_gem(line: &str, c: &mut u64) {
    if let Some(m) = RE_GEM_SUM.captures(line) {
        *c = (*c).max(m[1].split_whitespace().count() as u64); // authoritative summary
    } else if RE_GEM_INST.is_match(line) && *c == 0 {
        *c += 1;
    }
}

pub fn m_swu(line: &str, c: &mut u64) {
    if RE_SWU.is_match(line) {
        *c += 1;
    }
}

pub fn m_omz(line: &str, c: &mut u64) {
    let low = line.to_lowercase();
    if low.contains("hooray") || low.contains("oh my zsh has been updated") {
        *c = 1;
    }
}

// ── Path locks ───────────────────────────────────────────────────────────────
// Tasks writing the same tree or driving the same package manager must not
// run concurrently: parallel `brew upgrade` + `brew cleanup` deadlocks on
// Homebrew's lock, and a blanket cache sweep racing a per-app cache task
// double-counts bytes and sprays ENOENT.
#[cfg(target_os = "macos")]
const PATH_LOCKS: &[(&str, &str)] = &[
    ("~/Library/Caches", "lib-caches"),
    ("~/Library/Logs", "lib-logs"),
    ("~/Library/Application Support", "app-support"),
    ("~/.gradle", "gradle"),
    ("~/.cargo", "rust"),
    ("~/.rustup", "rust"),
    ("~/go", "go"),
    ("~/.gem", "gem"),
    ("~/Library/Containers", "containers"),
    ("~/Library/Group Containers", "group-containers"),
    ("~/.cache", "dot-cache"),
];
#[cfg(not(target_os = "macos"))]
const PATH_LOCKS: &[(&str, &str)] = &[
    ("~/.cache", "dot-cache"),
    ("~/.config", "dot-config"),
    ("~/.local/share", "dot-share"),
    ("~/.gradle", "gradle"),
    ("~/.cargo", "rust"),
    ("~/.rustup", "rust"),
    ("~/go", "go"),
    ("~/.gem", "gem"),
];

pub fn locks_for(paths: &[String]) -> Vec<&'static str> {
    let mut found: Vec<&str> = PATH_LOCKS
        .iter()
        .filter(|(prefix, _)| paths.iter().any(|p| p.starts_with(prefix)))
        .map(|(_, name)| *name)
        .collect();
    found.sort();
    found.dedup();
    found
}

pub fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ── Task builders ────────────────────────────────────────────────────────────
pub fn path_task(id: &str, name: &str, sub: &str, paths: Vec<String>) -> Task {
    aged_path_task(id, name, sub, paths, 0.0)
}

pub fn aged_path_task(id: &str, name: &str, sub: &str, paths: Vec<String>, min_age: f64) -> Task {
    let locks = locks_for(&paths);
    Task::new(id, name, sub, move |log: Log| {
        let paths = paths.clone();
        async move { fs::clean_paths(paths, &*log, min_age).await }
    })
    .locks(&locks)
}

/// Path task included only if any of the given commands exist in PATH.
pub fn cmd_task(id: &str, name: &str, sub: &str, paths: &[&str], cmds: &[&str]) -> Option<Task> {
    util::has_any(cmds).then(|| path_task(id, name, sub, strings(paths)))
}

/// Path task included only if one of the given paths exists.
pub fn dir_task(id: &str, name: &str, sub: &str, paths: &[&str], checks: &[&str]) -> Option<Task> {
    checks
        .iter()
        .any(|c| util::expand(c).exists())
        .then(|| path_task(id, name, sub, strings(paths)))
}

/// A task that runs commands in order and reports the first failure.
pub fn cmds_task(id: &str, name: &str, sub: &str, cmds: Vec<Vec<String>>) -> Task {
    Task::new(id, name, sub, move |log: Log| {
        let cmds = cmds.clone();
        async move { simple_cmds(&cmds, &*log).await }
    })
}

pub async fn simple_cmds(cmds: &[Vec<String>], log: Sink<'_>) -> TaskResult {
    let series = run_series(cmds, log, None, None).await;
    TaskResult::from_series(&series)
}

#[derive(Clone)]
pub struct Upgrade {
    pub matcher: Option<Matcher>,
    pub require: Vec<String>,
    pub locks: Vec<&'static str>,
    pub timeout: Duration,
    pub when: bool,
}

impl Default for Upgrade {
    fn default() -> Self {
        Upgrade { matcher: None, require: Vec::new(), locks: Vec::new(), timeout: CMD_TIMEOUT, when: true }
    }
}

/// An upgrade task, included only if its tool is installed.
pub fn upgrade(id: &str, name: &str, cmds: Vec<Vec<String>>, opts: Upgrade) -> Option<Task> {
    if !opts.when || cmds.is_empty() {
        return None;
    }
    let probes = if opts.require.is_empty() { vec![cmds[0][0].clone()] } else { opts.require.clone() };
    if !probes.iter().any(|p| has(p)) {
        return None;
    }
    let matcher = opts.matcher;
    Some(
        Task::new(id, name, "Upgrades", move |log: Log| {
            let cmds = cmds.clone();
            async move { upgrade_run(&cmds, matcher, &*log).await }
        })
        .timeout(opts.timeout)
        .locks(&opts.locks),
    )
}

async fn upgrade_run(cmds: &[Vec<String>], matcher: Option<Matcher>, log: Sink<'_>) -> TaskResult {
    // Every program the task is about to run must still be there.
    for cmd in cmds {
        if !has(&cmd[0]) {
            log(&format!("{} not found, skipping", cmd[0]));
            return TaskResult::skipped();
        }
    }
    let counter = Mutex::new(0u64);
    let counted = |msg: &str| {
        log(msg);
        if let Some(m) = matcher {
            m(msg, &mut counter.lock().unwrap());
        }
    };
    let series = run_series(cmds, log, Some(&counted), None).await;
    TaskResult { pkgs: counter.into_inner().unwrap(), ..TaskResult::from_series(&series) }
}

// ── Shared tasks ─────────────────────────────────────────────────────────────
pub fn brew_task() -> Option<Task> {
    has("brew").then(|| {
        Task::new("brew", "Homebrew", "Upgrades", |log: Log| async move { brew_upgrade(&*log).await })
            .timeout(config::SLOW_TIMEOUT)
            .locks(&["brew"])
    })
}

async fn brew_upgrade(log: Sink<'_>) -> TaskResult {
    let cmds = [
        argv(&["brew", "update"]),
        argv(&["brew", "upgrade"]),
        // --greedy: without it brew skips every cask that self-updates, which
        // is most of them, and the task reports success having done nothing.
        argv(&["brew", "upgrade", "--cask", "--greedy"]),
        argv(&["brew", "autoremove"]),
        argv(&["brew", "cleanup", "-s"]),
        argv(&["brew", "doctor"]),
        argv(&["brew", "missing"]),
    ];
    let counter = Mutex::new(0u64);
    let counted = |msg: &str| {
        log(msg);
        m_brew(msg, &mut counter.lock().unwrap());
    };
    // brew doctor/missing exit non-zero routinely; don't call that a failure.
    let series = run_series(&cmds[..5], log, Some(&counted), Some(&[1, 2])).await;
    run_series(&cmds[5..], log, None, None).await;
    TaskResult { pkgs: counter.into_inner().unwrap(), ..TaskResult::from_series(&series) }
}

pub fn brew_cleanup_task() -> Option<Task> {
    has("brew").then(|| {
        cmds_task(
            "brew_cl",
            "Homebrew Cleanup",
            "System",
            vec![argv(&["brew", "cleanup", "--prune=all"]), argv(&["brew", "autoremove"])],
        )
        .timeout(CMD_TIMEOUT)
        .locks(&["brew"])
    })
}

/// Parse docker/podman's "Total reclaimed space: 1.2GB" line.
pub fn reclaimed(msg: &str) -> Option<u64> {
    if !msg.to_lowercase().contains("total reclaimed space:") {
        return None;
    }
    let raw = msg.split_once(':')?.1.trim().to_lowercase();
    for (suffix, mult) in [("gb", 1u64 << 30), ("mb", 1 << 20), ("kb", 1 << 10), ("b", 1)] {
        if let Some(num) = raw.strip_suffix(suffix) {
            return num.trim().parse::<f64>().ok().map(|f| (f * mult as f64) as u64);
        }
    }
    None
}

/// `<tool> system prune -f`, crediting what it reports. `info` doubles as the
/// liveness probe: with no daemon up, prune would just fail.
pub async fn container_prune(tool: &str, log: Sink<'_>) -> TaskResult {
    if run_cmd(&argv(&[tool, "info"]), &crate::cmd::quiet).await != 0 {
        log(&format!("{tool} is not running, skipping"));
        return TaskResult::skipped();
    }
    let freed = AtomicU64::new(0);
    let tee = |msg: &str| {
        log(msg);
        if let Some(n) = reclaimed(msg) {
            freed.store(n, Ordering::Relaxed);
        }
    };
    run_cmd(&argv(&[tool, "system", "prune", "-f"]), &tee).await;
    TaskResult::cleaned(freed.into_inner(), 0)
}

pub fn pip_task() -> Option<Task> {
    util::has_any(&["pip", "pip3"]).then(|| {
        Task::new("pip", "pip", "Dev — Python", |log: Log| async move {
            let files = AtomicU64::new(0);
            let tee = |msg: &str| {
                log(msg);
                let low = msg.to_lowercase();
                if (low.contains("files removed:") || low.contains("file removed:"))
                    && let Some(n) = msg.split_once(':').and_then(|(_, n)| n.trim().parse().ok())
                {
                    files.store(n, Ordering::Relaxed);
                }
            };
            let pip = if has("pip") { "pip" } else { "pip3" };
            run_cmd(&argv(&[pip, "cache", "purge"]), &tee).await;
            TaskResult::cleaned(0, files.into_inner())
        })
        .timeout(CMD_TIMEOUT)
        .locks(&["python"])
    })
}

/// Never delete the pnpm store directly: every node_modules on the machine
/// hardlinks into it, so a wipe silently guts installed projects. `store
/// prune` drops only the packages nothing references any more.
pub fn pnpm_task() -> Option<Task> {
    has("pnpm").then(|| {
        Task::new("pnpm", "pnpm store", "Dev — JS/Node", |log: Log| async move {
            let files = AtomicU64::new(0);
            let tee = |msg: &str| {
                log(msg);
                if let Some(n) = RE_PNPM_FILES.captures(msg).and_then(|m| m[1].replace(',', "").parse::<u64>().ok()) {
                    files.fetch_max(n, Ordering::Relaxed);
                }
            };
            let rc = run_cmd(&argv(&["pnpm", "store", "prune"]), &tee).await;
            TaskResult {
                files: files.into_inner(),
                failed: rc != 0,
                note: if rc != 0 { "prune failed".into() } else { String::new() },
                ..Default::default()
            }
        })
        .timeout(CMD_TIMEOUT)
    })
}

/// Clear NuGet's *caches*. ~/.nuget/packages is the global packages folder
/// every project resolves against, not a cache — emptying it forces a full
/// restore of every solution on the machine.
pub fn nuget_task() -> Option<Task> {
    util::has_any(&["dotnet", "nuget"]).then(|| {
        let cmds: Vec<Vec<String>> = if has("dotnet") {
            ["http-cache", "temp", "plugins-cache"]
                .iter()
                .map(|k| argv(&["dotnet", "nuget", "locals", k, "--clear"]))
                .collect()
        } else {
            ["http-cache", "temp"].iter().map(|k| argv(&["nuget", "locals", k, "-clear"])).collect()
        };
        cmds_task("nuget", "NuGet caches", "Dev — Other", cmds).timeout(CMD_TIMEOUT)
    })
}

pub fn npm_task() -> Option<Task> {
    has("npm").then(|| {
        cmds_task("npm", "npm", "Dev — JS/Node", vec![argv(&["npm", "cache", "clean", "--force"])])
            .timeout(CMD_TIMEOUT)
            .locks(&["npm"])
    })
}

/// `prune` drops only what nothing links to; `clean` would force every
/// project to re-download its whole dependency set.
pub fn uv_cache_task() -> Option<Task> {
    has("uv").then(|| {
        cmds_task("uvcache", "uv cache", "Dev — Python", vec![argv(&["uv", "cache", "prune"])])
            .timeout(CMD_TIMEOUT)
            .locks(&["python"])
    })
}

pub fn go_build_task() -> Option<Task> {
    has("go").then(|| {
        cmds_task(
            "gobuild",
            "Go build cache",
            "Dev — Go",
            vec![argv(&["go", "clean", "-cache"]), argv(&["go", "clean", "-testcache"])],
        )
        .timeout(CMD_TIMEOUT)
        .locks(&["go"])
    })
}

/// What one walk of $HOME found. The walk only reads; the tasks that share
/// it act on their own part afterwards.
#[derive(Default)]
pub struct HomeScan {
    /// Regenerable build/test droppings, whole directories.
    pub cruft: Vec<PathBuf>,
    pub ds_store: Vec<PathBuf>,
    /// Projects holding a node_modules, with the newest mtime among it and
    /// the project's manifest and lockfiles.
    pub node_modules: Vec<(PathBuf, f64)>,
}

/// One parallel walk of $HOME, shared by every task that needs one: the
/// cruft sweep and the stale node_modules report used to walk the same tree
/// twice, at the same time.
pub async fn home_scan() -> Arc<HomeScan> {
    static SCAN: tokio::sync::OnceCell<Arc<HomeScan>> = tokio::sync::OnceCell::const_new();
    SCAN.get_or_init(|| async { Arc::new(fs::in_scan_pool(scan_home).await) }).await.clone()
}

fn scan_home() -> HomeScan {
    let out = Mutex::new(HomeScan::default());
    scan_home_dir(config::home(), true, &out);
    out.into_inner().unwrap()
}

/// `projects`: whether this directory can hold a project. Hidden dirs hold
/// tools, not projects — editor extensions ship their own node_modules, and
/// those are the editor's business — but still get swept.
fn scan_home_dir(dir: &Path, projects: bool, out: &Mutex<HomeScan>) {
    let Ok(entries) = crate::scan::read_dir(dir, false) else { return };
    let mut subdirs = Vec::new();
    let mut found = HomeScan::default();
    for e in &entries {
        let name = e.name.to_string_lossy();
        if !e.is_dir() {
            if name == ".DS_Store" {
                found.ds_store.push(dir.join(&e.name));
            }
            continue;
        }
        if name == "node_modules" && projects {
            let newest = std::iter::once(dir.join("node_modules"))
                .chain(NODE_STAMPS.iter().map(|f| dir.join(f)))
                .filter_map(|p| std::fs::symlink_metadata(p).ok())
                .map(|m| util::mtime(&m))
                .fold(0.0f64, f64::max);
            found.node_modules.push((dir.to_path_buf(), newest));
        }
        // Prune caches/VCS/bundles — walking node_modules and Library would
        // dominate the runtime — and the cruft dirs themselves, which go
        // wholesale. Venvs stay skipped: their __pycache__ belongs to the
        // venv, not to us.
        if CRUFT_DIRS.contains(&name.as_ref()) {
            found.cruft.push(dir.join(&e.name));
        } else if !WALK_SKIP.contains(&name.as_ref()) && !(cfg!(target_os = "macos") && config::is_bundle(&name)) {
            subdirs.push((dir.join(&e.name), projects && !name.starts_with('.')));
        }
    }
    if !(found.cruft.is_empty() && found.ds_store.is_empty() && found.node_modules.is_empty()) {
        let mut o = out.lock().unwrap();
        o.cruft.append(&mut found.cruft);
        o.ds_store.append(&mut found.ds_store);
        o.node_modules.append(&mut found.node_modules);
    }
    subdirs.par_iter().for_each(|(d, p)| scan_home_dir(d, *p, out));
}

const NODE_STAMPS: &[&str] = &["package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb"];

/// .DS_Store droppings and regenerable build cruft, from the shared walk.
pub fn home_sweep_task() -> Task {
    Task::new("homesweep", ".DS_Store & Cruft", "System", |log: Log| async move {
        let scan = home_scan().await;
        let t = fs::in_pool(move || {
            let dirs = scan.cruft.par_iter().map(|d| fs::purge_tree(d));
            let files = scan.ds_store.par_iter().map(|f| fs::remove_entry(f));
            dirs.chain(files).reduce(Tally::default, |a, b| a + b)
        })
        .await;
        if t.files > 0 {
            fs::log_freed(t, &*log);
        }
        TaskResult::cleaned(t.freed, t.files)
    })
}

/// Cache dirs of a Chromium-family browser, across every profile.
///
/// Chromium splits its caches: the HTTP and code caches go to the OS cache
/// root, everything else stays beside the profile. The `*` matches Default /
/// "Profile 1" / "System Profile" alike.
pub fn chromium(support: &str, cache: &str) -> Vec<String> {
    vec![
        format!("{cache}/*/Cache/*"),
        format!("{cache}/*/Code Cache/*"),
        format!("{cache}/ShaderCache/*"),
        format!("{support}/*/GPUCache/*"),
        format!("{support}/*/DawnGraphiteCache/*"),
        format!("{support}/*/DawnWebGPUCache/*"),
        format!("{support}/*/Service Worker/CacheStorage/*"),
        format!("{support}/*/Service Worker/ScriptCache/*"),
        format!("{support}/GPUPersistentCache/*"),
        format!("{support}/GraphiteDawnCache/*"),
        format!("{support}/GrShaderCache/*"),
        format!("{support}/ShaderCache/*"),
        format!("{support}/component_crx_cache/*"),
        format!("{support}/extensions_crx_cache/*"),
    ]
}

/// Cache dirs every Electron app inherits from Chromium.
pub fn electron(base: &str) -> Vec<String> {
    vec![
        format!("{base}/Cache/*"),
        format!("{base}/Code Cache/*"),
        format!("{base}/GPUCache/*"),
        format!("{base}/DawnGraphiteCache/*"),
        format!("{base}/DawnWebGPUCache/*"),
        format!("{base}/Service Worker/CacheStorage/*"),
    ]
}

/// oh-my-zsh ships `omz` as a *shell function*, so a PATH lookup never finds
/// it. Drive the upgrade script directly.
pub fn omz_task() -> Option<Task> {
    let omz = config::home().join(".oh-my-zsh/tools/upgrade.sh");
    upgrade(
        "omz",
        "Oh My Zsh",
        vec![argv(&["zsh", "-f", &omz.to_string_lossy(), "-v", "minimal"])],
        Upgrade { matcher: Some(m_omz), require: strings(&["zsh"]), when: omz.is_file(), ..Default::default() },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brew_counts_packages_not_headers() {
        let mut c = 0;
        m_brew("==> Upgrading 3 outdated packages:", &mut c);
        assert_eq!(c, 0);
        m_brew("==> Upgrading ripgrep", &mut c);
        m_brew("==> Upgrading fd 9.0 -> 10.0", &mut c);
        assert_eq!(c, 2);
    }

    #[test]
    fn npm_and_gem() {
        let mut c = 0;
        m_npm("changed 12 packages in 3s", &mut c);
        m_npm("added 3 packages", &mut c);
        assert_eq!(c, 12);
        let mut g = 0;
        m_gem("Successfully installed foo-1.0", &mut g);
        m_gem("Gems updated: a b c", &mut g);
        assert_eq!(g, 3);
    }

    #[test]
    fn reclaimed_space() {
        assert_eq!(reclaimed("Total reclaimed space: 1.5GB"), Some(1_610_612_736));
        assert_eq!(reclaimed("Total reclaimed space: 0B"), Some(0));
        assert_eq!(reclaimed("Deleted Images:"), None);
    }

    #[test]
    fn locks_by_prefix() {
        assert_eq!(locks_for(&strings(&["~/.cargo/registry/cache/*", "~/.rustup/tmp/*"])), ["rust"]);
    }
}
