//! Filesystem work: globbing, sizing and deleting, in parallel.
//!
//! Every walk runs on rayon's pool, one directory per work item, so a tree is
//! read by all cores at once instead of one stat at a time. Nothing here
//! follows a symlink: sizes come from lstat, and a symlinked directory is an
//! entry to remove, never a tree to enter.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rayon::prelude::*;
use tokio::sync::Semaphore;

use crate::cmd::Sink;
use crate::config;
use crate::scan::{self, Ent};
use crate::result::TaskResult;
use crate::util::{self, lexists, size, thousands};

/// Bounded pool of blocking jobs, so ~40 filesystem tasks don't all hold a
/// thread at once. The walking itself fans out on rayon, sized to the cores.
static IO_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(16));

/// Whole-tree scans (all of $HOME, every root-owned dir) get their own
/// workers. On the shared pool their endless supply of subdirectories kept
/// every worker busy, and a three-file cleanup injected behind them waited for
/// the last of them to finish.
static SCAN_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    rayon::ThreadPoolBuilder::new()
        .num_threads(cores)
        .thread_name(|i| format!("scan-{i}"))
        .build()
        .expect("scan pool")
});

/// Run blocking filesystem work off the async runtime. A panic inside comes
/// back out here, so the task that called it ends as "error".
pub async fn in_pool<T, F>(f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let _slot = IO_SLOTS.acquire().await.expect("io pool closed");
    match tokio::task::spawn_blocking(f).await {
        Ok(v) => v,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

/// in_pool for a whole-tree scan: its parallel work runs on the scan pool.
pub async fn in_scan_pool<T, F>(f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    in_pool(move || SCAN_POOL.install(f)).await
}

#[derive(Default, Clone, Copy)]
pub struct Tally {
    pub freed: u64,
    pub files: u64,
}

impl std::ops::Add for Tally {
    type Output = Tally;
    fn add(self, o: Tally) -> Tally {
        Tally { freed: self.freed + o.freed, files: self.files + o.files }
    }
}

impl std::ops::AddAssign for Tally {
    fn add_assign(&mut self, o: Tally) {
        self.freed += o.freed;
        self.files += o.files;
    }
}

/// Delete a directory tree, returning what went.
///
/// One traversal that stats and unlinks together. Sizes are credited only for
/// files actually removed, so a tree we lack permission on doesn't inflate the
/// totals. Subdirectories are purged in parallel.
pub fn purge_tree(root: &Path) -> Tally {
    purge_dir(root, config::dry_run())
}

fn purge_dir(dir: &Path, dry: bool) -> Tally {
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    if let Ok(entries) = scan::read_dir(dir, true) {
        for e in entries {
            if e.is_dir() {
                subdirs.push(dir.join(&e.name));
            } else {
                files.push(e);
            }
        }
    }
    let unlink = |e: &Ent| -> Tally {
        // Sizes are lstat's: a symlink is never billed for its target.
        if !dry && fs::remove_file(dir.join(&e.name)).is_err() {
            return Tally::default();
        }
        Tally { freed: e.len, files: 1 }
    };
    let mut total = if files.len() > 64 {
        files.par_iter().map(unlink).reduce(Tally::default, |a, b| a + b)
    } else {
        files.iter().map(unlink).fold(Tally::default(), |a, b| a + b)
    };
    total += match subdirs.len() {
        0 => Tally::default(),
        1 => purge_dir(&subdirs[0], dry),
        _ => subdirs.par_iter().map(|d| purge_dir(d, dry)).reduce(Tally::default, |a, b| a + b),
    };
    if !dry {
        let _ = fs::remove_dir(dir); // deepest first: children are gone by now
    }
    total
}

/// Remove one entry: a whole tree if it is a real directory, else the entry.
pub fn remove_entry(entry: &Path) -> Tally {
    let Ok(m) = fs::symlink_metadata(entry) else { return Tally::default() };
    if m.is_dir() {
        return purge_tree(entry);
    }
    if !config::dry_run() && fs::remove_file(entry).is_err() {
        return Tally::default();
    }
    Tally { freed: m.len(), files: 1 }
}

fn has_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

const MATCH: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// Expand a pattern with wildcards in *any* component, not just the last.
///
/// `*` matches dotfiles too: a glob that skipped them would quietly spare half
/// of ~/.Trash and every hidden cache dir. `**` matches zero or more
/// directories, never entering a symlinked one.
pub fn iter_matches(pattern: &str) -> Vec<PathBuf> {
    let path = util::expand(pattern);
    let comps: Vec<String> =
        path.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let Some(i) = comps.iter().position(|c| has_glob(c)) else {
        return if lexists(&path) { vec![path] } else { vec![] };
    };
    let base: PathBuf = if i == 0 { PathBuf::from(".") } else { comps[..i].iter().collect() };
    let mut out = Vec::new();
    select(&base, &comps[i..], &mut out);
    out
}

fn select(dir: &Path, rest: &[String], out: &mut Vec<PathBuf>) {
    let (head, tail) = (&rest[0], &rest[1..]);
    if head == "**" {
        if tail.is_empty() {
            out.push(dir.to_path_buf());
        } else {
            select(dir, tail, out);
        }
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                select(&e.path(), rest, out);
            }
        }
    } else if has_glob(head) {
        let Ok(pat) = glob::Pattern::new(head) else { return };
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name();
            if !pat.matches_with(&name.to_string_lossy(), MATCH) {
                continue;
            }
            let p = e.path();
            if tail.is_empty() {
                out.push(p);
            } else if p.is_dir() {
                select(&p, tail, out);
            }
        }
    } else {
        let p = dir.join(head);
        if tail.is_empty() {
            if lexists(&p) {
                out.push(p);
            }
        } else if p.is_dir() {
            select(&p, tail, out);
        }
    }
}

