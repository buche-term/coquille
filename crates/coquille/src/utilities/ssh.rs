//! `+ssh HOST` (built as `cq-ssh`, see resources/+ssh): open a cq session on
//! a remote host, through stdembed.
//!
//! Equivalent to `stdembed -u ssh -t HOST "bash -lc 'stdembed -w cq'"`, but
//! first checks that coquille's cq and stdembed exist on the remote. If they
//! do not, it offers to install this release of coquille (cq, stdembed, sel,
//! watch, +ssh/cq-ssh) into `~/.local/bin` on the remote, using the GitHub
//! release archive that matches the remote's OS and architecture. The archive
//! is downloaded locally and streamed over ssh, so the remote needs no
//! internet access.
//!
//! Under buche (a channel on fd 3, $BUCHE_FD), everything `+ssh` has to say
//! (the prompt, the progress, errors) is drawn in its command's cell, a
//! confined component (`cq-install`) and its state, never on stdout/stderr,
//! which belong to the remote session. It claims the channel only if it has
//! something to show. It then execs stdembed (same pid), which carries the
//! channel over to the remote cq: that one's ack, which stdembed rewrites to
//! our pid, takes the claim over, and its state replaces the dialog's.
//! Without a channel, it falls back to the terminal.

use std::cell::{Cell, RefCell};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio, exit};
use std::time::{Duration, Instant};

use coquille::channel::{buche_fd, claim, wait_fd, write_line};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

const USAGE: &str = "usage: +ssh HOST

Open a cq session on HOST (through stdembed). If cq is missing on HOST,
offer to install coquille into ~/.local/bin there.";

// Remote scripts run as `bash -lc '...'` or `sh -c '...'` from the user's
// login shell, whatever it is (bash, zsh, fish, csh...). To keep the quoting
// portable, they contain no single quotes, no `!` and no newlines.

/// Prints `CQPROBE <os> <arch> <status>`, where status is:
///  - `local`: cq and stdembed are in ~/.local/bin, where we install them
///    (preferred, wherever ~/.local/bin is on the PATH, if at all);
///  - `path`: coquille's cq, and stdembed, are on the login PATH;
///  - `missing`: neither.
///
/// A `cq` on the PATH is only taken if it is coquille's: some other program
/// may go by that name. It is recognised by a string in its binary (see
/// `about` in main.rs), without running it.
const PROBE: &str = concat!(
    "d=\"$HOME/.local/bin\"; ",
    "if [ -x \"$d/cq\" ] && [ -x \"$d/stdembed\" ]; then s=local; ",
    "else c=$(command -v cq); e=$(command -v stdembed); s=missing; ",
    "if [ -n \"$c\" ] && [ -n \"$e\" ] && [ -f \"$c\" ] && grep -q \"A shell for the Buche terminal\" \"$c\"; ",
    "then s=path; fi; fi; ",
    "echo CQPROBE \"$(uname -s)\" \"$(uname -m)\" $s",
);

/// Reads a .tar.xz on stdin and moves the executables it contains (under the
/// archive's top directory) into ~/.local/bin.
const INSTALL: &str = concat!(
    "d=\"$HOME/.local/bin\"; t=\"$d/.cq-install-$$\"; ",
    "mkdir -p \"$t\" && tar -xJf - -C \"$t\" && ",
    "for f in \"$t\"/*/*; do if [ -f \"$f\" ] && [ -x \"$f\" ]; then mv -f \"$f\" \"$d/\" || exit 1; fi; done; ",
    "s=$?; rm -rf \"$t\"; exit $s",
);

const RUN_ON_PATH: &str = "stdembed -w cq";
const RUN_LOCAL: &str = "PATH=\"$HOME/.local/bin:$PATH\" stdembed -w cq";

/// Options that let the probe, the install and the session share a single
/// ssh connection, so that the user authenticates only once.
fn control_opts() -> [&'static str; 6] {
    [
        "-o",
        "ControlMaster=auto",
        // /tmp rather than $TMPDIR: socket paths are limited to ~100 bytes.
        "-o",
        "ControlPath=/tmp/cq-ssh-%C",
        "-o",
        "ControlPersist=120",
    ]
}

