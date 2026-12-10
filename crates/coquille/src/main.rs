//! coquille (`cq`): a shell for the buche terminal. It speaks buche's protocol (JSON lines)
//! on the fd $BUCHE_FD names (3 if unset, when it's a socket): an ack, buche's welcome, then
//! its view as a state and patches (see view.rs); buche answers with what the user does.
//!
//! Without buche: `--stdout` prints the shell's own messages (its cells, before the view: see
//! protocol.rs), and `--view` the view's protocol messages; both read requests on stdin.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use coquille::Shell;
use coquille::channel::{ack, buche_fd, json_lines};
use coquille::fdio::{FdStream, dup_cloexec};
use coquille::protocol::SELF;
use coquille::util::terminal_size;
use coquille::view::{COLS, ROWS, View};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::Instant;

#[derive(Parser)]
#[command(name = "cq", version, about = "A shell for the Buche terminal")]
struct Cli {
    /// Run a command and exit
    #[arg(short = 'c', value_name = "COMMAND")]
    command: Option<String>,

    /// Read instructions from a JSONL file instead of running a command
    #[arg(long, value_name = "FILE")]
    play: Option<PathBuf>,

    /// Print the shell's own messages on stdout (no view), reading requests on stdin
    #[arg(long)]
    stdout: bool,

    /// Print the view's protocol messages on stdout (no handshake), reading buche's on stdin
    #[arg(long)]
    view: bool,
}

/// How often terminal output is drawn, at most, during a burst.
const FRAME: Duration = Duration::from_millis(16);

/// How long terminal output waits for more before it's drawn: a program's redraw comes in several
/// reads (a PTY's are small), and drawn after the first, half of it shows for a frame. (Programs
/// that say where theirs start and end, synchronized updates, are drawn whole anyway: screen.rs.)
const SETTLE: Duration = Duration::from_millis(3);

/// Read JSON lines from `input` into `tx` (lines that aren't JSON are skipped).
async fn read_messages(input: impl AsyncRead + Unpin, tx: mpsc::UnboundedSender<Value>) {
    json_lines(input, |message| std::future::ready(tx.send(message).is_ok())).await
}

