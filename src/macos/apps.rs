//! Apps: report, uninstall, orphans.
//!
//! Dragging an app to the Trash leaves its Library data behind, often more
//! than the app itself. These modes find that data by bundle id and move it
//! to the Trash (never unlink: Put Back is the undo), one-shot rather than a
//! parallel task because each one asks before it touches anything.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rayon::prelude::*;
use regex::Regex;

use crate::config;
use crate::fs::{iter_matches, tree_size};
use crate::util::{self, expand, name_of, size, shell_quote};

const UNUSED_DAYS: f64 = 90.0;
/// An id whose app-only data changed this recently is still in use by
/// something, even if that something isn't a bundle we can find.
const ORPHAN_QUIET_DAYS: f64 = 7.0;

/// (directory, may an entry there be named after the app instead of its id)
const LEFTOVER_DIRS: &[(&str, bool)] = &[
    ("~/Library/Application Support", true),
    ("~/Library/Application Support/FileProvider", false),
    (RECENT_DOCS, false),
    ("~/Library/Application Scripts", false),
    ("~/Library/Caches", true),
    ("~/Library/Containers", false),
    ("~/Library/Cookies", false),
    ("~/Library/Group Containers", false),
    ("~/Library/HTTPStorages", false),
    ("~/Library/LaunchAgents", false),
    ("~/Library/Logs", true),
    ("~/Library/Preferences", false),
    ("~/Library/Preferences/ByHost", false),
    ("~/Library/Saved Application State", false),
    ("~/Library/WebKit", false),
    ("/Library/Application Support", true),
    ("/Library/Caches", false),
    ("/Library/LaunchAgents", false),
    ("/Library/LaunchDaemons", false),
    ("/Library/Logs", true),
    ("/Library/Preferences", false),
    ("/Library/PrivilegedHelperTools", false),
];

const RECENT_DOCS: &str = "~/Library/Application Support/com.apple.sharedfilelist/com.apple.LSSharedFileList.ApplicationRecentDocuments";

/// Only an app or its extension ever writes here. Preferences and Caches also
/// collect CLI tools' ids, so an unowned id there proves nothing; an unowned
/// id here is an app that's gone. HTTPStorages and WebKit are out for the
/// same reason: CLI tools with an embedded bundle id write there too.
const ORPHAN_EVIDENCE: &[&str] =
    &["~/Library/Application Scripts", RECENT_DOCS, "~/Library/Containers", "~/Library/Saved Application State"];

/// Editors that keep extensions in a home dot-dir rather than Library, keyed
/// by the app name (lowercase) that owns it. ~/.cursor alone can run to GBs.
const DOT_DIRS: &[(&str, &str)] = &[
    (".cursor", "cursor"),
    (".vscode", "visual studio code"),
    (".vscode-insiders", "visual studio code - insiders"),
    (".windsurf", "windsurf"),
];

const ID_SUFFIXES: &[&str] = &[".plist", ".binarycookies", ".savedstate", ".sfl2", ".sfl3", ".sfl4"];
static RE_TEAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z0-9]{10}\.").unwrap());
static RE_BUNDLE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9-]+(\.[a-z0-9_-]+){2,}$").unwrap());

/// macOS's own data, including ids Apple kept from apps it bought (Workflow
/// became Shortcuts). Never an orphan, never a leftover.
const APPLE_IDS: &[&str] = &["com.apple.", "is.workflow.", "systemgroup."];

/// Vendor folders one level down: Google/Chrome.
const NESTED: &str = "~/Library/Application Support/*";

const NESTED_BUNDLES: &[&str] = &[
    "Contents/*/*.app",
    "Contents/*/*/*.app",
    "Contents/*/*/*/*/*.app",
    "Contents/PlugIns/*.appex",
    "Contents/Library/*/*.appex",
];

fn is_apple(key: &str) -> bool {
    APPLE_IDS.iter().any(|p| key.starts_with(p))
}

#[derive(Clone)]
pub struct App {
    pub path: PathBuf,
    pub bid: String,          // lowercase
    pub names: HashSet<String>, // lowercase bundle stem and CFBundleName
    pub size: u64,
    pub data: u64,
    pub last_used: Option<f64>,
}