fn ssh(host: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(control_opts());
    cmd.arg(host);
    cmd
}

fn shell(kind: &str, script: &str) -> String {
    format!("{kind} -c '{script}'")
}

/// Runs a helper (ssh, curl) whose own output is ours to report: stdin
/// closed, stdout and stderr captured.
fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
}

/// What a finished helper wrote on stderr (for error reports).
fn stderr_of(child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut text);
    }
    text.trim().to_owned()
}

enum Status {
    OnPath,
    Local,
    Missing,
}

fn probe(ui: &Ui, host: &str) -> (String, String, Status) {
    let out = quiet(ssh(host).arg(shell("bash -l", PROBE)))
        .output()
        .unwrap_or_else(|e| ui.fail("Could not run ssh", e.to_string()));
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if !out.status.success() {
        ui.fail(format!("Could not connect to {host}"), stderr);
    }
    // The login profile may print things of its own: look for our line.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(line) = stdout.lines().rev().find_map(|l| l.trim().strip_prefix("CQPROBE ")) else {
        ui.fail(format!("Unexpected answer from {host}"), format!("{stdout}{stderr}"));
    };
    let parts: Vec<&str> = line.split_whitespace().collect();
    let [os, arch, status] = parts[..] else {
        ui.fail(format!("Unexpected answer from {host}"), line.to_owned());
    };
    let status = match status {
        "path" => Status::OnPath,
        "local" => Status::Local,
        _ => Status::Missing,
    };
    (os.to_string(), arch.to_string(), status)
}

/// dist's configuration, which lists the release targets (`targets`).
const DIST_CONFIG: &str = include_str!("../../../../dist-workspace.toml");

/// The targets there are releases for (Rust target triples): `targets` in
/// DIST_CONFIG (a one-line list of quoted strings, as dist writes it).
fn release_targets() -> Vec<&'static str> {
    let line = DIST_CONFIG
        .lines()
        .find_map(|l| l.trim().strip_prefix("targets")?.trim_start().strip_prefix('='));
    line.unwrap_or_default().split('"').skip(1).step_by(2).collect()
}

/// The release target for a `uname -s` / `uname -m` pair: the first listed
/// for that architecture and OS.
fn target_for(os: &str, arch: &str) -> Option<&'static str> {
    let arch = match arch {
        "amd64" => "x86_64",
        "arm64" => "aarch64",
        arch => arch,
    };
    let os = match os {
        "Linux" => "-linux-",
        "Darwin" => "-apple-darwin",
        _ => return None,
    };
    let for_host = |rest: &str| rest.starts_with('-') && rest.contains(os);
    release_targets()
        .into_iter()
        .find(|t| t.strip_prefix(arch).is_some_and(for_host))
}

/// Where `+ssh` speaks: its command's cell in buche (through the channel,
/// `gui`), or the terminal when there is no channel.
struct Ui {
    gui: Option<Gui>,
    /// The stage last shown, and when (to throttle progress).
    last_label: RefCell<String>,
    last_update: Cell<Option<Instant>>,
}

struct Gui {
    fd: RawFd,
    /// Whether we claimed the channel (and sent our component) yet.
    open: Cell<bool>,
    /// The dialog's node, as last sent (see COMPONENT).
    state: RefCell<Value>,
}

