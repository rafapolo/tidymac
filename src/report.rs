//! Run reports: the JSON record of each run, the shared run log, and the
//! comparison with the previous run.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::config;
use crate::engine::Task;
use crate::result::{Status, TaskResult};
use crate::util::{self, size, size_str, thousands};

#[derive(Serialize, Clone)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub subcategory: String,
    pub status: &'static str,
    pub freed: u64,
    pub files: u64,
    pub pkgs: u64,
    pub note: String,
    pub seconds: f64,
    // Only a failure carries detail; every other record stays terse.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub failed_cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_tail: Option<Vec<String>>,
}

pub fn record(task: &Task, res: &TaskResult, elapsed: f64, status: Status) -> Record {
    Record {
        id: task.id.clone(),
        name: task.name.clone(),
        subcategory: task.subcategory.clone(),
        status: status.as_str(),
        freed: res.freed,
        files: res.files,
        pkgs: res.pkgs,
        note: res.note.clone(),
        seconds: (elapsed * 10.0).round() / 10.0,
        failed_cmd: res.failed_cmd.clone(),
        failed_tail: (!res.failed_cmd.is_empty()).then(|| res.failed_tail.clone()),
    }
}

#[derive(Serialize, Clone)]
pub struct Totals {
    pub started: String,
    pub tasks: usize,
    pub failed: usize,
    pub skipped: usize,
    pub freed: u64,
    pub files: u64,
    pub pkgs: u64,
    pub disk_freed: u64,
}

pub fn totals(records: &[Record], started: &str, freed_disk: u64) -> Totals {
    Totals {
        started: started.into(),
        tasks: records.len(),
        failed: records.iter().filter(|r| matches!(r.status, "failed" | "error" | "timeout")).count(),
        skipped: records.iter().filter(|r| r.status == "skipped").count(),
        freed: records.iter().map(|r| r.freed).sum(),
        files: records.iter().map(|r| r.files).sum(),
        pkgs: records.iter().map(|r| r.pkgs).sum(),
        // A dry run deletes nothing, so any statvfs delta is other processes
        // moving the needle — reporting it would be a lie.
        disk_freed: if config::dry_run() { 0 } else { freed_disk },
    }
}

pub fn summary_line(t: &Totals) -> String {
    let mut parts = Vec::new();
    if t.pkgs > 0 {
        parts.push(format!("{} libs upgraded", thousands(t.pkgs)));
    }
    if t.files > 0 {
        parts.push(format!("{} files removed", thousands(t.files)));
    }
    if t.freed > 0 {
        parts.push(format!("{} freed", size(t.freed)));
    }
    if t.disk_freed > 0 {
        parts.push(format!("{} disk reclaimed", size(t.disk_freed)));
    }
    parts.join("  ·  ")
}

#[derive(Serialize)]
struct Payload<'a> {
    started: &'a str,
    finished: String,
    dry_run: bool,
    totals: &'a Totals,
    tasks: &'a [Record],
}

/// Persist one run as JSON. The TUI log is capped and dies with the app; this
/// is what lets you compare a run against the last one.
pub fn write_report(records: &[Record], totals: &Totals) -> Option<PathBuf> {
    if !config::write_report() {
        return None;
    }
    let dry = config::dry_run();
    let payload = Payload {
        started: &totals.started,
        finished: util::local_now("%Y-%m-%dT%H:%M:%S"),
        dry_run: dry,
        totals,
        tasks: records,
    };
    let dir = config::report_dir();
    fs::create_dir_all(&dir).ok()?;
    let stamp = util::local_now("%Y%m%d-%H%M%S");
    let path = dir.join(format!("{stamp}{}.json", if dry { "-dryrun" } else { "" }));
    let text = serde_json::to_string_pretty(&payload).ok()?;
    fs::write(&path, &text).ok()?;
    fs::write(dir.join("last-run.json"), &text).ok()?;
    // Keep the directory from growing without bound.
    let runs = run_reports(&dir);
    if runs.len() > config::KEEP_REPORTS {
        for stale in &runs[..runs.len() - config::KEEP_REPORTS] {
            let _ = fs::remove_file(stale);
        }
    }
    Some(path)
}