fn stem(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn read_app(path: &Path) -> Option<App> {
    let info = plist::Value::from_file(path.join("Contents/Info.plist")).ok()?;
    let dict = info.as_dictionary()?;
    // Not CFBundleExecutable: Claude Code's URL handler runs a binary called
    // `claude`, which would claim the Claude app's Application Support folder.
    let mut names = HashSet::new();
    for n in [Some(stem(path)), dict.get("CFBundleName").and_then(|v| v.as_string()).map(String::from)]
        .into_iter()
        .flatten()
    {
        if n.chars().count() >= 3 {
            names.insert(n.to_lowercase());
        }
    }
    let bid = dict.get("CFBundleIdentifier").and_then(|v| v.as_string()).unwrap_or("").to_lowercase();
    Some(App { path: path.to_path_buf(), bid, names, size: 0, data: 0, last_used: None })
}

/// Removable apps: /Applications and ~/Applications, one folder deep.
pub fn user_apps() -> Vec<App> {
    let mut candidates = Vec::new();
    for base in [PathBuf::from("/Applications"), config::home().join("Applications")] {
        let Ok(rd) = fs::read_dir(&base) else { continue };
        for e in rd.flatten() {
            let entry = e.path();
            if entry.extension().and_then(|x| x.to_str()) == Some("app") {
                candidates.push(entry);
            } else if util::is_real_dir(&entry) {
                candidates.extend(iter_matches(&format!("{}/*.app", entry.display())));
            }
        }
    }
    // Safari and friends are firmlinks into the sealed system volume.
    candidates
        .par_iter()
        .filter(|p| !fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(true))
        .filter_map(|p| read_app(p))
        .filter(|a| !a.bid.is_empty())
        .collect()
}

/// Bundle ids of every app on the machine, not just the removable ones.
///
/// Spotlight finds apps anywhere (~/Downloads, other volumes, helpers); the
/// app folders are walked too in case indexing is off for them.
pub fn installed_ids() -> HashSet<String> {
    let mut paths: BTreeSet<PathBuf> = user_apps().into_iter().map(|a| a.path).collect();
    // Helpers and extensions nested in an app have ids of their own (Docker's
    // login item is com.docker.helper), and Spotlight doesn't index inside
    // bundles.
    let nested: Vec<PathBuf> = paths
        .par_iter()
        .flat_map_iter(|app| NESTED_BUNDLES.iter().flat_map(move |pat| iter_matches(&format!("{}/{pat}", app.display()))))
        .collect();
    paths.extend(nested);
    for base in ["/System/Applications", "/System/Library/CoreServices"] {
        paths.extend(iter_matches(&format!("{base}/**/*.app")));
    }
    if let Some(out) = util::capture(&["mdfind", "kMDItemContentType == \"com.apple.application-bundle\""], 60) {
        paths.extend(out.lines().filter(|l| l.ends_with(".app")).map(PathBuf::from));
    }
    paths.par_iter().filter_map(|p| read_app(p)).map(|a| a.bid).filter(|b| !b.is_empty()).collect()
}

/// (the bundle id an entry is named for, whether it carried a team prefix).
fn entry_key(name: &str) -> (String, bool) {
    let mut key = name.to_lowercase();
    for suffix in ID_SUFFIXES {
        if let Some(k) = key.strip_suffix(suffix) {
            key = k.to_string();
            break;
        }
    }
    let team = RE_TEAM.is_match(name);
    if team {
        key = key.chars().skip(11).collect();
    }
    let key = key.strip_prefix("group.").map(String::from).unwrap_or(key);
    (key, team)
}

/// Whether an installed app plausibly owns key, by id or by product name.
///
/// Far looser than owner(), on purpose: calling an app gone is the costly
/// mistake. Microsoft AutoUpdate is com.microsoft.autoupdate2 yet caches as
/// com.microsoft.autoupdate.fba; MonitorControl moved from me.guillaumeb to
/// app.monitorcontrol; Docker Desktop also writes com.electron.dockerdesktop.
fn product_owned(key: &str, ids: &HashSet<String>, names: &HashSet<String>) -> bool {
    let parts: Vec<&str> = key.split('.').collect();
    let root = parts.iter().take(3).copied().collect::<Vec<_>>().join(".");
    if ids.iter().any(|bid| bid.starts_with(&root) || key.starts_with(bid.as_str())) {
        return true;
    }
    let product = parts.get(2).copied().unwrap_or("");
    names.iter().any(|n| product.starts_with(n.as_str()))
}

/// The most specific bundle id that key belongs to, or "".
///
/// Prefix, not equality: com.microsoft.OneDriveUpdater and
/// com.microsoft.OneDrive.FileProvider are OneDrive's. Longest wins, so
/// com.google.Chrome.canary stays Canary's while Canary is installed.
fn owner<'a, I: IntoIterator<Item = &'a String>>(key: &str, ids: I) -> &'a str {
    let mut best: &str = "";
    for bid in ids {
        if bid.len() > best.len() && key.starts_with(bid.as_str()) {
            best = bid;
        }
    }
    best
}