/// Keep only the outermost of overlapping paths, so nothing is billed twice.
fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    let mut kept: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for p in paths {
        if kept.last().is_some_and(|k| p.starts_with(k)) {
            continue;
        }
        kept.push(p);
    }
    kept
}

pub fn clean_paths_sync(paths: &[String], min_age: f64) -> Tally {
    let cutoff = if min_age > 0.0 { util::now() - min_age } else { 0.0 };
    let entries: Vec<PathBuf> = outermost(paths.iter().flat_map(|p| iter_matches(p)).collect());
    entries
        .par_iter()
        .filter(|e| {
            if cutoff == 0.0 {
                return true;
            }
            // In active use — leave it alone.
            fs::symlink_metadata(e).map(|m| util::mtime(&m) <= cutoff).unwrap_or(false)
        })
        .map(|e| remove_entry(e))
        .reduce(Tally::default, |a, b| a + b)
}

pub fn log_freed(t: Tally, log: Sink<'_>) {
    if t.freed > 0 || t.files > 0 {
        log(&format!("freed {} · {} files", size(t.freed), thousands(t.files)));
    }
}

pub async fn clean_paths(paths: Vec<String>, log: Sink<'_>, min_age: f64) -> TaskResult {
    let t = in_pool(move || clean_paths_sync(&paths, min_age)).await;
    log_freed(t, log);
    TaskResult::cleaned(t.freed, t.files)
}

/// What a directory holds, handed to a walk visitor. `dirs` may be pruned in
/// place, exactly like os.walk's dirnames.
pub struct Level {
    pub dirs: Vec<Ent>,
    pub others: Vec<Ent>,
}

/// Parallel top-down walk. visit sees each directory before its children and
/// can drop children from `level.dirs` to keep the walk out of them. `meta`
/// asks for sizes, owners and times on every entry.
pub fn walk<F>(root: &Path, meta: bool, visit: &F)
where
    F: Fn(&Path, &mut Level) + Sync,
{
    let Ok(entries) = scan::read_dir(root, meta) else { return };
    let (dirs, others) = entries.into_iter().partition(|e| e.is_dir());
    let mut level = Level { dirs, others };
    visit(root, &mut level);
    match level.dirs.len() {
        0 => {}
        1 => walk(&root.join(&level.dirs[0].name), meta, visit),
        _ => level.dirs.par_iter().for_each(|d| walk(&root.join(&d.name), meta, visit)),
    }
}

/// Sum of apparent file sizes under root.
pub fn dir_bytes(root: &Path) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    let total = AtomicU64::new(0);
    walk(root, true, &|_, level| {
        let s: u64 = level.others.iter().map(|e| e.len).sum();
        total.fetch_add(s, Ordering::Relaxed);
    });
    total.into_inner()
}

/// Allocated bytes, like du: sparse disk images advertise hundreds of GB they
/// don't use, and compression shrinks the rest.
pub fn tree_size(path: &Path) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    let Ok(m) = fs::symlink_metadata(path) else { return 0 };
    if !m.is_dir() {
        return m.blocks() * 512;
    }
    let total = AtomicU64::new(0);
    walk(path, true, &|_, level| {
        let s: u64 = level.others.iter().map(|e| e.alloc).sum();
        total.fetch_add(s, Ordering::Relaxed);
    });
    total.into_inner()
}