/// Report files, oldest first (their names sort by time).
fn run_reports(dir: &Path) -> Vec<PathBuf> {
    let mut runs: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = util::name_of(p);
                    n.starts_with("20") && n.ends_with(".json")
                })
                .collect()
        })
        .unwrap_or_default();
    runs.sort();
    runs
}

/// Compare this run with the previous one of the same kind.
///
/// Dry runs compare only with dry runs: a real run always "frees" less than
/// the dry run before it, which says nothing. The biggest growers are what
/// fills the disk between runs, so they're worth naming.
pub fn vs_last_run(records: &[Record], current: Option<&Path>) -> Vec<String> {
    let dry = config::dry_run();
    let mut prev: Option<serde_json::Value> = None;
    for path in run_reports(&config::report_dir()).iter().rev() {
        if Some(path.as_path()) == current {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else { continue };
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        if data.get("dry_run").and_then(|v| v.as_bool()) == Some(dry) {
            prev = Some(data);
            break;
        }
    }
    let Some(prev) = prev else { return vec![] };
    let before: std::collections::HashMap<&str, i64> = prev["tasks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| Some((t["id"].as_str()?, t["freed"].as_i64().unwrap_or(0))))
                .collect()
        })
        .unwrap_or_default();
    let freed: i64 = records.iter().map(|r| r.freed as i64).sum();
    let was = prev["totals"]["freed"].as_i64().unwrap_or(0);
    let delta = freed - was;
    let sign = if delta >= 0 { "+" } else { "-" };
    let started: String = prev["started"].as_str().unwrap_or("?").chars().take(10).collect();
    let mut lines =
        vec![format!("vs last run ({started}): {} freed, {sign}{}", size_str(freed), size_str(delta.abs()))];
    let mut growers: Vec<(i64, &str)> = records
        .iter()
        .map(|r| (r.freed as i64 - before.get(r.id.as_str()).copied().unwrap_or(0), r.name.as_str()))
        .collect();
    growers.sort_by(|a, b| b.cmp(a));
    let grew: Vec<String> = growers
        .iter()
        .take(3)
        .filter(|(d, _)| *d >= 50 << 20)
        .map(|(d, name)| format!("{name} +{}", size_str(*d)))
        .collect();
    if !grew.is_empty() {
        lines.push(format!("grew most: {}", grew.join(", ")));
    }
    lines
}

/// The run log both front ends tee task output into. The TUI's log is capped
/// and dies with the app, so a failure you only watched scroll past would
/// leave nothing behind to read.
#[derive(Clone, Default)]
pub struct RunLog(Arc<Mutex<Option<BufWriter<File>>>>);

impl RunLog {
    pub fn open() -> RunLog {
        let dir = config::report_dir();
        let _ = fs::create_dir_all(&dir);
        RunLog(Arc::new(Mutex::new(File::create(dir.join("last-run.log")).ok().map(BufWriter::new))))
    }

    pub fn write(&self, name: &str, msg: &str) {
        if let Some(w) = self.0.lock().unwrap().as_mut() {
            let _ = writeln!(w, "{name}: {msg}");
        }
    }

    pub fn close(&self) {
        if let Some(mut w) = self.0.lock().unwrap().take() {
            let _ = w.flush();
        }
    }
}

/// Desktop notification that the run finished. Runs even in a dry run.
pub async fn notify(text: &str) {
    let title = format!("{}{}", config::APP, if config::dry_run() { " (dry run)" } else { "" });
    let body = if text.is_empty() { "Finished" } else { text };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let safe = body.replace('"', "'").replace('\\', "");
        let mut c = tokio::process::Command::new("osascript");
        c.args(["-e", &format!("display notification \"{safe}\" with title \"{title}\"")]);
        c
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        if !util::has("notify-send") || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return;
        }
        let mut c = tokio::process::Command::new("notify-send");
        c.args(["-a", config::APP, &title, body]);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await;
    }
}