pub struct Entry {
    path: PathBuf,
    base: &'static str,
    by_name: bool,
}

/// Every candidate leftover. Application Support is also read one level down,
/// where vendors nest their apps (Google/Chrome); those match by name only.
fn library_entries() -> Vec<Entry> {
    let mut out = Vec::new();
    for (base, by_name) in LEFTOVER_DIRS {
        if let Ok(rd) = fs::read_dir(expand(base)) {
            out.extend(rd.flatten().map(|e| Entry { path: e.path(), base, by_name: *by_name }));
        }
    }
    if let Ok(rd) = fs::read_dir(expand("~/Library/Application Support")) {
        for vendor in rd.flatten() {
            if vendor.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Ok(inner) = fs::read_dir(vendor.path())
            {
                out.extend(inner.flatten().map(|e| Entry { path: e.path(), base: NESTED, by_name: true }));
            }
        }
    }
    out
}

/// What app left in Library. other_names are the names of every other
/// installed app: a folder two apps could both claim by name is neither's.
fn leftovers(app: &App, ids: &HashSet<String>, entries: &[Entry], other_names: &HashSet<String>) -> Vec<PathBuf> {
    let mut candidates: HashSet<String> = ids.iter().filter(|b| **b != app.bid).cloned().collect();
    candidates.insert(app.bid.clone());
    let names: HashSet<&String> = app.names.iter().filter(|n| !other_names.contains(*n)).collect();
    let nospace: Vec<String> =
        names.iter().filter(|n| n.chars().count() >= 5).map(|n| n.replace(' ', "")).collect();
    let mut found: Vec<PathBuf> = Vec::new();
    for e in entries {
        let fname = name_of(&e.path);
        let (key, team) = entry_key(&fname);
        if is_apple(&key) {
            continue;
        }
        let own = if e.base == NESTED { "" } else { owner(&key, &candidates) };
        if own == app.bid {
            found.push(e.path.clone());
        } else if !own.is_empty() {
            continue; // another installed app's, however the name reads
        } else if e.by_name && names.contains(&fname.to_lowercase()) {
            found.push(e.path.clone());
        } else if team && nospace.iter().any(|n| key.starts_with(n.as_str())) {
            found.push(e.path.clone()); // UBF8T346G9.OneDriveStandaloneSuite
        }
    }
    for (dot, owner_name) in DOT_DIRS {
        let p = config::home().join(dot);
        if app.names.contains(*owner_name) && p.is_dir() {
            found.push(p);
        }
    }
    // A nested match inside a folder already taken would be counted twice.
    let all = found.clone();
    found.into_iter().filter(|p| !all.iter().any(|q| q != p && p.starts_with(q))).collect()
}

/// App name, with its folder when it lives in one (Python 3.13/IDLE).
fn label(app: &App) -> String {
    let parent = app.path.parent().unwrap_or(Path::new("/"));
    if parent == Path::new("/Applications") || parent == config::home().join("Applications") {
        return stem(&app.path);
    }
    let folder = name_of(parent);
    format!("{}/{}", folder.strip_suffix(".localized").unwrap_or(&folder), stem(&app.path))
}

fn other_names(app: &App, apps: &[App]) -> HashSet<String> {
    apps.iter().filter(|a| a.path != app.path).flat_map(|a| a.names.iter().cloned()).collect()
}

fn sizes(paths: &[PathBuf]) -> Vec<u64> {
    paths.par_iter().map(|p| tree_size(p)).collect()
}

