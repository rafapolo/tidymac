//! Child processes: run, stream output, tear down on cancel.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;

use crate::config;
use crate::result::Series;

/// Where a task's output goes: the TUI log, the run log file, or both.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;
/// A borrowed log sink; closures that count or tee output pass as this.
pub type Sink<'a> = &'a (dyn Fn(&str) + Sync);

pub fn argv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

const MAX_LINE: usize = 16384;

/// Kills the child's whole process group if the future running it is dropped
/// before the child exits: a timeout or a quit cancels by dropping.
struct Reaper {
    pgid: i32,
    armed: bool,
}

impl Drop for Reaper {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let pgid = self.pgid;
        unsafe { libc::killpg(pgid, libc::SIGTERM) };
        // Grace period off the async runtime: SIGKILL whatever is left.
        std::thread::spawn(move || {
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(100));
                if unsafe { libc::killpg(pgid, 0) } != 0 {
                    return;
                }
            }
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        });
    }
}

/// Run cmd, streaming its output to log. Returns the exit code.
///
/// stdin is /dev/null so a child can never steal keystrokes from the TUI or
/// block forever on a prompt, and the child gets its own session so a
/// cancellation (timeout, quit) can kill the whole process tree, not just the
/// immediate child.
pub async fn run_cmd(cmd: &[String], log: Sink<'_>) -> i32 {
    if config::dry_run() {
        log(&format!("[dry-run] would run: {}", cmd.join(" ")));
        return 0;
    }
    run_cmd_live(cmd, log).await
}

/// run_cmd without the dry-run guard, for read-only probes.
pub async fn run_cmd_live(cmd: &[String], log: Sink<'_>) -> i32 {
    let Some(program) = cmd.first() else { return 127 };
    // stdout and stderr share one pipe, so lines keep their order.
    let (reader, writer) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => {
            log(&format!("could not run {program}: {e}"));
            return 126;
        }
    };
    let writer2 = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => {
            log(&format!("could not run {program}: {e}"));
            return 126;
        }
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(writer2))
        .envs(config::CHILD_ENV.iter().copied());
    if program == "sudo" {
        // sudo caches credentials per terminal session, so a sudo child must
        // stay in ours to reuse the ticket from main(). It still gets its own
        // process group, which is all the teardown needs.
        command.process_group(0);
    } else {
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let spawned = command.spawn();
    // Our copies of the write end must close, or the read below never ends.
    drop(command);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            log(&format!("command not found: {program}"));
            return 127;
        }
        Err(e) => {
            log(&format!("could not run {program}: {e}"));
            return 126;
        }
    };
    let mut reaper = Reaper { pgid: child.id().map(|p| p as i32).unwrap_or(0), armed: true };
    if reaper.pgid == 0 {
        reaper.armed = false;
    }

    // Chunked reads rather than lines: a tool emitting a huge line, or a
    // \r-based progress bar with no newline at all, must not stall the log.
    if let Ok(mut rx) = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(reader)) {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 65536];
        loop {
            let n = match rx.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            let mut start = 0;
            for i in 0..buf.len() {
                if buf[i] == b'\n' || buf[i] == b'\r' {
                    emit(&buf[start..i], log);
                    start = i + 1;
                }
            }
            buf.drain(..start);
            if buf.len() > MAX_LINE {
                emit(&buf, log);
                buf.clear();
            }
        }
        emit(&buf, log);
    }
    let code = match child.wait().await {
        Ok(st) => st.code().unwrap_or_else(|| -st.signal().unwrap_or(1)),
        Err(_) => 1,
    };
    reaper.armed = false;
    code
}

fn emit(raw: &[u8], log: Sink<'_>) {
    let line = String::from_utf8_lossy(raw);
    let line = line.trim_end();
    if !line.is_empty() {
        log(line);
    }
}

/// Run commands in order, reporting how many exited non-zero.
///
/// The first failure keeps its command line and the tail of its output, so a
/// run report can say what broke instead of just how many things did.
///
/// count_only restricts package counting to the given command indices, so
/// diagnostics like `brew doctor` can't inflate the upgrade tally.
pub async fn run_series(
    cmds: &[Vec<String>],
    log: Sink<'_>,
    counted: Option<Sink<'_>>,
    count_only: Option<&[usize]>,
) -> Series {
    let mut outcome = Series::default();
    for (i, cmd) in cmds.iter().enumerate() {
        log(&format!("$ {}", cmd.join(" ")));
        let sink: Sink<'_> = match counted {
            Some(c) if count_only.is_none_or(|only| only.contains(&i)) => c,
            _ => log,
        };
        // Tee every line to its usual sink and keep a rolling tail, which is
        // only read if this command turns out to have failed.
        let tail = Mutex::new(VecDeque::new());
        let keep = |msg: &str| {
            sink(msg);
            let mut t = tail.lock().unwrap();
            t.push_back(msg.to_string());
            if t.len() > config::FAIL_TAIL_LINES {
                t.pop_front();
            }
        };
        if run_cmd(cmd, &keep).await != 0 {
            outcome.failures += 1;
            if outcome.cmd.is_empty() {
                outcome.cmd = cmd.join(" ");
                outcome.tail = tail.into_inner().unwrap().into_iter().collect();
            }
        }
    }
    outcome
}

/// A log sink that discards everything.
pub fn quiet(_: &str) {}