/// The dialog's component. Its node: `phase` ("prompt", "progress" or
/// "message"); for the prompt, `host`, `version`, `target`; for the
/// progress, `label`, `done`, `total` (bytes, if known); for a message,
/// `title`, `detail`, `error`. The prompt's buttons send `{action:
/// "install"}` or `{action: "cancel"}` (Install has the focus: Enter
/// installs; Escape cancels).
const COMPONENT_NAME: &str = "cq-install";
const COMPONENT: &str = r#"{
  render(n, ctx) {
    const h = ctx.h;
    const mb = (x) => (x / 1048576).toFixed(1);
    if (n.phase === "message") {
      return h("div", { class: n.error ? "cq-install message error" : "cq-install message" },
        h("h1", null, n.title || ""),
        n.detail ? h("pre", null, n.detail) : null);
    }
    if (n.phase === "progress") {
      const known = n.total > 0 && n.done != null;
      const pct = known ? Math.min(100, (100 * n.done) / n.total) : 0;
      return h("div", { class: "cq-install" },
        h("div", { class: "stage" },
          h("span", { class: "label" }, n.label || ""),
          h("span", { class: "amount" }, known ? `${mb(n.done)} / ${mb(n.total)} MB` : "")),
        h("div", { class: known ? "bar" : "bar indeterminate" },
          h("div", { class: "fill", style: known ? { width: `${pct}%` } : {} })));
    }
    const install = () => ctx.send({ action: "install" });
    const cancel = () => ctx.send({ action: "cancel" });
    const onKeyDown = ctx.on((e) => { if (e.key === "Escape") cancel(); }, { prevent: ["Escape"] });
    return h("div", { class: "cq-install", onKeyDown },
      h("h1", null, "cq is not installed on ", h("code", null, n.host || "")),
      h("p", null, "Install coquille ", n.version || "", " (", h("code", null, n.target || ""), ") into ",
        h("code", null, "~/.local/bin"), " on that host? The release is downloaded here and copied over ssh."),
      h("ul", { class: "tools" }, ...["cq", "stdembed", "sel", "watch", "+ssh"].map((t) => h("li", { key: t }, t))),
      h("div", { class: "buttons" },
        h("button", { class: "primary", focus: 1, onClick: install }, "Install"),
        h("button", { onClick: cancel }, "Cancel"),
        h("span", { class: "hint" }, "Enter to install, Escape to cancel")));
  },
  style: `
    .cq-install {
      --muted: var(--bu-muted, color-mix(in srgb, currentColor 60%, transparent));
      --line: var(--bu-border, color-mix(in srgb, currentColor 18%, transparent));
      --accent: var(--bu-accent, #3b82f6);
      --danger: var(--bu-err, #e5484d);
      color: var(--bu-fg, CanvasText);
      font-family: var(--bu-font-sans, system-ui, -apple-system, "Segoe UI", sans-serif);
      font-size: 13px; line-height: 1.45;
      padding: 12px 14px; max-width: 640px;
    }
    h1 { font-size: 14px; font-weight: 600; margin: 0 0 4px; }
    p { margin: 0 0 10px; color: var(--muted); }
    code, pre { font-family: var(--bu-font-mono, ui-monospace, SFMono-Regular, Menlo, monospace); font-size: 12px; }
    code { color: var(--bu-fg, CanvasText); }
    .tools { display: flex; flex-wrap: wrap; gap: 4px; margin: 0 0 12px; padding: 0; list-style: none; }
    .tools li { border: 1px solid var(--line); border-radius: 4px; padding: 0 6px; }
    .buttons { display: flex; gap: 8px; align-items: center; }
    button {
      font: inherit; padding: 4px 14px; border-radius: 5px; cursor: pointer;
      border: 1px solid var(--line); background: transparent; color: inherit;
    }
    button.primary { background: var(--accent); border-color: var(--accent); color: white; }
    button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
    .hint { color: var(--muted); font-size: 12px; }
    .stage { display: flex; justify-content: space-between; gap: 12px; margin-bottom: 6px; }
    .amount { color: var(--muted); font-variant-numeric: tabular-nums; }
    .bar { height: 6px; border-radius: 3px; background: var(--line); overflow: hidden; }
    .fill { height: 100%; width: 0; background: var(--accent); transition: width 0.15s linear; }
    .bar.indeterminate .fill { width: 30%; animation: cq-slide 1.1s ease-in-out infinite; }
    @keyframes cq-slide { from { transform: translateX(-100%); } to { transform: translateX(340%); } }
    .message.error h1 { color: var(--danger); }
    pre {
      margin: 6px 0 0; padding: 8px 10px; border-radius: 5px; border: 1px solid var(--line);
      white-space: pre-wrap; word-break: break-word; max-height: 240px; overflow: auto;
    }
  `
}"#;

const THROTTLE: Duration = Duration::from_millis(100);

