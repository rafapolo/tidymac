//! Tasks, named locks and the executor both front ends share.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::OwnedMutexGuard;

use crate::cmd::Log;
use crate::config;
use crate::result::{Status, TaskResult};

pub type TaskFut = Pin<Box<dyn Future<Output = TaskResult> + Send>>;
pub type TaskFn = Arc<dyn Fn(Log) -> TaskFut + Send + Sync>;

#[derive(Clone)]
pub struct Task {
    pub id: String,
    pub name: String,
    pub subcategory: String,
    pub f: TaskFn,
    pub timeout: Duration,
    pub locks: Vec<String>,
}

impl Task {
    pub fn new<F, Fut>(id: &str, name: &str, subcategory: &str, f: F) -> Task
    where
        F: Fn(Log) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = TaskResult> + Send + 'static,
    {
        Task {
            id: id.into(),
            name: name.into(),
            subcategory: subcategory.into(),
            f: Arc::new(move |log| Box::pin(f(log))),
            timeout: config::LOG_TIMEOUT,
            locks: Vec::new(),
        }
    }

    pub fn timeout(mut self, d: Duration) -> Task {
        self.timeout = d;
        self
    }

    pub fn locks(mut self, names: &[&str]) -> Task {
        self.locks = names.iter().map(|s| s.to_string()).collect();
        self.locks.sort();
        self.locks.dedup();
        self
    }
}

/// Named async locks, created on first use.
#[derive(Default)]
pub struct LockSet(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl LockSet {
    /// Sorted acquisition order: a task holding two locks can't deadlock
    /// against one taking them in the opposite order.
    pub async fn hold(&self, names: &[String]) -> Vec<OwnedMutexGuard<()>> {
        let mut sorted: Vec<&String> = names.iter().collect();
        sorted.sort();
        let mut guards = Vec::with_capacity(sorted.len());
        for name in sorted {
            let lock = self.0.lock().unwrap().entry(name.clone()).or_default().clone();
            guards.push(lock.lock_owned().await);
        }
        guards
    }
}

/// Run one task under its locks. Never fails; returns (result, seconds, status).
///
/// The task runs as its own tokio task, so a panic inside it becomes this
/// task's "error" instead of taking the run down, and a timeout drops it —
/// which kills any child process it was waiting on.
pub async fn execute(
    task: &Task,
    locks: &LockSet,
    log: Log,
    on_start: impl FnOnce(),
) -> (TaskResult, f64, Status) {
    let _held = locks.hold(&task.locks).await;
    on_start();
    let start = Instant::now();
    let handle = tokio::spawn((task.f)(log.clone()));
    let abort = handle.abort_handle();
    // Dropping a JoinHandle detaches its task; this aborts it instead, so a
    // cancelled execute (quit, Ctrl-C) also drops the task and its children.
    let _abort_on_drop = AbortOnDrop(abort.clone());
    let outcome = tokio::time::timeout(task.timeout, handle).await;
    let elapsed = start.elapsed().as_secs_f64();
    match outcome {
        Err(_) => {
            abort.abort();
            log(&format!("timed out after {:.0} min", task.timeout.as_secs_f64() / 60.0));
            (TaskResult { failed: true, note: "timeout".into(), ..Default::default() }, elapsed, Status::Timeout)
        }
        Ok(Err(e)) => {
            let msg = if e.is_panic() {
                let p = e.into_panic();
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "panic".into())
            } else {
                e.to_string()
            };
            log(&msg);
            (TaskResult { failed: true, note: "error".into(), ..Default::default() }, elapsed, Status::Error)
        }
        Ok(Ok(res)) => {
            let status = if res.skipped {
                Status::Skipped
            } else if res.failed {
                Status::Failed
            } else {
                Status::Ok
            };
            (res, elapsed, status)
        }
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Collect the tasks that apply to this machine.
pub fn collect(tasks: impl IntoIterator<Item = Option<Task>>) -> Vec<Task> {
    tasks.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(pattern: &str) -> bool {
        std::process::Command::new("pgrep").args(["-f", pattern]).output().map(|o| o.status.success()).unwrap_or(false)
    }

    /// A cancelled run must not leave its child processes behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_task_kills_its_children() {
        let marker = format!("31.{}", std::process::id());
        let m = marker.clone();
        let task = Task::new("sleep", "sleep", "Test", move |log: Log| {
            let m = m.clone();
            async move {
                crate::cmd::run_cmd(&crate::cmd::argv(&["sleep", &m]), &*log).await;
                TaskResult::default()
            }
        });
        let locks = Arc::new(LockSet::default());
        let run = tokio::spawn(async move {
            let log: Log = Arc::new(|_: &str| {});
            execute(&task, &locks, log, || {}).await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(running(&marker), "the child should be running");
        run.abort();
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !running(&marker) {
                return;
            }
        }
        panic!("child still running after the task was cancelled");
    }
}
