//! Small helpers shared by every task.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config;

pub fn size_str(n: i64) -> String {
    for (unit, div) in [("GB", 1_073_741_824i64), ("MB", 1_048_576), ("KB", 1024)] {
        if n.abs() >= div {
            return format!("{:.1} {unit}", n as f64 / div as f64);
        }
    }
    format!("{n} B")
}

pub fn size(n: u64) -> String {
    size_str(n as i64)
}

/// 1234567 → "1,234,567".
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// At most n characters, with an ellipsis when cut. Counts chars, not bytes:
/// slicing UTF-8 by bytes panics mid-character.
pub fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

pub fn prefix_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Expand a leading ~ only — a ~ mid-path is a real character.
pub fn expand(pattern: &str) -> PathBuf {
    if pattern == "~" {
        return config::home().to_path_buf();
    }
    if let Some(rest) = pattern.strip_prefix("~/") {
        return config::home().join(rest);
    }
    PathBuf::from(pattern)
}

/// The path with the home directory shown as ~.
pub fn tilde(path: &str) -> String {
    let home = config::home_str();
    match path.find(home) {
        Some(i) if !home.is_empty() && home != "/" => {
            format!("{}~{}", &path[..i], &path[i + home.len()..])
        }
        _ => path.to_string(),
    }
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn mtime(m: &Metadata) -> f64 {
    m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9
}

pub fn atime(m: &Metadata) -> f64 {
    m.atime() as f64 + m.atime_nsec() as f64 / 1e9
}

pub fn local_now(fmt: &str) -> String {
    chrono::Local::now().format(fmt).to_string()
}

pub fn local_date(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "?".into())
}

/// Free bytes on the volume holding path.
///
/// The per-file byte tally can't see compression, clones or purgeable space,
/// so the delta across a whole run is the honest number — even if other
/// processes nudge it while we work.
pub fn disk_free(path: &str) -> u64 {
    let Ok(c) = std::ffi::CString::new(path) else { return 0 };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    st.f_bavail as u64 * st.f_frsize as u64
}

pub fn passwd_home() -> Option<PathBuf> {
    let pw = unsafe { libc::getpwuid(libc::getuid()) };
    if pw.is_null() {
        return None;
    }
    let dir = unsafe { CStr::from_ptr((*pw).pw_dir) };
    Some(PathBuf::from(dir.to_string_lossy().into_owned()))
}

pub fn user_name() -> String {
    let pw = unsafe { libc::getpwuid(libc::getuid()) };
    if pw.is_null() {
        return config::uid().to_string();
    }
    unsafe { CStr::from_ptr((*pw).pw_name) }.to_string_lossy().into_owned()
}

/// First executable named cmd on PATH.
pub fn which(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return is_executable(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(cmd))
        .find(|p| is_executable(p))
}

pub fn is_executable(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else { return false };
    p.is_file() && unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0
}

/// Cached PATH lookup — the task table probes ~100 tools.
pub fn has(cmd: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&v) = cache.lock().unwrap().get(cmd) {
        return v;
    }
    let v = which(cmd).is_some();
    cache.lock().unwrap().insert(cmd.to_string(), v);
    v
}

pub fn has_any(cmds: &[&str]) -> bool {
    cmds.iter().any(|c| has(c))
}

/// Quote a word for a POSIX shell, like Python's shlex.quote.
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    let safe = s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    if safe { s.to_string() } else { format!("'{}'", s.replace('\'', "'\"'\"'")) }
}

/// lexists: true for a dangling symlink too.
pub fn lexists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

pub fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

pub fn name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Whether any process command line contains one of patterns. If pgrep
/// can't answer, assume it is running and leave its files alone.
pub async fn running(patterns: &[&str]) -> bool {
    for p in patterns {
        let out = tokio::process::Command::new("pgrep")
            .args(["-f", p])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match tokio::time::timeout(std::time::Duration::from_secs(10), out).await {
            Ok(Ok(st)) if st.success() => return true,
            Ok(Ok(st)) if st.code() == Some(1) => continue,
            _ => return true,
        }
    }
    false
}

/// Run a command to completion and capture stdout, for read-only probes.
pub fn capture(cmd: &[&str], timeout_secs: u64) -> Option<String> {
    let mut child = std::process::Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let buf = reader.join().ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// `sudo -v` in the foreground. Ctrl-C at the password prompt cancels sudo
/// only — it means "skip the root tasks", not "quit".
pub fn sudo_validate() -> bool {
    let old = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let ok = std::process::Command::new("sudo")
        .arg("-v")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    unsafe { libc::signal(libc::SIGINT, old) };
    if !ok {
        println!();
    }
    ok
}

pub fn status_ok(cmd: &[&str], timeout_secs: u64) -> Option<bool> {
    let mut child = std::process::Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st.success()),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size_str(0), "0 B");
        assert_eq!(size_str(1023), "1023 B");
        assert_eq!(size_str(1536), "1.5 KB");
        assert_eq!(size_str(6_657_199_308), "6.2 GB");
        assert_eq!(size_str(-2_469_606_195), "-2.3 GB");
    }

    #[test]
    fn commas() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(113_553), "113,553");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn truncation_counts_chars() {
        assert_eq!(truncate_chars("ação", 10), "ação");
        assert_eq!(truncate_chars("ééééé", 3), "éé\u{2026}");
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/opt/homebrew"), "/opt/homebrew");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
    }
}