/// Spotlight's last-opened date per path; None when never recorded.
fn last_used(paths: &[PathBuf]) -> Vec<Option<f64>> {
    if paths.is_empty() {
        return vec![];
    }
    let mut cmd: Vec<String> = ["mdls", "-raw", "-name", "kMDItemLastUsedDate"].map(String::from).to_vec();
    cmd.extend(paths.iter().map(|p| p.to_string_lossy().into_owned()));
    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let Some(out) = util::capture(&refs, 60) else { return vec![None; paths.len()] };
    let mut values: Vec<Option<f64>> = out
        .split('\0')
        .take(paths.len())
        .map(|raw| {
            chrono::DateTime::parse_from_str(raw.trim(), "%Y-%m-%d %H:%M:%S %z").ok().map(|d| d.timestamp() as f64)
        })
        .collect();
    values.resize(paths.len(), None);
    values
}

fn age(ts: Option<f64>) -> String {
    match ts {
        None => "never recorded".into(),
        Some(t) => {
            let days = ((util::now() - t) / 86400.0).floor() as i64;
            if days == 0 { "today".into() } else { format!("{days}d ago") }
        }
    }
}

fn writable(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else { return false };
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// Moving a directory rewrites its "..", so it must be writable itself.
fn needs_root(path: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(path) else { return true };
    let writable_self = !m.is_dir() || writable(path);
    let parent = path.parent().unwrap_or(Path::new("/"));
    !(writable_self && writable(parent))
}

/// Move paths to the Trash, returning the ones that failed.
///
/// Finder first, because only Finder records where an item came from and so
/// offers Put Back; a plain rename into ~/.Trash is the fallback when
/// Automation access to Finder is denied.
fn trash(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut failed = Vec::new();
    for path in paths {
        let quoted = serde_json::to_string(&path.to_string_lossy()).unwrap_or_default();
        let script = format!("tell application \"Finder\" to delete (POSIX file {quoted} as alias)");
        if util::status_ok(&["osascript", "-e", &script], 60) == Some(true) {
            continue;
        }
        let mut target = config::home().join(".Trash").join(name_of(path));
        if util::lexists(&target) {
            target = target.with_file_name(format!("{} {}", name_of(path), util::local_now("%H.%M.%S")));
        }
        if fs::rename(path, &target).is_err() {
            failed.push(path.clone());
        }
    }
    failed
}

/// The one command to run for root-owned leftovers: unload, then trash.
fn sudo_command(paths: &[PathBuf]) -> String {
    let mut steps: Vec<String> = paths
        .iter()
        .filter(|p| p.parent() == Some(Path::new("/Library/LaunchDaemons")))
        .map(|p| format!("launchctl bootout system {} 2>/dev/null", shell_quote(&p.to_string_lossy())))
        .collect();
    let moved: Vec<String> = paths.iter().map(|p| shell_quote(&p.to_string_lossy())).collect();
    steps.push(format!(
        "mv {} {}/",
        moved.join(" "),
        shell_quote(&config::home().join(".Trash").to_string_lossy())
    ));
    format!("sudo sh -c {}", shell_quote(&steps.join("; ")))
}

fn confirm(question: &str, assume_yes: bool) -> bool {
    if assume_yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        println!("not a terminal — pass --yes to proceed without asking");
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Show paths with sizes, ask, then trash what we can and print the rest.
fn remove_items(paths: Vec<PathBuf>, assume_yes: bool) -> i32 {
    let sz = sizes(&paths);
    let mut rows: Vec<(&PathBuf, u64)> = paths.iter().zip(sz.iter().copied()).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1));
    let home = config::home_str();
    for (path, s) in &rows {
        let mark = if needs_root(path) { "  (needs sudo)" } else { "" };
        println!("  {:>9}  {}{mark}", size(*s), path.to_string_lossy().replace(home, "~"));
    }
    println!("  {:>9}  total, {} items", size(sz.iter().sum()), paths.len());
    if config::dry_run() {
        println!("\ndry run — nothing moved");
        return 0;
    }
    if !confirm(&format!("\nMove these {} items to the Trash?", paths.len()), assume_yes) {
        println!("nothing moved");
        return 1;
    }
    let rooted: Vec<PathBuf> = paths.iter().filter(|p| needs_root(p)).cloned().collect();
    let movable: Vec<PathBuf> = paths.iter().filter(|p| !rooted.contains(p)).cloned().collect();
    let failed = trash(&movable);
    let moved = paths.len() - rooted.len() - failed.len();
    println!("\nmoved {moved} items to the Trash — Finder's Put Back undoes it");
    for p in &failed {
        println!("  could not move {}", p.display());
    }
    if !rooted.is_empty() {
        println!("\nRoot-owned items left. To finish, run:");
        println!("  {}", sudo_command(&rooted));
    }
    if failed.is_empty() { 0 } else { 1 }
}

