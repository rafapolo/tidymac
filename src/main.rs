//! tidymac — macOS upgrade + cleanup TUI (tidy on Linux). Runs everything in
//! parallel with per-task progress bars.

// Helpers only the macOS task table uses.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod cmd;
mod common;
mod config;
mod engine;
mod fs;
mod headless;
mod report;
mod result;
mod scan;
mod tui;
mod util;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(not(target_os = "macos"))]
mod linux;
#[cfg(not(target_os = "macos"))]
use linux as platform;

use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;

use crate::engine::Task;

#[cfg(target_os = "macos")]
#[derive(Parser)]
#[command(name = "tidymac", version, about = "tidymac — macOS upgrade + cleanup.")]
struct Cli {
    /// Report what would be freed; delete nothing, run no commands
    #[arg(long)]
    dry_run: bool,
    /// No TUI, one line per task (for launchd/cron)
    #[arg(long)]
    headless: bool,
    /// Skip every upgrade, only clean
    #[arg(long)]
    clean_only: bool,
    /// Also delete Time Machine local snapshots (asks for the sudo password once)
    #[arg(long)]
    snapshots: bool,
    /// Do not write a JSON run report
    #[arg(long)]
    no_report: bool,
    /// Write a weekly launchd agent and exit
    #[arg(long)]
    install_agent: bool,
    /// Report installed apps by size, last use and Library data
    #[arg(long)]
    apps: bool,
    /// Move apps and their Library data to the Trash
    #[arg(long, value_name = "APP", num_args = 1..)]
    uninstall: Vec<String>,
    /// Move Library data of apps no longer installed to the Trash
    #[arg(long)]
    orphans: bool,
    /// Do not ask before --uninstall / --orphans move anything
    #[arg(long)]
    yes: bool,
    /// Also delete Claude Code session transcripts older than DAYS
    #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(u64).range(1..))]
    claude_history: Option<u64>,
}

#[cfg(not(target_os = "macos"))]
#[derive(Parser)]
#[command(name = "tidy", version, about = "tidy — Linux upgrade + cleanup.")]
struct Cli {
    /// Report what would be freed; delete nothing, run no commands
    #[arg(long)]
    dry_run: bool,
    /// No TUI, one line per task (for systemd/cron)
    #[arg(long)]
    headless: bool,
    /// Skip every root-only task instead of asking for a password
    #[arg(long)]
    no_sudo: bool,
    /// Do not write a JSON run report
    #[arg(long)]
    no_report: bool,
    /// Write a weekly systemd user timer and exit
    #[arg(long)]
    install_agent: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    config::set_dry_run(cli.dry_run);
    config::set_write_report(!cli.no_report);

    let mut tasks = match prepare(&cli) {
        Ok(tasks) => tasks,
        Err(code) => return code,
    };
    // Undocumented, for profiling: TIDY_ONLY=homesweep,rep_nodemods runs just those.
    if let Ok(only) = std::env::var("TIDY_ONLY") {
        let ids: Vec<&str> = only.split(',').map(str::trim).collect();
        tasks.retain(|t| ids.contains(&t.id.as_str()));
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = if cli.headless { rt.block_on(headless::run(tasks)) } else { rt.block_on(tui::run(tasks)) };
    // Don't wait on filesystem walks a quit left behind; child process groups
    // were already signalled when their tasks were dropped.
    rt.shutdown_timeout(Duration::from_millis(500));
    ExitCode::from(code as u8)
}

#[cfg(target_os = "macos")]
fn prepare(cli: &Cli) -> Result<Vec<Task>, ExitCode> {
    if config::euid() == 0 {
        eprintln!("{}", macos::agent::ROOT_REFUSAL);
        return Err(ExitCode::from(1));
    }
    if cli.install_agent {
        return Err(match macos::agent::install_agent() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("tidymac: could not write the agent: {e}");
                ExitCode::from(1)
            }
        });
    }
    if cli.apps {
        return Err(ExitCode::from(macos::apps::apps_report() as u8));
    }
    if !cli.uninstall.is_empty() {
        return Err(ExitCode::from(macos::apps::uninstall(&cli.uninstall, cli.yes) as u8));
    }
    if cli.orphans {
        return Err(ExitCode::from(macos::apps::orphans(cli.yes) as u8));
    }
    let mut tasks = macos::all_tasks();
    if cli.clean_only {
        tasks.retain(|t| t.subcategory != "Upgrades");
    }
    if cli.snapshots {
        tasks.push(macos::snapshots_task());
        if !cli.dry_run {
            config::set_sudo_ok(macos::agent::authenticate());
        }
    }
    if let Some(days) = cli.claude_history {
        config::set_claude_history_days(days);
        tasks.push(macos::claude_history_task());
    }
    Ok(tasks)
}

#[cfg(not(target_os = "macos"))]
fn prepare(cli: &Cli) -> Result<Vec<Task>, ExitCode> {
    config::set_sudo_ok(config::euid() == 0);
    if cli.install_agent {
        return Err(match linux::install_agent() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("tidy: could not write the timer: {e}");
                ExitCode::from(1)
            }
        });
    }
    if !cli.dry_run && !cli.no_sudo {
        config::set_sudo_ok(linux::authenticate());
    }
    Ok(linux::all_tasks())
}
