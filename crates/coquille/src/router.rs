//! The new protocol's channel (fd 3), as the router at the other end of it
//! (see ~/bu/buche: new-protocol.md). First version: a process is its own
//! source and the terminal its only consumer (no pipelines between stages
//! yet). What it sends is drawn in a `ui` cell, its `$ui` view:
//!
//!   - `component` → `component`; `state` → `initial_state`; `patch` →
//!     `state_diff` (the ui's state is buche's: `sync: "local"`);
//!   - a commit of the ui with a message → a `message` to the process (a
//!     commit's patch is UI state: the process never sees it).
//!
//! The process says how it takes part with its ack, the first line it writes
//! (any other first line gets it killed); the router answers with a
//! welcome. Several processes may claim the channel one after the other (the
//! programs of a script, say): each gets a welcome of its own; a claim while
//! another claimant still runs is refused.

use std::cell::{Cell, RefCell};
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

use crate::fdio::Writer;
use crate::process::{Control, Shared};
use crate::protocol;
use crate::util::merged;

/// The protocol version this router speaks.
pub const PROTOCOL: i64 = 1;

/// The fd the channel is on, in the process.
pub const CHANNEL_FD: i32 = 3;

/// The environment variable holding the greeting.
pub const GREETING_ENV: &str = "BUCHE_CHANNEL";

/// The view a process's state is drawn in.
pub const UI_VIEW: &str = "$ui";

/// Messages longer than this are refused (blobs and placeholders are for
/// large content, once there are any).
const MAX_LINE: usize = 16 << 20;

/// The greeting of process `id`, whose end of the channel is `child_end`.
pub fn greeting(id: &str, child_end: &OwnedFd, salt: &str, command: Option<&str>) -> Value {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let socket = if unsafe { libc::fstat(child_end.as_raw_fd(), &mut st) } == 0 {
        #[allow(clippy::unnecessary_cast)] // (Not u64 everywhere.)
        let socket = json!([st.st_dev as u64, st.st_ino as u64]);
        socket
    } else {
        Value::Null
    };
    let mut greeting = json!({
        "protocol": PROTOCOL,
        "fd": CHANNEL_FD,
        "socket": socket,
        "address": [id],
        "upstreams": [],
        "downstreams": [["$term"]],
        "lib_salt": salt,
    });
    if let Some(command) = command {
        greeting["command"] = json!({ "text": command });
    }
    greeting
}

/// Who holds the channel now.
struct Claimant {
    pid: i32,
    /// Whether it takes feedback (its ack's `feedback_down`).
    feedback: bool,
}

pub struct Router {
    shared: Rc<Shared>,
    control: Rc<Control>,
    writer: Writer,
    /// The process's own pid (whoever claims the channel, it is the one
    /// killed for a bad first line that names no pid).
    child_pid: Option<i32>,
    claimant: RefCell<Option<Claimant>>,
    /// Claims so far (the first claimant's address is the process's, the
    /// next ones' are under it: [id, "2"], ...).
    claims: Cell<u32>,
    /// Whether the consumer side still sends feedback; a `stop feedback`
    /// from the process ends it.
    feedback: Cell<bool>,
}

fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

