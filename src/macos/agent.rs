//! The weekly launchd agent, and the one sudo prompt.

use std::io::IsTerminal;

use crate::config;
use crate::util;

const AGENT_LABEL: &str = "local.tidymac";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Write a weekly launchd agent. Deliberately does not load it — that is the
/// user's call, and the command to do it is printed.
pub fn install_agent() -> std::io::Result<()> {
    let plist_dir = config::home().join("Library/LaunchAgents");
    std::fs::create_dir_all(&plist_dir)?;
    let logdir = config::report_dir();
    std::fs::create_dir_all(&logdir)?;
    let target = plist_dir.join(format!("{AGENT_LABEL}.plist"));
    let exe = std::env::current_exe()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--headless</string>
    </array>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Weekday</key><integer>0</integer>
        <key>Hour</key><integer>11</integer>
        <key>Minute</key><integer>0</integer>
    </dict>
    <key>RunAtLoad</key><false/>
    <key>LowPriorityIO</key><true/>
    <key>Nice</key><integer>5</integer>
    <key>StandardOutPath</key><string>{logdir}/agent.out.log</string>
    <key>StandardErrorPath</key><string>{logdir}/agent.err.log</string>
</dict>
</plist>
"#,
        label = AGENT_LABEL,
        exe = xml_escape(&exe.to_string_lossy()),
        logdir = xml_escape(&logdir.to_string_lossy()),
    );
    std::fs::write(&target, plist)?;
    let uid = config::uid();
    println!("wrote {}", target.display());
    println!("\nIt is not loaded yet. To enable the Sunday 11:00 run:");
    println!("  launchctl bootstrap gui/{uid} {}", target.display());
    println!("To disable it again:");
    println!("  launchctl bootout gui/{uid}/{AGENT_LABEL}");
    Ok(())
}

pub const ROOT_REFUSAL: &str = "tidymac: don't run it under sudo. As root, every upgrade writes root-owned \
files into your home (Homebrew cache, pipx venvs, rustup toolchains, ~/.cache) and later runs fail on \
them. Run it as yourself: --snapshots asks for the sudo password once, for tmutil only.";

/// Settle sudo once, before any task starts.
///
/// Children run with stdin on /dev/null and can never prompt, so the one
/// chance to type a password is here, in the foreground. sudo caches the
/// ticket per terminal session, which the sudo children stay in.
pub fn authenticate() -> bool {
    if !util::has("sudo") {
        return false;
    }
    if util::status_ok(&["sudo", "-n", "true"], 10) == Some(true) {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    println!("tidymac: deleting Time Machine snapshots needs root — sudo asks once, for tmutil only, or Ctrl-C to skip them.");
    util::sudo_validate()
}
