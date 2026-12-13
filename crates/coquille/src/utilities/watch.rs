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
//! --every N runs it again every N seconds, whether or not anything changed:
//! after it ends (as --restart --throttle N); or, under buche, if it is in
//! standby (it drew a view that is mostly looked at, and stays up to be used:
//! `$standby: true` in its state, a listing say), N seconds after it started:
//! it is ended then, to start again. A run still busy is left to finish. With
//! --restart or --every it needs no files to watch; give some with -f to have
//! both.
//!
//! Ending a run: SIGTERM first (a wrapper, `uv run` say, passes it on to the
//! program it started, which SIGKILL would leave behind, still holding the
//! channel), then SIGKILL if it is still there after a moment.
//!
//! Under buche, its terminal is cleared (screen and scrollback) just before it
//! starts again: until then, it shows how its last run ended.
//!
//! A change is a file's contents, size, permissions or identity changing:
//! not its access time (a run reading the files it lists), and not the same
//! change told twice.
//!
//! Each run gets a channel of its own as its fd 3 ($BUCHE_FD), which we relay
//! to ours, both ways, as is (watching what it says for `$standby`), and the
//! greeting ($BUCHE_CHANNEL) made to name it (the socket is new); we never
//! claim it ourselves: each run claims it anew if it speaks there (buche takes
//! a new claimant once the previous one is dead). A UI state a run drew stays
//! until another run sends one: a run that draws none leaves the last one up.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use clap::Parser;
use coquille::channel::{buche_fd, wait_fd, write_all};
use serde_json::Value;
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

    /// Run it again every this many seconds, the files having changed or not
    /// (ended first if it still runs)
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

/// How long a run has to end after SIGTERM, before SIGKILL.
const GRACE: Duration = Duration::from_secs(2);

/// End a run: SIGTERM, which a wrapper (`uv run`, a shell script exec'ing...)
/// passes on to the program it runs, then, if it is still there after GRACE,
/// SIGKILL. (SIGKILL straight away would kill the wrapper alone, and leave
/// its program running, still holding the channel: buche would refuse the
/// next run's claim.)
fn stop(proc: &mut Child) {
    if let Ok(pid) = i32::try_from(proc.id()) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let end = Instant::now() + GRACE;
        while Instant::now() < end {
            if proc.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let _ = proc.kill();
    let _ = proc.wait();
}

/// Clear the terminal the command writes to (our stdout), screen and
/// scrollback, and home the cursor, for its next run to start blank. Only
/// under buche (with a channel): elsewhere, the terminal is left alone.
fn reset() {
    if buche_fd().is_some() {
        write_all(1, b"\x1b[H\x1b[2J\x1b[3J");
    }
}

/// Our channel (buche's, $BUCHE_FD), relayed to each run's own: what a run
/// writes goes up as is, watched for `$standby`; what comes down goes to the
/// run there is now.
struct Relay {
    up: RawFd,
    /// The current run's end of its channel.
    down: Arc<Mutex<Option<UnixStream>>>,
}

impl Relay {
    fn new(up: RawFd) -> Relay {
        let down: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let to = down.clone();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let n = unsafe { libc::read(up, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    // (Between runs, or to a run that doesn't read: dropped.)
                    if let Some(s) = to.lock().unwrap().as_mut() {
                        let _ = s.write_all(&buf[..n as usize]);
                    }
                    continue;
                }
                if n == 0 {
                    return;
                }
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EAGAIN) => wait_fd(up, libc::POLLIN),
                    Some(libc::EINTR) => {}
                    _ => return,
                }
            }
        });
        Relay { up, down }
    }

    /// A new run's channel: the end to give it (its fd 3). What it writes goes
    /// up; `standby` says whether its last state is in standby.
    fn attach(&self, standby: Arc<AtomicBool>) -> Result<UnixStream> {
        let (ours, theirs) = UnixStream::pair()?;
        // (A run that doesn't read holds up nothing else for long.)
        ours.set_write_timeout(Some(Duration::from_secs(1)))?;
        let reader = ours.try_clone()?;
        *self.down.lock().unwrap() = Some(ours);
        let up = self.up;
        std::thread::spawn(move || {
            let mut lines = BufReader::new(reader);
            let mut line = Vec::new();
            loop {
                line.clear();
                match lines.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if let Some(on) = standby_in(&line) {
                            standby.store(on, Ordering::Relaxed);
                        }
                        write_all(up, &line);
                    }
                }
            }
        });
        Ok(theirs)
    }
}

/// Whether a line a run wrote puts it in standby (a `state` with `$standby:
/// true`; a `patch` setting it), takes it out (a state without it; a patch
/// removing it), or says nothing of it (None).
fn standby_in(line: &[u8]) -> Option<bool> {
    let message: Value = serde_json::from_slice(line).ok()?;
    match message.get("type")?.as_str()? {
        "state" => Some(message.get("state").and_then(|s| s.get("$standby")) == Some(&Value::Bool(true))),
        "patch" => {
            let mut said = None;
            for op in message.get("patch")?.as_array()? {
                let value = op.get("value");
                match (op.get("op").and_then(Value::as_str), op.get("path").and_then(Value::as_str)) {
                    (Some("add" | "replace"), Some("/$standby")) => said = Some(value == Some(&Value::Bool(true))),
                    (Some("remove"), Some("/$standby")) => said = Some(false),
                    (Some("add" | "replace"), Some("")) => {
                        said = Some(value.and_then(|v| v.get("$standby")) == Some(&Value::Bool(true)));
                    }
                    _ => {}
                }
            }
            said
        }
        _ => None,
    }
}

