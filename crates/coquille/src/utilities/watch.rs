//! watch: run a command, and whenever the files it uses change, kill it and
//! run it again, its terminal cleared (under buche: its output starts over,
//! blank).
//!
//!   watch python plot.py            # watches plot.py (the arguments that exist)
//!   watch -f src -f data make demo  # watches src and data
//!   watch --restart --cooldown 2 --throttle 5 ./server   # keep it up, gently
//!   watch --every 60 make check     # run it every minute, files or not
//!
//! When it runs again:
//!  - after the watched files change, and have stayed unchanged for
//!    --debounce seconds: right away (it is killed if it still runs);
//!  - with --restart, after it ended on its own (or crashed): --cooldown
//!    seconds later;
//!  - either way, never less than --throttle seconds after it last started.
//!
//! --every N is --restart --throttle N: it runs again every N seconds, whether
//! or not anything changed. With --restart (so with --every too) it needs no
//! files to watch; give some with -f to have both.
//!
//! Under buche, its terminal is cleared (screen and scrollback) just before it
//! starts again: until then, it shows how its last run ended.
//!
//! The command shares our fd 3 (buche's channel, $BUCHE_FD), which we never
//! claim ourselves: each run claims it anew if it speaks there (buche takes a
//! new claimant once the previous one is dead). A UI state a run drew stays
//! until another run sends one: a run that draws none leaves the last one up.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use coquille::channel::{buche_fd, write_all};
use notify::{EventKind, RecursiveMode, Watcher};

#[derive(Parser)]
#[command(
    name = "watch",
    about = "Run a command, and run it again whenever the files it uses change"
)]
struct Cli {
    /// Files (or directories) to watch; by default, the command's arguments
    /// that are existing paths. Not needed with --restart
    #[arg(short, long = "files", value_name = "FILE")]
    files: Vec<PathBuf>,

    /// Also run it again after it ends on its own, or crashes; no files to
    /// watch are needed
    #[arg(long)]
    restart: bool,

    /// Wait for the files to stay unchanged this many seconds before running
    /// it again
    #[arg(long, value_name = "SECONDS", default_value = "0.05", value_parser = seconds)]
    debounce: Duration,

    /// With --restart: wait this many seconds after it ended to run it again
    #[arg(long, value_name = "SECONDS", default_value = "0", value_parser = seconds)]
    cooldown: Duration,

    /// Never start it less than this many seconds after its previous start
    #[arg(long, value_name = "SECONDS", value_parser = seconds)]
    throttle: Option<Duration>,

    /// Like --restart --throttle: run it again every this many seconds, the
    /// files having changed or not
    #[arg(long, value_name = "SECONDS", value_parser = seconds)]
    every: Option<Duration>,

    /// The command to run
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    prog: Vec<String>,
}

/// A duration in seconds, as given on the command line (e.g. 0.5).
fn seconds(text: &str) -> Result<Duration, String> {
    let n: f64 = text
        .parse()
        .map_err(|_| format!("{text:?} is not a number of seconds"))?;
    Duration::try_from_secs_f64(n).map_err(|_| format!("{text:?} is not a number of seconds, 0 or more"))
}

/// How often to check whether the command is still running.
const POLL: Duration = Duration::from_millis(50);

/// Clear the terminal the command writes to (our stdout), screen and
/// scrollback, and home the cursor, for its next run to start blank. Only
/// under buche (with a channel): elsewhere, the terminal is left alone.
fn reset() {
    if buche_fd().is_some() {
        write_all(1, b"\x1b[H\x1b[2J\x1b[3J");
    }
}

fn run(prog: &[String]) -> Result<Child> {
    Command::new(&prog[0])
        .args(&prog[1..])
        .spawn()
        .with_context(|| prog[0].clone())
}

fn main() {
    if let Err(err) = watch(Cli::parse()) {
        eprintln!("watch: {err:#}");
        std::process::exit(1);
    }
}

fn watch(mut cli: Cli) -> Result<()> {
    // --every N is --restart --throttle N (an explicit --throttle still wins).
    if cli.every.is_some() {
        cli.restart = true;
    }
    let throttle = cli.throttle.or(cli.every).unwrap_or_default();

    let files: Vec<PathBuf> = if cli.files.is_empty() {
        cli.prog.iter().map(PathBuf::from).filter(|p| p.exists()).collect()
    } else {
        cli.files.clone()
    };
    if files.is_empty() && !cli.restart {
        bail!(
            "nothing to watch: give files with -f, or name existing files in the command (--restart and --every need none)"
        );
    }

    let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
    let mut watcher = notify::recommended_watcher(tx)?;
    for file in &files {
        watcher
            .watch(Path::new(file), RecursiveMode::Recursive)
            .with_context(|| file.display().to_string())?;
    }

    let mut child = Some(run(&cli.prog)?);
    let mut last_start = Instant::now();
    // When the files will have been quiet for long enough (after a change).
    let mut quiet_at: Option<Instant> = None;
    // When it is to run again (before throttling), if it is.
    let mut restart_at: Option<Instant> = None;

    loop {
        // Wait for a change, or until the next thing to do (or to check on
        // the command, while it runs).
        let start_at = restart_at.map(|at| at.max(last_start + throttle));
        let next = [quiet_at, start_at, child.as_ref().map(|_| Instant::now() + POLL)]
            .into_iter()
            .flatten()
            .min();
        // (Never busy-wait for a moment less than a poll away.)
        let next = next.map(|at| at.max(Instant::now() + POLL));
        let event = match next {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match event {
            Ok(Ok(event)) if !matches!(event.kind, EventKind::Access(_)) => {
                quiet_at = Some(Instant::now() + cli.debounce);
            }
            Ok(Ok(_)) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Err(err)) => eprintln!("watch: {err}"),
            Err(RecvTimeoutError::Disconnected) => bail!("the file watcher stopped"),
        }
        let now = Instant::now();

        // It ended on its own (or crashed).
        if let Some(proc) = &mut child
            && proc.try_wait().ok().flatten().is_some()
        {
            child = None;
            if cli.restart {
                restart_at = Some(now + cli.cooldown);
            }
        }

        // The files changed, and have been quiet since: end it, to run again
        // right away (no cooldown: it was asked for).
        if quiet_at.is_some_and(|at| now >= at) {
            quiet_at = None;
            if let Some(mut proc) = child.take() {
                let _ = proc.kill();
                let _ = proc.wait();
            }
            restart_at = Some(now);
        }

        if let Some(at) = restart_at
            && now >= at.max(last_start + throttle)
        {
            restart_at = None;
            reset();
            last_start = Instant::now();
            match run(&cli.prog) {
                Ok(proc) => child = Some(proc),
                Err(err) => {
                    eprintln!("watch: {err:#}");
                    // It never started: take it as a run that ended at once,
                    // so --restart tries it again after the cooldown (without
                    // it, there is nothing to do before the next change).
                    if cli.restart {
                        restart_at = Some(last_start + cli.cooldown);
                    }
                }
            }
        }
    }
}