/// Latest mtime/atime anywhere under root, bailing out once past stop.
///
/// A directory's own mtime only moves when a direct child is added or
/// removed, so a cache busy three levels down still looks untouched from the
/// top. atime counts too: a model or video that is read but never rewritten
/// is still in use.
pub fn newest_use(root: &Path, stop: f64) -> f64 {
    let Ok(m) = fs::symlink_metadata(root) else { return 0.0 };
    let mut newest = util::mtime(&m).max(util::atime(&m));
    if !m.is_dir() || newest > stop {
        return newest;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = scan::read_dir(&dir, true) else { continue };
        for e in entries {
            newest = newest.max(e.mtime).max(e.atime);
            if e.is_dir() {
                stack.push(dir.join(&e.name));
            }
        }
        if newest > stop {
            return newest;
        }
    }
    newest
}

/// Latest mtime anywhere under root, bailing out once past stop.
pub fn newest_write(root: &Path, stop: f64) -> f64 {
    let Ok(m) = fs::symlink_metadata(root) else { return 0.0 };
    let mut newest = util::mtime(&m);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = scan::read_dir(&dir, true) else { continue };
        for e in entries {
            newest = newest.max(e.mtime);
            if e.is_dir() {
                stack.push(dir.join(&e.name));
            }
        }
        if newest > stop {
            return newest;
        }
    }
    newest
}

/// Result for a report-only scan: log the biggest hits, delete nothing.
pub fn found(mut items: Vec<(u64, String)>, log: Sink<'_>, what: &str) -> TaskResult {
    const SHOW: usize = 10;
    items.sort_by(|a, b| b.cmp(a));
    for (sz, label) in items.iter().take(SHOW) {
        log(&format!("{:>9}  {label}", size(*sz)));
    }
    if items.len() > SHOW {
        log(&format!("… and {} more", items.len() - SHOW));
    }
    if items.is_empty() {
        return TaskResult::note("nothing found");
    }
    let total: u64 = items.iter().map(|(s, _)| s).sum();
    TaskResult::note(format!("{} {what} · {} (not deleted)", items.len(), size(total)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!("tidymac-test-{}-{}", std::process::id(), util::now()));
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        fs::create_dir_all(root.join(".hidden/x")).unwrap();
        fs::create_dir_all(root.join("target/inner")).unwrap();
        fs::write(root.join("a/one.lastUpdated"), b"1").unwrap();
        fs::write(root.join("a/b/c/two.lastUpdated"), b"22").unwrap();
        fs::write(root.join("top.lastUpdated"), b"333").unwrap();
        fs::write(root.join(".hidden/x/f"), b"4444").unwrap();
        fs::write(root.join(".dot"), b"55555").unwrap();
        fs::write(root.join("target/inner/keep"), b"666666").unwrap();
        symlink(root.join("target"), root.join("link")).unwrap();
        root
    }

    fn rel(root: &Path, v: Vec<PathBuf>) -> Vec<String> {
        let mut out: Vec<String> =
            v.iter().map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned()).collect();
        out.sort();
        out
    }

    #[test]
    fn star_matches_dotfiles_and_symlinks() {
        let root = fixture();
        let got = rel(&root, iter_matches(&format!("{}/*", root.display())));
        assert_eq!(got, [".dot", ".hidden", "a", "link", "target", "top.lastUpdated"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn double_star_spans_zero_or_more_dirs_without_following_links() {
        let root = fixture();
        let got = rel(&root, iter_matches(&format!("{}/**/*.lastUpdated", root.display())));
        assert_eq!(got, ["a/b/c/two.lastUpdated", "a/one.lastUpdated", "top.lastUpdated"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn wildcard_in_the_middle() {
        let root = fixture();
        let got = rel(&root, iter_matches(&format!("{}/*/x/*", root.display())));
        assert_eq!(got, [".hidden/x/f"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn purge_never_follows_a_symlink() {
        let root = fixture();
        // A link to a real directory, deep inside the tree being purged.
        symlink(root.join("target"), root.join("a/b/escape")).unwrap();
        let t = remove_entry(&root.join("link"));
        assert_eq!(t.files, 1);
        assert!(root.join("target/inner/keep").exists());
        let t = purge_tree(&root.join("a"));
        assert_eq!(t.files, 3, "two files and the link itself");
        assert!(root.join("target/inner/keep").exists(), "purge followed a symlink");
        assert!(!root.join("a").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn outermost_drops_nested() {
        let v = outermost(vec!["/a/b".into(), "/a".into(), "/ab".into(), "/a/b/c".into()]);
        assert_eq!(v, [PathBuf::from("/a"), PathBuf::from("/ab")]);
    }
}