/// Reads one line from a file descriptor, a byte at a time: whatever
/// follows it is left for stdembed, which takes the channel over afterwards.
fn read_line(fd: RawFd) -> Option<String> {
    let mut line = Vec::new();
    loop {
        let mut byte = 0u8;
        let n = unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
        match n {
            1 if byte == b'\n' => return Some(String::from_utf8_lossy(&line).into_owned()),
            1 => line.push(byte),
            0 => return None,
            _ => match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => wait_fd(fd, libc::POLLIN),
                _ => return None,
            },
        }
    }
}

fn mb(n: u64) -> f64 {
    n as f64 / 1048576.0
}

impl Ui {
    fn new() -> Ui {
        Ui {
            gui: buche_fd().map(|fd| Gui {
                fd,
                open: Cell::new(false),
                state: RefCell::new(json!({ "$component": COMPONENT_NAME })),
            }),
            last_label: RefCell::new(String::new()),
            last_update: Cell::new(None),
        }
    }

    /// Sets `fields` in the dialog's node and sends it (claiming the
    /// channel and declaring the component first, the first time). The tab
    /// says `label`.
    fn show(&self, label: &str, fields: Value) {
        let Some(gui) = &self.gui else { return };
        if !gui.open.replace(true) {
            // (We take the messages: the prompt's clicks.)
            claim(Value::Null);
            let components = json!({ "type": "components", "components": { COMPONENT_NAME: COMPONENT } });
            write_line(gui.fd, &components.to_string());
        }
        let mut state = gui.state.borrow_mut();
        state["$tab"] = json!({ "label": label });
        if let (Value::Object(state), Value::Object(fields)) = (&mut *state, fields) {
            state.extend(fields);
        }
        write_line(gui.fd, &json!({ "type": "state", "state": &*state }).to_string());
    }

    /// The tab's label while the dialog is up.
    fn label(host: &str) -> String {
        format!("+ssh {host}")
    }

    /// Asks whether to install; true to go ahead.
    fn confirm(&self, host: &str, target: &str) -> bool {
        let Some(gui) = &self.gui else {
            return confirm_tty(&format!(
                "cq is not installed on {host}. Install coquille v{VERSION} ({target}) into ~/.local/bin there?"
            ));
        };
        self.show(
            &Self::label(host),
            json!({ "phase": "prompt", "host": host, "version": format!("v{VERSION}"), "target": target }),
        );
        // Wait for a click (other lines, buche's welcome say, are not ours).
        while let Some(line) = read_line(gui.fd) {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["type"] != "message" {
                continue;
            }
            match message["data"]["action"].as_str() {
                Some("install") => return true,
                Some("cancel") => return false,
                _ => {}
            }
        }
        false
    }

    /// Shows a stage of the installation, with how far along it is, when
    /// that is known (at most ten updates a second, but for a new stage or
    /// its end).
    fn progress(&self, label: &str, done: Option<u64>, total: Option<u64>) {
        let mut last = self.last_label.borrow_mut();
        let finished = matches!((done, total), (Some(d), Some(t)) if d >= t);
        let new_stage = *last != label;
        if !new_stage && !finished && self.last_update.get().is_some_and(|t| t.elapsed() < THROTTLE) {
            return;
        }
        self.last_update.set(Some(Instant::now()));
        let first = last.is_empty();
        *last = label.to_owned();
        drop(last);
        if let Some(gui) = &self.gui {
            let host = gui.state.borrow()["host"].as_str().unwrap_or_default().to_owned();
            self.show(
                &Self::label(&host),
                json!({ "phase": "progress", "label": label, "done": done, "total": total }),
            );
            return;
        }
        if new_stage && !first {
            eprintln!();
        }
        match (done, total) {
            (Some(d), Some(t)) if t > 0 => {
                let width = 30;
                let filled = ((d.min(t) * width) / t) as usize;
                let bar = "#".repeat(filled) + &"-".repeat(width as usize - filled);
                eprint!("\r+ssh: {label} [{bar}] {:.1}/{:.1} MB", mb(d), mb(t));
            }
            _ => eprint!("\r+ssh: {label}"),
        }
        let _ = std::io::stderr().flush();
    }

