//! Same tasks, no TUI: one line per task on stdout, detail to the run log.
//! This is what the weekly launchd agent or systemd timer runs.

use std::io::Write;
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;

use crate::cmd::Log;
use crate::config;
use crate::engine::{LockSet, Task, execute};
use crate::report::{self, Record, RunLog};
use crate::util;

pub async fn run(tasks: Vec<Task>) -> i32 {
    let started = util::local_now("%Y-%m-%dT%H:%M:%S");
    let before = util::disk_free("/");
    let locks = Arc::new(LockSet::default());
    let records: Arc<Mutex<Vec<Record>>> = Arc::default();
    let stream = RunLog::open();

    let head = if cfg!(target_os = "macos") { "upgrade-and-clean" } else { config::APP };
    println!("{head} · {} tasks{}", tasks.len(), if config::dry_run() { "  ·  DRY RUN" } else { "" });

    let mut set = JoinSet::new();
    for task in tasks {
        let (locks, records, stream) = (locks.clone(), records.clone(), stream.clone());
        set.spawn(async move {
            let name = task.name.clone();
            let log: Log = Arc::new(move |msg: &str| stream.write(&name, msg));
            let (res, elapsed, status) = execute(&task, &locks, log, || {}).await;
            records.lock().unwrap().push(report::record(&task, &res, elapsed, status));
            let suffix = if elapsed >= 1.0 && !res.skipped { format!(" · {elapsed:.0}s") } else { String::new() };
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "  {} {:<24} {}{suffix}", status.mark(), task.name, res.label());
            let _ = out.flush();
        });
    }
    while set.join_next().await.is_some() {}
    stream.close();

    let records = records.lock().unwrap().clone();
    let totals = report::totals(&records, &started, util::disk_free("/").saturating_sub(before));
    let summary = report::summary_line(&totals);
    println!("\nDone{}", if summary.is_empty() { String::new() } else { format!("  ·  {summary}") });
    let path = report::write_report(&records, &totals);
    if let Some(p) = &path {
        println!("report: {}", p.display());
    }
    for line in crate::platform::after_run(&records, path.as_deref(), &totals).await {
        println!("{line}");
    }
    report::notify(&summary).await;
    if totals.failed > 0 { 1 } else { 0 }
}