/// A line of `text`, cut short for an error message.
fn excerpt(text: &str) -> String {
    let text = text.trim();
    let mut short: String = text.chars().take(80).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

impl Router {
    pub(crate) fn new(shared: Rc<Shared>, control: Rc<Control>, writer: Writer, child_pid: Option<i32>) -> Rc<Self> {
        Rc::new(Router {
            shared,
            control,
            writer,
            child_pid,
            claimant: RefCell::new(None),
            claims: Cell::new(0),
            feedback: Cell::new(true),
        })
    }

    fn id(&self) -> &str {
        &self.shared.process_id
    }

    fn write(&self, value: &Value) {
        let mut line = serde_json::to_vec(value).unwrap_or_default();
        line.push(b'\n');
        let _ = self.writer.send(line);
    }

    /// An error, shown with the process (as it is about it).
    fn error(&self, message: String) {
        let from = protocol::process_addr(self.id());
        self.shared.emit(merged(
            protocol::error(&anyhow::anyhow!(message)),
            json!({ "from": from, "traceback": [] }),
        ));
    }

    /// Something on the channel that breaks the protocol, before any ack:
    /// the process is told why and killed.
    fn violation(&self, pid: Option<i32>, message: String) {
        let id = self.id().to_owned();
        self.error(format!("Process {id}: {message}"));
        if let Some(pid) = pid.or(self.child_pid)
            && alive(pid)
        {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }

    fn to_ui(&self, message: Value) {
        self.shared.send_to(UI_VIEW, "ui", message);
    }

    /// Read the channel until its end, handling each line in order.
    pub async fn run(self: Rc<Self>, input: impl AsyncRead + Unpin) {
        let mut reader = BufReader::new(input);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut reader)
                .take(MAX_LINE as u64 + 1)
                .read_until(b'\n', &mut line)
                .await
            {
                Ok(0) | Err(_) => return,
                Ok(n) if n > MAX_LINE => {
                    let id = self.id().to_owned();
                    self.error(format!(
                        "Process {id}: a message on fd {CHANNEL_FD} is over {} MiB; the channel is closed",
                        MAX_LINE >> 20
                    ));
                    return;
                }
                Ok(_) => self.on_line(&line).await,
            }
        }
    }

    async fn on_line(&self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        if text.trim().is_empty() {
            return;
        }
        let value = serde_json::from_str::<Value>(&text);
        let claimed = self.claimant.borrow().is_some();
        match value {
            Ok(value) if value.is_object() && value.get("type").is_none() => self.on_ack(value),
            _ if !claimed => self.violation(
                None,
                format!(
                    "the first line on fd {CHANNEL_FD} must be the ack, got `{}`",
                    excerpt(&text)
                ),
            ),
            Ok(value) => self.on_message(value).await,
            Err(err) => {
                let id = self.id().to_owned();
                self.error(format!(
                    "Process {id}: not JSON on fd {CHANNEL_FD} ({err}): `{}`",
                    excerpt(&text)
                ));
            }
        }
    }

    fn on_ack(&self, ack: Value) {
        let pid = ack.get("pid").and_then(Value::as_i64).map(|p| p as i32);
        match ack.get("protocol").and_then(Value::as_i64) {
            Some(PROTOCOL) => {}
            Some(version) => {
                return self.violation(
                    pid,
                    format!("protocol {version} is not supported (this cq speaks {PROTOCOL})"),
                );
            }
            None => return self.violation(pid, "an ack must say its `protocol` (1)".into()),
        }
        let pid = pid.or(self.child_pid).unwrap_or(0);
        let busy = self
            .claimant
            .borrow()
            .as_ref()
            .map(|c| c.pid)
            .filter(|&other| other != pid && alive(other));
        if let Some(other) = busy {
            return self.violation(
                Some(pid),
                format!(
                    "pid {pid} claims fd {CHANNEL_FD} while pid {other} still holds it; \
                     programs sharing a channel at once need a router of their own"
                ),
            );
        }
        let claims = self.claims.get() + 1;
        self.claims.set(claims);
        let mut address = vec![json!(self.id())];
        if claims > 1 {
            address.push(json!(claims.to_string()));
        }
        let feedback = ack.get("feedback_down").and_then(Value::as_bool).unwrap_or(true);
        let nonce = ack.get("nonce").cloned().unwrap_or(json!(pid));
        self.write(&json!({
            "type": "welcome",
            "nonce": nonce,
            "address": address,
            "feedback": feedback && self.feedback.get(),
            "front": Value::Null,
        }));
        *self.claimant.borrow_mut() = Some(Claimant { pid, feedback });
    }

    async fn on_message(&self, message: Value) {
        let id = self.id().to_owned();
        let kind = message.get("type").and_then(Value::as_str).unwrap_or_default();
        let field = |name: &str| message.get(name).cloned();
        match kind {
            "component" => {
                let (Some(name), Some(code)) = (
                    message.get("name").and_then(Value::as_str),
                    message.get("code").and_then(Value::as_str),
                ) else {
                    return self.error(format!("Process {id}: a component needs a `name` and `code` (strings)"));
                };
                self.to_ui(json!({ "type": "component", "name": name, "code": code }));
            }
            "state" => {
                let Some(state) = field("state") else {
                    return self.error(format!("Process {id}: a state message needs a `state`"));
                };
                let mut out = json!({ "type": "initial_state", "state": state });
                if let Some(version) = field("version").filter(Value::is_u64) {
                    out["version"] = version;
                }
                self.to_ui(out);
            }
            "patch" => {
                let Some(patch) = field("patch").filter(Value::is_array) else {
                    return self.error(format!("Process {id}: a patch message needs a `patch` (a JSON Patch)"));
                };
                let mut out = json!({ "type": "state_diff", "patch": patch });
                if let Some(version) = field("version").filter(Value::is_u64) {
                    out["version"] = version;
                }
                self.to_ui(out);
            }
            "library" => match library_message(&message) {
                Ok(declaration) => {
                    let from = protocol::view_addr(&id, UI_VIEW);
                    self.control.declare_library(&declaration, json!(from)).await;
                }
                Err(err) => self.error(format!("Process {id}: {err}")),
            },
            // The terminal is the only consumer: the end of the data means
            // nothing more to it than the process's own end will.
            "close" => {}
            "stop" => {
                if message.get("stream").and_then(Value::as_str) == Some("feedback") {
                    self.feedback.set(false);
                }
            }
            "" => self.error(format!("Process {id}: a message on fd {CHANNEL_FD} needs a `type`")),
            other => self.error(format!(
                "Process {id}: {other:?} messages are not supported yet on fd {CHANNEL_FD}"
            )),
        }
    }

    /// A message from the terminal for the process's `$ui` view.
    pub fn feedback(&self, msg: &Value) {
        let takes = self.feedback.get() && self.claimant.borrow().as_ref().is_some_and(|c| c.feedback);
        if !takes {
            return;
        }
        match msg.get("type").and_then(Value::as_str) {
            // A commit's patch is the UI's own (buche keeps it); its message
            // is the process's.
            Some("commit") => {
                if let Some(data) = msg.get("message") {
                    let mut out = json!({ "type": "message", "data": data });
                    if let Some(seq) = msg.get("seq") {
                        out["seq"] = seq.clone();
                    }
                    self.write(&out);
                }
            }
            // What the page reports: a component that failed.
            Some("data") => {
                if let Some(data) = msg.get("data").filter(|d| d.get("type") == Some(&json!("ui_error"))) {
                    self.write(data);
                }
            }
            _ => {}
        }
    }
}