/// The greeting the router gave us ($BUCHE_CHANNEL), naming `channel` (a run's
/// own end) as its socket: a greeting naming another socket is stale, and a
/// run would think it isn't under buche.
fn greeting_for(channel: &UnixStream) -> Option<String> {
    let mut greeting: Value = serde_json::from_str(&std::env::var("BUCHE_CHANNEL").ok()?).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(channel.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    // (As the router does: dev_t as is, signed on some systems.)
    #[allow(clippy::unnecessary_cast)]
    let socket = serde_json::json!([st.st_dev as i64, st.st_ino as u64]);
    greeting.as_object_mut()?.insert("socket".into(), socket);
    Some(greeting.to_string())
}

/// What of a file says it changed: its inode's change time (contents,
/// permissions, a rename: not an access), size and identity; None if gone.
type Stamp = Option<(i64, i64, u64, u64)>;

fn stamp(path: &Path) -> Stamp {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((m.ctime(), m.ctime_nsec(), m.len(), m.ino()))
}

/// Whether an event's path changed: its stamp differs from the last one seen
/// (the same change told twice doesn't); one not seen yet, if it's gone, or
/// changed since `since` (an access to an old file doesn't count).
fn changed(stamps: &mut HashMap<PathBuf, Stamp>, path: &Path, since: (i64, i64)) -> bool {
    let now = stamp(path);
    match stamps.insert(path.to_owned(), now) {
        Some(before) => before != now,
        None => now.is_none_or(|(s, ns, _, _)| (s, ns) >= since),
    }
}

/// Start a run: with a channel of its own (relayed), under buche.
fn run(prog: &[String], relay: Option<&Relay>, standby: &Arc<AtomicBool>) -> Result<Child> {
    standby.store(false, Ordering::Relaxed);
    let mut command = Command::new(&prog[0]);
    command.args(&prog[1..]);
    let channel = relay.map(|r| r.attach(standby.clone())).transpose()?;
    if let (Some(r), Some(ch)) = (relay, &channel) {
        if let Some(greeting) = greeting_for(ch) {
            command.env("BUCHE_CHANNEL", greeting);
        }
        let (from, to) = (ch.as_raw_fd(), r.up);
        // (Its channel where ours is: dup2 leaves the copy open across exec.)
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(from, to) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command.spawn().with_context(|| prog[0].clone())
    // (Our copy of its end closes here: when it is done with it, we read the end.)
}

fn main() {
    if let Err(err) = watch(Cli::parse()) {
        eprintln!("watch: {err:#}");
        std::process::exit(1);
    }
}

fn watch(mut cli: Cli) -> Result<()> {
    // --every N is --restart --throttle N (an explicit --throttle still wins),
    // plus a run in standby N seconds after it started ended then.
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

    let relay = buche_fd().map(Relay::new);
    // The watched paths' stamps, as last seen (see `stamp`), and when we
    // started (what changed before is not news).
    let mut stamps: HashMap<PathBuf, Stamp> = HashMap::new();
    let since = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| (d.as_secs() as i64, i64::from(d.subsec_nanos())))
        .unwrap_or((0, 0));
    let standby = Arc::new(AtomicBool::new(false));
    let mut child = Some(run(&cli.prog, relay.as_ref(), &standby)?);
    let mut last_start = Instant::now();
    // When the files will have been quiet for long enough (after a change).
    let mut quiet_at: Option<Instant> = None;
    // When it is to run again (before throttling), if it is.
    let mut restart_at: Option<Instant> = None;

    loop {
        // Wait for a change, or until the next thing to do (or to check on
        // the command, while it runs).
        let start_at = restart_at.map(|at| at.max(last_start + throttle));
        // (--every: when a run in standby is due to end, to start again.)
        let due_at = cli.every.filter(|_| child.is_some() && standby.load(Ordering::Relaxed)).map(|n| last_start + n);
        let next = [quiet_at, start_at, due_at, child.as_ref().map(|_| Instant::now() + POLL)]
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
                // (A change only if a path's stamp differs from the last one
                // seen: not an access time, nor the same change told twice.)
                let mut any = false;
                for path in &event.paths {
                    any |= changed(&mut stamps, path, since);
                }
                if any {
                    quiet_at = Some(Instant::now() + cli.debounce);
                }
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

        // --every: it's time, and it still runs, in standby (only looked at):
        // end it, to run again. (Busy, it is left to finish.)
        if let Some(n) = cli.every
            && now >= last_start + n
            && standby.load(Ordering::Relaxed)
            && let Some(mut proc) = child.take()
        {
            stop(&mut proc);
            restart_at = Some(now);
        }

        // The files changed, and have been quiet since: end it, to run again
        // right away (no cooldown: it was asked for).
        if quiet_at.is_some_and(|at| now >= at) {
            quiet_at = None;
            if let Some(mut proc) = child.take() {
                stop(&mut proc);
            }
            restart_at = Some(now);
        }

        if let Some(at) = restart_at
            && now >= at.max(last_start + throttle)
        {
            restart_at = None;
            reset();
            last_start = Instant::now();
            match run(&cli.prog, relay.as_ref(), &standby) {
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