    /// Ends the dialog, if any, with a note (`title`): the installation
    /// done (to stay up until the remote cq draws over it), or cancelled.
    fn finish(&self, title: &str) {
        match &self.gui {
            Some(gui) => {
                if gui.open.get() {
                    let host = gui.state.borrow()["host"].as_str().unwrap_or_default().to_owned();
                    self.show(
                        &Self::label(&host),
                        json!({ "phase": "message", "title": title, "detail": "", "error": false }),
                    );
                }
            }
            None => {
                if !self.last_label.borrow().is_empty() {
                    eprintln!();
                    self.last_label.borrow_mut().clear();
                }
            }
        }
    }

    /// Drops what is still pending for us on the channel (buche's welcome,
    /// a late click...) before stdembed takes it over and passes what comes
    /// on to the remote cq. Waits until the channel has been quiet for a
    /// moment (at most a second).
    fn drain(&self) {
        let Some(gui) = &self.gui else { return };
        if !gui.open.get() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            let mut pfd = libc::pollfd {
                fd: gui.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pfd, 1, 150) } <= 0 || read_line(gui.fd).is_none() {
                return;
            }
        }
    }

    /// Shows a final message (made to stay) and exits with `code`.
    fn message(&self, title: &str, detail: &str, code: i32) -> ! {
        let error = code != 0;
        match &self.gui {
            Some(_) => {
                let label = if error { "+ssh: error" } else { "+ssh" };
                // (Drawn as it is once we have ended: not veiled.)
                self.show(
                    label,
                    json!({ "phase": "message", "title": title, "detail": detail, "error": error, "$statusAware": true }),
                );
            }
            None => {
                self.finish("");
                let text = if detail.is_empty() {
                    title.to_owned()
                } else {
                    format!("{title}\n{detail}")
                };
                if error {
                    eprintln!("+ssh: {text}");
                } else {
                    println!("{text}");
                }
            }
        }
        exit(code)
    }

    fn fail(&self, title: impl std::fmt::Display, detail: impl std::fmt::Display) -> ! {
        self.message(&title.to_string(), &detail.to_string(), 1)
    }
}

fn confirm_tty(question: &str) -> bool {
    // Ask on the terminal itself, whatever stdin is.
    let Ok(tty) = fs::OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        return false;
    };
    let mut out = &tty;
    let _ = write!(out, "{question} [Y/n] ");
    let _ = out.flush();
    let mut answer = String::new();
    if BufReader::new(&tty).read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes")
}

/// The size of what `url` points to (after redirections), if the server
/// says.
fn content_length(url: &str) -> Option<u64> {
    let out = quiet(Command::new("curl").args(["-sfIL", url])).output().ok()?;
    let headers = String::from_utf8_lossy(&out.stdout);
    headers.lines().rev().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())?
    })
}

/// Downloads `url` to `dest`, showing progress under `label`.
fn curl(ui: &Ui, label: &str, url: &str, dest: &Path) {
    let total = content_length(url);
    let mut child = quiet(Command::new("curl").args(["-sSfL", "-o"]).arg(dest).arg(url))
        .spawn()
        .unwrap_or_else(|e| ui.fail("Could not run curl", e));
    let status = loop {
        let done = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        ui.progress(label, Some(done), total);
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(THROTTLE),
            Err(e) => ui.fail("curl failed", e),
        }
    };
    if !status.success() {
        ui.fail("Download failed", format!("{url}\n{}", stderr_of(&mut child)));
    }
    if let (Ok(meta), Some(total)) = (fs::metadata(dest), total) {
        ui.progress(label, Some(meta.len()), Some(total));
    }
}