/// A `library` of the new protocol (files are blob references: `{"$blob":
/// {"file", "proof"} | {"content", "encoding"}, "mimetype"}`) in the shape
/// fd 5's declarations have (which is also accepted as is).
pub fn library_message(message: &Value) -> anyhow::Result<Value> {
    let files = message
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("a library needs `files` (an object)"))?;
    let mut out = Map::new();
    for (path, entry) in files {
        let mut entry = entry
            .as_object()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("library file {path:?}: an object"))?;
        match entry.remove("$blob") {
            None => {}
            Some(Value::Object(blob)) => entry.extend(blob),
            Some(Value::String(_)) => {
                anyhow::bail!("library file {path:?}: references by hash are not supported yet")
            }
            Some(_) => anyhow::bail!("library file {path:?}: `$blob` is a hash or an object"),
        }
        out.insert(path.clone(), Value::Object(entry));
    }
    let mut declaration = json!({ "type": "library", "files": out });
    if let Some(id) = message.get("id") {
        declaration["id"] = id.clone();
    }
    Ok(declaration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_shapes() {
        let message = json!({
            "type": "library",
            "id": "abcdefghijklmnop",
            "files": {
                "a.js": { "$blob": { "file": "/x/a.js", "proof": "00" }, "mimetype": "text/javascript" },
                "b.css": { "$blob": { "content": "p{}", "encoding": "utf-8" }, "mimetype": "text/css" },
                "c.txt": { "content": "hi", "mimetype": "text/plain" },
            }
        });
        let out = library_message(&message).unwrap();
        assert_eq!(
            out["files"]["a.js"],
            json!({ "file": "/x/a.js", "proof": "00", "mimetype": "text/javascript" })
        );
        assert_eq!(
            out["files"]["b.css"],
            json!({ "content": "p{}", "encoding": "utf-8", "mimetype": "text/css" })
        );
        assert_eq!(
            out["files"]["c.txt"],
            json!({ "content": "hi", "mimetype": "text/plain" })
        );
        let by_hash = json!({ "files": { "a": { "$blob": "sha256:00" } } });
        assert!(library_message(&by_hash).is_err());
    }
}