/// Removable apps, biggest first, with last use and their Library data.
pub fn apps_report() -> i32 {
    let mut apps = user_apps();
    if apps.is_empty() {
        println!("no apps found in /Applications or ~/Applications");
        return 0;
    }
    let (ids, entries) = rayon::join(installed_ids, library_entries);
    let app_paths: Vec<PathBuf> = apps.iter().map(|a| a.path.clone()).collect();
    let (app_sizes, used) = rayon::join(|| sizes(&app_paths), || last_used(&app_paths));
    let snapshot = apps.clone();
    let data: Vec<u64> = snapshot
        .par_iter()
        .map(|a| sizes(&leftovers(a, &ids, &entries, &other_names(a, &snapshot))).iter().sum())
        .collect();
    for (i, a) in apps.iter_mut().enumerate() {
        a.size = app_sizes[i];
        a.last_used = used[i];
        a.data = data[i];
    }
    let cutoff = util::now() - UNUSED_DAYS * 86400.0;
    apps.sort_by_key(|a| std::cmp::Reverse(a.size + a.data));
    let width = apps.iter().map(|a| label(a).chars().count()).max().unwrap_or(3);
    println!("  {:<width$}  {:>9}  {:>9}  last used", "app", "size", "data");
    let mut unused: Vec<&App> = Vec::new();
    for a in &apps {
        let stale = a.last_used.is_none_or(|t| t < cutoff);
        if stale {
            unused.push(a);
        }
        println!(
            "{} {:<width$}  {:>9}  {:>9}  {}",
            if stale { "*" } else { " " },
            label(a),
            size(a.size),
            size(a.data),
            age(a.last_used)
        );
    }
    if !unused.is_empty() {
        let total: u64 = unused.iter().map(|a| a.size + a.data).sum();
        println!(
            "\n* {} apps unused for {UNUSED_DAYS:.0}+ days, or never opened as far as Spotlight knows: {} with their data",
            unused.len(),
            size(total)
        );
    }
    println!("\nRemove with: tidymac --uninstall \"App Name\" [...]");
    0
}

/// Refuse to pull Xcode out from under xcode-select — git and cc go with it.
fn xcode_guard(app: &App) -> Option<String> {
    let dev = util::capture(&["xcode-select", "-p"], 10)?;
    if !dev.trim().starts_with(&format!("{}/", app.path.display())) {
        return None;
    }
    let fix = if Path::new("/Library/Developer/CommandLineTools").is_dir() {
        "sudo xcode-select -s /Library/Developer/CommandLineTools".to_string()
    } else {
        "xcode-select --install   # then: sudo xcode-select -s /Library/Developer/CommandLineTools".to_string()
    };
    Some(format!("{} is the active developer directory. First run:\n  {fix}", name_of(&app.path)))
}