/// A task writing each message it gets as a line on `output`.
fn writer(mut output: Box<dyn AsyncWrite + Unpin>) -> (mpsc::UnboundedSender<Value>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let task = tokio::task::spawn_local(async move {
        while let Some(message) = rx.recv().await {
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if output.write_all(&line).await.is_err() || output.flush().await.is_err() {
                return;
            }
        }
    });
    (tx, task)
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let fd = buche_fd().filter(|_| !cli.stdout && !cli.view);

    // Requests for the shell: the command given, a file played, or what buche (or stdin) says
    // (through the view, unless --stdout).
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Value>();
    let (shell_tx, mut shell_rx) = mpsc::unbounded_channel::<Value>();
    // What the other side says (buche, or stdin), raw.
    let (peer_tx, mut peer_rx) = mpsc::unbounded_channel::<Value>();

    let output: Box<dyn AsyncWrite + Unpin> = match fd {
        Some(fd) => Box::new(FdStream::new(dup_cloexec(fd)?)?),
        None => Box::new(tokio::io::stdout()),
    };
    let (out, out_task) = writer(output);
    let input: Box<dyn AsyncRead + Unpin> = match fd {
        Some(fd) => Box::new(FdStream::new(dup_cloexec(fd)?)?),
        None => Box::new(tokio::io::stdin()),
    };

    if let Some(text) = &cli.command {
        // Submit the command the way the terminal would.
        let _ = in_tx.send(json!({ "type": "command", "action": { "builtin": "submit" }, "to": SELF, "text": text }));
    } else if let Some(play) = &cli.play {
        let file = tokio::fs::File::open(play)
            .await
            .map_err(|e| anyhow::anyhow!("{}: {e}", play.display()))?;
        tokio::task::spawn_local(read_messages(file, in_tx.clone()));
    }
    let reading = cli.command.is_none() && cli.play.is_none();
    if reading || fd.is_some() {
        tokio::task::spawn_local(read_messages(input, peer_tx));
    }

    let (cols, rows) = if cli.stdout {
        terminal_size(libc::STDOUT_FILENO)
    } else {
        (COLS, ROWS)
    };
    let shell = Shell::new(shell_tx, cols, rows);
    // (buche measures new commands' cells: they start at that size.)
    shell.set_measured(fd.is_some());

    // (Requests go on only while reading: otherwise the shell's input ends with what was given.)
    let requests = reading.then_some(in_tx);
    if cli.stdout {
        // The shell's messages as they are; requests from stdin as they are.
        let relay = tokio::task::spawn_local(async move {
            loop {
                tokio::select! {
                    m = shell_rx.recv() => match m {
                        Some(m) => { let _ = out.send(m); }
                        None => return,
                    },
                    Some(m) = peer_rx.recv(), if reading => {
                        if let Some(tx) = &requests { let _ = tx.send(m); }
                    }
                }
            }
        });
        shell.run(in_rx).await;
        let _ = relay.await;
        let _ = out_task.await;
        return Ok(());
    }

    // The handshake: our ack, then buche's welcome (what comes before it is not for us).
    if fd.is_some() {
        let _ = out.send(ack(Value::Null));
        loop {
            match peer_rx.recv().await {
                Some(m) if m["type"] == "welcome" => break,
                Some(_) => continue,
                None => anyhow::bail!("buche closed the channel before its welcome"),
            }
        }
    }

    let mut view = View::new();
    let _ = out.send(json!({ "type": "state", "state": view.state() }));
    let relay = tokio::task::spawn_local(async move {
        let mut last = Instant::now() - FRAME;
        let mut peer_open = true;
        // (Since when terminal output waits to be drawn.)
        let mut since: Option<Instant> = None;
        loop {
            let (pending, only_frames) = view.pending();
            since = if pending { Some(since.unwrap_or_else(Instant::now)) } else { None };
            let due = if only_frames { (last + FRAME).max(since.unwrap_or_else(Instant::now) + SETTLE) } else { Instant::now() };
            // (A program's synchronized update not ended in time: given up, what it held drawn.)
            let sync = view.sync_deadline().map(Instant::from_std);
            tokio::select! {
                biased;
                m = shell_rx.recv() => match m {
                    Some(m) => view.outgoing(&m),
                    None => break,
                },
                m = peer_rx.recv(), if peer_open => match m {
                    Some(m) if m["type"] == "message" => {
                        let scope: Vec<String> = m["scope"].as_array().into_iter().flatten()
                            .filter_map(|s| s.as_str().map(str::to_owned)).collect();
                        view.incoming(&scope, &m["data"]);
                    }
                    // (A library file's content, by hash: the shell reads it again, if it vouched for
                    // it; its answer comes back as a `library_content` (view.rs).)
                    // (A blob's bytes, by range, for a scope (`req`: blob.rs); else a library
                    // file's whole content.)
                    // (A stream of ours (blob.rs: `forward`), asked by the shell relaying us, as it asks
                    // a process: `req` "up:<id>", for its answer to go back to it as a process's.)
                    Some(m) if m["type"] == "want" && m.get("blob").is_some() => {
                        if let Some(tx) = &requests {
                            let id = m["id"].as_str().map_or_else(|| m["id"].to_string(), str::to_owned);
                            let _ = tx.send(json!({ "type": "blob_fetch", "to": SELF, "hash": m["blob"], "range": m["range"], "req": format!("up:{id}"), "relayed": true }));
                        }
                    }
                    Some(m) if m["type"] == "want" && m.get("req").is_some() => {
                        if let Some(tx) = &requests {
                            let _ = tx.send(json!({ "type": "blob_fetch", "to": SELF, "hash": m["hash"], "range": m["range"], "req": m["req"], "scope": m["scope"] }));
                        }
                    }
                    Some(m) if m["type"] == "want" => {
                        if let (Some(tx), Some(hash)) = (&requests, m["hash"].as_str()) {
                            let _ = tx.send(json!({ "type": "library_fetch", "to": SELF, "hash": hash, "request_id": hash }));
                        }
                    }
                    Some(m) if m["type"] == "close" => {
                        if let Some(tx) = &requests { let _ = tx.send(json!({ "type": "shutdown", "to": SELF })); }
                    }
                    Some(_) => {}
                    None => {
                        peer_open = false;
                        if let Some(tx) = &requests { let _ = tx.send(json!({ "type": "shutdown", "to": SELF })); }
                    }
                },
                _ = tokio::time::sleep_until(sync.unwrap_or(due)), if sync.is_some() => view.expire_syncs(),
                _ = tokio::time::sleep_until(due), if pending => {
                    for m in view.flush() {
                        let _ = out.send(m);
                    }
                    last = Instant::now();
                }
            }
            for request in view.take_requests() {
                if let Some(tx) = &requests {
                    let _ = tx.send(request);
                }
            }
        }
        for m in view.flush() {
            let _ = out.send(m);
        }
    });
    shell.run(in_rx).await;
    let _ = relay.await;
    let _ = out_task.await;
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let local = tokio::task::LocalSet::new();
    match local.block_on(&runtime, run(cli)) {
        // (Without waiting for what is still running: daemons, a stuck reader...)
        Ok(()) => std::process::exit(0),
        Err(err) => {
            eprintln!("cq: {err:#}");
            std::process::exit(1);
        }
    }
}