/// Downloads the release archive for `target` into `dir` and checks its
/// sha256. Returns the archive's path.
fn download(ui: &Ui, target: &str, dir: &Path) -> PathBuf {
    let name = format!("coquille-{target}.tar.xz");
    let base = format!("{REPOSITORY}/releases/download/v{VERSION}");
    let archive = dir.join(&name);
    let sumfile = dir.join(format!("{name}.sha256"));
    curl(ui, &format!("Downloading {name}"), &format!("{base}/{name}"), &archive);
    ui.progress("Verifying checksum", None, None);
    curl(ui, "Verifying checksum", &format!("{base}/{name}.sha256"), &sumfile);

    let expected = fs::read_to_string(&sumfile)
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_lowercase))
        .unwrap_or_else(|| ui.fail("Could not read the checksum file", sumfile.display()));
    let data = fs::read(&archive).unwrap_or_else(|e| ui.fail(format!("Could not read {name}"), e));
    let actual = hex::encode(Sha256::digest(&data));
    if actual != expected {
        ui.fail(
            format!("Checksum mismatch for {name}"),
            format!("expected {expected}\ngot      {actual}"),
        );
    }
    archive
}

/// Streams the archive to the remote, which unpacks it into ~/.local/bin.
fn upload(ui: &Ui, host: &str, archive: &Path) {
    let data = fs::read(archive).unwrap_or_else(|e| ui.fail(format!("Could not read {}", archive.display()), e));
    let total = data.len() as u64;
    let label = format!("Installing into ~/.local/bin on {host}");
    let mut child = quiet(ssh(host).arg(shell("sh", INSTALL)))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| ui.fail("Could not run ssh", e));
    let mut stdin = child.stdin.take().unwrap();
    let mut sent = 0u64;
    for chunk in data.chunks(64 * 1024) {
        ui.progress(&label, Some(sent), Some(total));
        if stdin.write_all(chunk).is_err() {
            break; // The remote gave up: its status says why.
        }
        sent += chunk.len() as u64;
    }
    ui.progress(&label, Some(sent), Some(total));
    drop(stdin);
    // Its output is small (errors, if anything): no risk of filling the pipes.
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    if !ok {
        ui.fail(format!("Installation on {host} failed"), stderr_of(&mut child));
    }
}

fn install(ui: &Ui, host: &str, target: &str) {
    let dir = env::temp_dir().join(format!("cq-ssh-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap_or_else(|e| ui.fail(format!("Could not create {}", dir.display()), e));
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let archive = download(ui, target, &dir);
    upload(ui, host, &archive);
}

/// The local stdembed: the one next to this executable, else from PATH.
fn local_stdembed() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("stdembed")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("stdembed"))
}

fn main() {
    let ui = Ui::new();
    let args: Vec<String> = env::args().skip(1).collect();
    let host = match &args[..] {
        [h] if h == "-h" || h == "--help" => ui.message("+ssh", USAGE, 0),
        [h] if !h.starts_with('-') => h.clone(),
        _ => ui.fail("Bad arguments", USAGE),
    };

    let (os, arch, status) = probe(&ui, &host);
    let run = match status {
        Status::OnPath => RUN_ON_PATH,
        Status::Local => RUN_LOCAL,
        Status::Missing => {
            let Some(target) = target_for(&os, &arch) else {
                ui.fail(
                    format!("cq is not installed on {host}"),
                    format!("There is no prebuilt release of coquille for {os}/{arch}."),
                );
            };
            if !ui.confirm(&host, target) {
                ui.finish("Installation cancelled");
                exit(1);
            }
            install(&ui, &host, target);
            ui.finish(&format!("Installed coquille v{VERSION} on {host}; starting cq there…"));
            ui.drain();
            RUN_LOCAL
        }
    };

    let err = Command::new(local_stdembed())
        .arg("-u")
        .arg("ssh")
        .args(control_opts())
        .arg("-t")
        .arg(&host)
        .arg(shell("bash -l", run))
        .exec();
    ui.fail("Could not run stdembed", err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_come_from_dist() {
        assert_eq!(target_for("Linux", "x86_64"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(target_for("Darwin", "arm64"), Some("aarch64-apple-darwin"));
        assert_eq!(target_for("Darwin", "x86_64"), None);
        // Every release has a host it is for, which `uname` names.
        let targets = release_targets();
        assert!(!targets.is_empty());
        for target in targets {
            let found = ["Linux", "Darwin"]
                .iter()
                .flat_map(|os| ["x86_64", "aarch64"].map(|arch| target_for(os, arch)))
                .any(|t| t == Some(target));
            assert!(found, "no `uname` for the release target {target} (see target_for)");
        }
    }
}