pub fn uninstall(queries: &[String], assume_yes: bool) -> i32 {
    let apps = user_apps();
    let mut chosen: Vec<&App> = Vec::new();
    for query in queries {
        let lower = query.to_lowercase();
        let q = lower.strip_suffix(".app").unwrap_or(&lower);
        let mut matches: Vec<&App> = apps
            .iter()
            .filter(|a| {
                stem(&a.path).to_lowercase() == q || label(a).to_lowercase() == q || a.bid == q || a.names.contains(q)
            })
            .collect();
        if matches.is_empty() {
            matches = apps.iter().filter(|a| label(a).to_lowercase().contains(q)).collect();
        }
        if matches.len() != 1 {
            let names: Vec<String> = matches.iter().map(|a| label(a)).collect();
            let names = if names.is_empty() { "nothing".into() } else { names.join(", ") };
            println!("\"{query}\" matches {names} — give the exact app name");
            return 2;
        }
        if let Some(warning) = xcode_guard(matches[0]) {
            println!("{warning}");
            return 2;
        }
        chosen.push(matches[0]);
    }

    let (ids, entries) = rayon::join(installed_ids, library_entries);
    let mut paths: Vec<PathBuf> = Vec::new();
    for app in &chosen {
        paths.push(app.path.clone());
        for p in leftovers(app, &ids, &entries, &other_names(app, &apps)) {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    let labels: Vec<String> = chosen.iter().map(|a| label(a)).collect();
    println!("Uninstall {}:", labels.join(", "));
    if !config::dry_run() {
        // Quit first: a running app rewrites its prefs and caches on the way out.
        for app in &chosen {
            let id = serde_json::to_string(&app.bid).unwrap_or_default();
            util::status_ok(&["osascript", "-e", &format!("quit app id {id}")], 30);
        }
    }
    remove_items(paths, assume_yes)
}

/// Library data for bundle ids no installed app owns.
pub fn orphans(assume_yes: bool) -> i32 {
    let (ids, entries) = rayon::join(installed_ids, library_entries);
    if ids.len() < 20 {
        println!("could not list installed apps (is Spotlight indexing off?) — refusing to guess what is orphaned");
        return 2;
    }
    let installed_names: HashSet<String> = user_apps().into_iter().flat_map(|a| a.names).collect();
    let products: HashSet<String> =
        installed_names.iter().filter(|n| n.chars().count() >= 4).map(|n| n.replace(' ', "")).collect();
    let quiet = util::now() - ORPHAN_QUIET_DAYS * 86400.0;
    let mut gone: HashSet<String> = HashSet::new();
    for e in &entries {
        let (key, team) = entry_key(&name_of(&e.path));
        if ORPHAN_EVIDENCE.contains(&e.base)
            && !team
            && RE_BUNDLE_ID.is_match(&key)
            && !is_apple(&key)
            && !product_owned(&key, &ids, &products)
        {
            gone.insert(key);
        }
    }
    // Some tools keep their bundle where no scan reaches, yet write their
    // preferences daily: fresh activity anywhere overrules "not installed".
    let mut active: HashSet<String> = HashSet::new();
    for e in &entries {
        let (key, _) = entry_key(&name_of(&e.path));
        if e.base == NESTED {
            continue;
        }
        let own = owner(&key, &gone);
        if !own.is_empty() && fs::symlink_metadata(&e.path).map(|m| util::mtime(&m) > quiet).unwrap_or(false) {
            active.insert(own.to_string());
        }
    }
    gone.retain(|k| !active.contains(k));
    // A dead app's extensions and helpers live under its id; fold them into
    // the shortest id they extend, so OneDrive reads as one app, not six.
    let roots: HashSet<String> =
        gone.iter().filter(|k| !gone.iter().any(|o| *k != o && k.starts_with(o.as_str()))).cloned().collect();
    let mut paths: Vec<PathBuf> = Vec::new();
    for e in &entries {
        let (key, _) = entry_key(&name_of(&e.path));
        if e.base != NESTED && !is_apple(&key) && !product_owned(&key, &ids, &products) && !owner(&key, &roots).is_empty()
        {
            paths.push(e.path.clone());
        }
    }
    for (dot, name) in DOT_DIRS {
        let p = config::home().join(dot);
        if !installed_names.contains(*name) && p.is_dir() {
            paths.push(p);
        }
    }
    if paths.is_empty() {
        println!("no orphaned app data found");
        return 0;
    }
    println!("Data left by {} apps that are no longer installed:", roots.len());
    remove_items(paths, assume_yes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(entry_key("com.google.Chrome.plist"), ("com.google.chrome".into(), false));
        assert_eq!(entry_key("UBF8T346G9.com.microsoft.teams"), ("com.microsoft.teams".into(), true));
        assert_eq!(entry_key("group.com.docker"), ("com.docker".into(), false));
    }

    #[test]
    fn longest_owner_wins() {
        let ids: HashSet<String> = ["com.google.chrome", "com.google.chrome.canary"].map(String::from).into();
        assert_eq!(owner("com.google.chrome.canary.helper", &ids), "com.google.chrome.canary");
        assert_eq!(owner("com.google.chrome.helper", &ids), "com.google.chrome");
        assert_eq!(owner("org.mozilla.firefox", &ids), "");
    }
}
