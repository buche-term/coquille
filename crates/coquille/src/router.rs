//! A process's channel (fd 3), as the router at the other end of it (see buche's
//! docs/protocol.md and docs/new-protocol.md). A process is its own source; in a pipeline, a
//! stage's data goes to the next one, and the last one's is drawn in a `ui` cell, its `$ui` view:
//!
//!   - `components`, `state` and `patch` as they are (the ui's state is buche's: `sync: "local"`);
//!   - `policy` → `policy` (searched fields, streams, retention: buche's to apply);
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
use std::rc::{Rc, Weak};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

use crate::fdio::Writer;
use crate::process::{Control, Shared};
use crate::protocol;
use crate::util::merged;

/// The protocol version this router speaks.
pub use crate::channel::PROTOCOL;

/// The fd the channel is on, in the process.
pub const CHANNEL_FD: i32 = 3;

/// The environment variable holding the greeting.
pub const GREETING_ENV: &str = "BUCHE_CHANNEL";

/// The view a process's state is drawn in.
pub const UI_VIEW: &str = "$ui";

/// Messages longer than this are refused (blobs and placeholders are for
/// large content, once there are any).
const MAX_LINE: usize = 16 << 20;

/// The greeting of process `id`, whose end of the channel is `child_end`,
/// between the stages `upstream` and `downstream` of a pipeline, if any.
pub fn greeting(
    id: &str,
    child_end: &OwnedFd,
    salt: &str,
    command: Option<&str>,
    upstream: Option<&str>,
    downstream: Option<&str>,
) -> Value {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let socket = if unsafe { libc::fstat(child_end.as_raw_fd(), &mut st) } == 0 {
        // (dev_t is signed on some systems, and -1 for sockets on macOS:
        // as is, it compares equal with what Python's os.fstat says.)
        #[allow(clippy::unnecessary_cast)]
        let socket = json!([st.st_dev as i64, st.st_ino as u64]);
        socket
    } else {
        Value::Null
    };
    let mut greeting = json!({
        "protocol": PROTOCOL,
        "fd": CHANNEL_FD,
        "socket": socket,
        "address": [id],
        "upstreams": upstream.map_or(json!([]), |up| json!([[up]])),
        "downstreams": json!([[downstream.unwrap_or("$term")]]),
        "lib_salt": salt,
    });
    if let Some(command) = command {
        greeting["command"] = json!({ "text": command });
    }
    greeting
}

/// Who holds the channel now, and how it takes part (its ack).
struct Claimant {
    pid: i32,
    /// Whether it takes feedback (`feedback_down`).
    feedback: bool,
    /// Whether it takes upstream data (`reads`).
    reads: bool,
    /// How it takes updates of upstream states: "patch", "full" or "none".
    updates: String,
    /// Whether components and feedback go around it (`passthrough`).
    passthrough: bool,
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
    /// The next stage of a pipeline, which takes this one's data (else the
    /// data is drawn in this process's `$ui`).
    downstream: RefCell<Option<Rc<Router>>>,
    /// The stage before, which this one's feedback goes to.
    upstream: RefCell<Option<Weak<Router>>>,
    /// What came from upstream before anyone claimed the channel.
    inbox: RefCell<Vec<Value>>,
    /// The upstream state as last delivered (for `updates: "full"`), and
    /// whether one was (for `updates: "none"`).
    upstream_state: RefCell<Option<Value>>,
    delivered: Cell<bool>,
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

/// Whether `v` has a `$blob` spec (an object) anywhere in it.
fn has_blob(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.get("$blob").is_some_and(Value::is_object) || m.values().any(has_blob),
        Value::Array(a) => a.iter().any(has_blob),
        _ => false,
    }
}

fn kind_of(message: &Value) -> &str {
    message.get("type").and_then(Value::as_str).unwrap_or_default()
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
            downstream: RefCell::new(None),
            upstream: RefCell::new(None),
            inbox: RefCell::new(Vec::new()),
            upstream_state: RefCell::new(None),
            delivered: Cell::new(false),
        })
    }

    /// Make `down` the next stage of `up`: `up`'s data goes to `down`,
    /// `down`'s feedback to `up`.
    pub fn link(up: &Rc<Router>, down: &Rc<Router>) {
        *up.downstream.borrow_mut() = Some(down.clone());
        *down.upstream.borrow_mut() = Some(Rc::downgrade(up));
    }

    fn id(&self) -> &str {
        &self.shared.process_id
    }

    /// The claimant's address (the process's, or a segment's under it).
    fn address(&self) -> Value {
        let mut address = vec![json!(self.id())];
        let claims = self.claims.get();
        if claims > 1 {
            address.push(json!(claims.to_string()));
        }
        json!(address)
    }

    fn upstream(&self) -> Option<Rc<Router>> {
        self.upstream.borrow().as_ref().and_then(Weak::upgrade)
    }

    /// Tell the process something (a daemon's events, say), once it has claimed the channel.
    /// Whether it was told.
    pub fn tell(&self, value: &Value) -> bool {
        let claimed = self.claimant.borrow().is_some();
        if claimed {
            self.write(value);
        }
        claimed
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
                Ok(0) | Err(_) => break,
                Ok(n) if n > MAX_LINE => {
                    let id = self.id().to_owned();
                    self.error(format!(
                        "Process {id}: a message on fd {CHANNEL_FD} is over {} MiB; the channel is closed",
                        MAX_LINE >> 20
                    ));
                    break;
                }
                Ok(_) => self.on_line(&line).await,
            }
        }
        // Nobody holds the channel any more: no more data downstream, no
        // more feedback upstream.
        if self.claimant.borrow().is_some() {
            self.emit_down(json!({ "type": "close", "stream": "data" }));
        }
        if let Some(up) = self.upstream() {
            up.on_downstream(json!({ "type": "close", "stream": "feedback", "from": self.address() }));
        }
        self.inbox.borrow_mut().clear();
    }

    async fn on_line(self: &Rc<Self>, line: &[u8]) {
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
        self.claims.set(self.claims.get() + 1);
        let flag = |name: &str, default: bool| ack.get(name).and_then(Value::as_bool).unwrap_or(default);
        let claimant = Claimant {
            pid,
            feedback: flag("feedback_down", true),
            reads: flag("reads", false),
            updates: ack.get("updates").and_then(Value::as_str).unwrap_or("patch").to_owned(),
            passthrough: flag("passthrough", false),
        };
        let nonce = ack.get("nonce").cloned().unwrap_or(json!(pid));
        self.write(&json!({
            "type": "welcome",
            "nonce": nonce,
            "address": self.address(),
            "feedback": claimant.feedback && self.feedback.get(),
            "front": Value::Null,
        }));
        *self.claimant.borrow_mut() = Some(claimant);
        // A new claimant starts from the upstream state as it is.
        self.delivered.set(false);
        let waiting = std::mem::take(&mut *self.inbox.borrow_mut());
        for message in waiting {
            self.on_upstream(message);
        }
    }

    /// The process whose ui draws this stage's data: the last stage of its pipeline.
    fn drawn_by(&self) -> String {
        let mut last = self.shared.process_id.clone();
        let mut down = self.downstream.borrow().clone();
        while let Some(d) = down {
            last = d.shared.process_id.clone();
            down = d.downstream.borrow().clone();
        }
        last
    }

    /// The `$blob` specs in a message's `key` (its state, its patch), resolved (blob.rs); false
    /// (and the process told why) if one can't be.
    async fn blobs_resolved(self: &Rc<Self>, message: &mut Value, key: &str) -> bool {
        if !has_blob(&message[key]) {
            return true;
        }
        let drawn_by = self.drawn_by();
        match self.control.resolve_blobs(&mut message[key], Rc::downgrade(self), &drawn_by).await {
            Ok(()) => true,
            Err(err) => {
                self.error(format!("Process {}: {err:#}", self.id()));
                false
            }
        }
    }

    /// A stream's process answering a want for its bytes (see blob.rs): on to buche.
    fn blob_answer(self: &Rc<Self>, message: &Value) {
        let req = message.get("id").map_or(String::new(), |r| r.as_str().map_or_else(|| r.to_string(), str::to_owned));
        let Some(blobs) = self.control.blobs() else { return };
        let Some((reference, mimetype, asker)) = blobs.answered(&req, self) else {
            return self.error(format!("Process {}: a `blob` answering no want of ours ({req:?})", self.id()));
        };
        // (For a stage after it: its answer, under its reference and the id that stage gave.)
        if let Some(asker) = asker {
            let Some(to) = asker.router.upgrade() else { return };
            let mut out = message.clone();
            let fields = out.as_object_mut().unwrap();
            fields.remove("from");
            fields.insert("blob".into(), json!(reference));
            fields.insert("id".into(), asker.id);
            if let Some(m) = mimetype {
                fields.entry("mimetype").or_insert(json!(m));
            }
            to.tell(&out);
            return;
        }
        let mut fields = json!({ "req": req, "hash": reference });
        if let Some(err) = message.get("error").and_then(Value::as_str) {
            fields["error"] = json!(err);
        } else if let (Some(offset), Some(content)) = (message.get("offset").and_then(Value::as_u64), message.get("content").and_then(Value::as_str)) {
            fields["offset"] = json!(offset);
            fields["content"] = json!(content);
            fields["encoding"] = json!(message.get("encoding").and_then(Value::as_str).unwrap_or("base64"));
            if let Some(size) = message.get("size").and_then(Value::as_u64) {
                fields["size"] = json!(size);
            }
            if let Some(m) = mimetype {
                fields["mimetype"] = json!(m);
            }
        } else {
            fields["error"] = json!("the process's answer has no `offset` and `content`");
        }
        self.shared.emit(protocol::to_term("blob_content", protocol::SELF, fields));
    }

    /// A stage asking for bytes of a blob in its upstream's state (blob.rs): served if the
    /// pipeline's ui may have them (they are in the state of one of its stages).
    async fn on_want(self: &Rc<Self>, message: &Value) {
        use crate::blob::{Asker, Blobs, Fetched, MAX_RANGE};
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let reference = message.get("blob").and_then(Value::as_str).unwrap_or_default().to_owned();
        let range = message.get("range").and_then(Value::as_array);
        let start = range.and_then(|r| r.first()).and_then(Value::as_u64).unwrap_or(0);
        let end = range.and_then(|r| r.get(1)).and_then(Value::as_u64).unwrap_or(start + MAX_RANGE).min(start + MAX_RANGE);
        let answer = |fields: serde_json::Map<String, Value>| {
            let mut out = json!({ "type": "blob", "blob": reference, "id": id });
            out.as_object_mut().unwrap().extend(fields);
            self.write(&out);
        };
        let failed = |err: String| {
            let mut f = serde_json::Map::new();
            f.insert("error".into(), json!(err));
            answer(f)
        };
        let Some(blobs) = self.control.blobs() else { return failed("blobs are not supported here".into()) };
        let scope = format!("{}:ui", self.drawn_by()); // (as process.rs scopes them)
        match blobs.fetch(&reference, start, end, &scope).await {
            Ok(Fetched::Data { offset, data, size, mimetype }) => answer(Blobs::answer_fields(offset, &data, Some(size), mimetype.as_deref())),
            Ok(Fetched::Stream { router, name }) => {
                let req = blobs.waiting_for(&reference, Asker { router: Rc::downgrade(self), id: id.clone() });
                if !router.tell(&json!({ "type": "want", "blob": name, "range": [start, end], "id": req })) {
                    blobs.answered(&req, &router);
                    failed("its process isn't listening on its channel".into());
                }
            }
            Err(err) => failed(err.to_string()),
        }
    }

    async fn on_message(self: &Rc<Self>, message: Value) {
        let id = self.id().to_owned();
        // For the shell (`to: ["$shell"]`: a prompt to update, a command to run: sel, say), from
        // control commands only (see approval.rs).
        if crate::message::to_head(&message) == Some("$shell") {
            return self.control.to_shell(message).await;
        }
        match kind_of(&message) {
            "components" => {
                // (Each one's code: source, a frame component's document, `{"frame": html}`, or a
                // library's module, `{"module": "/<id>/file.js", "export"?, "style"?}`.)
                let valid = |c: &Value| {
                    c.is_string() || c.get("frame").is_some_and(Value::is_string) || c.get("module").is_some_and(Value::is_string)
                };
                let ok = message
                    .get("components")
                    .and_then(Value::as_object)
                    .is_some_and(|defs| defs.values().all(valid));
                if !ok {
                    return self.error(format!(
                        "Process {id}: `components` needs `components`, names to code (a string, {{\"frame\": html}} or {{\"module\": path}})"
                    ));
                }
                self.emit_down(message);
            }
            "component" => {
                return self.error(format!(
                    "Process {id}: there is no \"component\" message: send {{\"type\": \"components\", \"components\": {{name: code}}}}"
                ));
            }
            "state" => {
                if message.get("state").is_none() {
                    return self.error(format!("Process {id}: a state message needs a `state`"));
                }
                let mut message = message;
                if self.blobs_resolved(&mut message, "state").await {
                    self.emit_down(message);
                }
            }
            "patch" => {
                if !message.get("patch").is_some_and(Value::is_array) {
                    return self.error(format!("Process {id}: a patch message needs a `patch` (a JSON Patch)"));
                }
                let mut message = message;
                if self.blobs_resolved(&mut message, "patch").await {
                    self.emit_down(message);
                }
            }
            // Bytes of a stream it holds, which it was asked for (blob.rs).
            "blob" => self.blob_answer(&message),
            // Bytes of a blob in its upstream's state, which it asks for (blob.rs).
            "want" => self.on_want(&message).await,
            // What's searched and what's kept of its state: buche's (and the stages after it) to use.
            "policy" => {
                if !message.get("policy").is_some_and(Value::is_object) {
                    return self.error(format!("Process {id}: a policy message needs a `policy` (an object)"));
                }
                self.emit_down(message);
            }
            // Libraries are for the viewer: declared from here, whatever
            // stage this is (the proofs are this process's).
            "library" => match library_message(&message) {
                Ok(declaration) => {
                    let from = protocol::view_addr(&id, UI_VIEW);
                    self.control.declare_library(&declaration, json!(from)).await;
                }
                Err(err) => self.error(format!("Process {id}: {err}")),
            },
            "close" => match message.get("stream").and_then(Value::as_str).unwrap_or("data") {
                "feedback" => self.to_upstream(message),
                _ => self.emit_down(message),
            },
            "stop" => match message.get("stream").and_then(Value::as_str).unwrap_or("data") {
                // It no longer takes feedback.
                "feedback" => self.feedback.set(false),
                _ => self.to_upstream(message),
            },
            // Feedback, for the stage before.
            "message" => self.to_upstream(message),
            "" => self.error(format!("Process {id}: a message on fd {CHANNEL_FD} needs a `type`")),
            other => self.error(format!(
                "Process {id}: {other:?} messages are not supported yet on fd {CHANNEL_FD}"
            )),
        }
    }

    /// Data from this stage (or passed around it): to the next stage, or,
    /// for the last one, to its `$ui`.
    fn emit_down(&self, mut message: Value) {
        let down = self.downstream.borrow().clone();
        if let Some(down) = down {
            if message.get("from").is_none() {
                message["from"] = self.address();
            }
            return down.on_upstream(message);
        }
        match kind_of(&message) {
            "components" => {
                let mut out = json!({ "type": "components", "components": message["components"] });
                // (A nested scope's, from a process relaying its own: a shell, say.)
                if let Some(scope) = message.get("scope").filter(|s| s.is_array()) {
                    out["scope"] = scope.clone();
                }
                self.to_ui(out)
            }
            // (Its policy (what's searched, what's kept: buche applies retention), as it is.)
            "policy" => {
                let mut out = json!({ "type": "policy", "policy": message["policy"] });
                if let Some(scope) = message.get("scope").filter(|s| s.is_array()) {
                    out["scope"] = scope.clone();
                }
                self.to_ui(out)
            }
            // (Its `version` and `ack` are for a front: buche keeps the ui's
            // state itself, `sync: "local"`, and counts its own.)
            "state" | "patch" => {
                let key = kind_of(&message);
                let mut out = json!({ "type": key, key: message[key] });
                // (A process it relays, and where its cells go: a shell's, say.)
                for key in ["scope", "anchor"] {
                    if let Some(v) = message.get(key).filter(|v| !v.is_null()) {
                        out[key] = v.clone();
                    }
                }
                self.to_ui(out)
            }
            // (The end of the data means nothing more to the terminal than
            // the process's own end will.)
            _ => {}
        }
    }

    /// Feedback from this stage (or passed around it), for the stage before.
    fn to_upstream(&self, mut message: Value) {
        if let Some(up) = self.upstream() {
            if message.get("from").is_none() {
                message["from"] = self.address();
            }
            up.on_downstream(message);
        }
    }

    /// Data from the stage before: delivered as the claimant asked (see its
    /// ack), held until there is one.
    fn on_upstream(&self, message: Value) {
        let claimant = self.claimant.borrow();
        let Some(c) = claimant.as_ref() else {
            drop(claimant);
            // (A whole state makes the states and patches before it moot:
            // an unaware stage, which never claims, holds one state.)
            let mut inbox = self.inbox.borrow_mut();
            if kind_of(&message) == "state" {
                inbox.retain(|m| !matches!(kind_of(m), "state" | "patch"));
            }
            return inbox.push(message);
        };
        let kind = kind_of(&message);
        if c.passthrough && kind == "components" {
            drop(claimant);
            return self.emit_down(message);
        }
        if !c.reads {
            return;
        }
        let (updates, delivered) = (c.updates.clone(), self.delivered.get());
        drop(claimant);
        match kind {
            "state" => {
                *self.upstream_state.borrow_mut() = Some(message["state"].clone());
                if updates == "none" && delivered {
                    return;
                }
                self.delivered.set(true);
                self.write(&message);
            }
            "patch" => {
                let mut state = self.upstream_state.borrow_mut();
                if let Some(doc) = state.as_mut()
                    && let Err(err) = apply_patch(doc, message["patch"].as_array().map_or(&[], Vec::as_slice))
                {
                    let id = self.id().to_owned();
                    self.error(format!("Process {id}: a patch from upstream does not apply: {err}"));
                    *state = None;
                }
                match updates.as_str() {
                    "none" if delivered => {}
                    "patch" if delivered => self.write(&message),
                    // The whole state (to a new claimant, or for "full").
                    _ => {
                        let Some(doc) = state.clone() else { return };
                        let mut full = json!({ "type": "state", "state": doc, "from": message["from"] });
                        for key in ["version", "settled"] {
                            if let Some(v) = message.get(key) {
                                full[key] = v.clone();
                            }
                        }
                        self.delivered.set(true);
                        self.write(&full);
                    }
                }
            }
            _ => self.write(&message),
        }
    }

    /// Feedback from the stage after (or from the terminal: see feedback):
    /// to the claimant, or around it.
    fn on_downstream(&self, message: Value) {
        let claimant = self.claimant.borrow();
        let Some(c) = claimant.as_ref() else { return };
        // (`close feedback` is for whoever is there.)
        if kind_of(&message) == "close" {
            drop(claimant);
            return self.write(&message);
        }
        if c.passthrough {
            drop(claimant);
            return self.to_upstream(message);
        }
        if c.feedback && self.feedback.get() {
            drop(claimant);
            self.write(&message);
        }
    }

    /// A message from the terminal for the process's `$ui` view.
    pub fn feedback(&self, msg: &Value) {
        match msg.get("type").and_then(Value::as_str) {
            // A commit's patch is the UI's own (buche keeps it); its message
            // is the process's.
            Some("commit") => {
                if let Some(data) = msg.get("message") {
                    let mut out = json!({ "type": "message", "data": data, "from": ["$term"] });
                    if let Some(seq) = msg.get("seq") {
                        out["seq"] = seq.clone();
                    }
                    // (From one of its nested scopes: which.)
                    if let Some(scope) = msg.get("scope").filter(|s| s.as_array().is_some_and(|a| !a.is_empty())) {
                        out["scope"] = scope.clone();
                    }
                    self.on_downstream(out);
                }
            }
            // What the page reports: a component that failed.
            Some("data") => {
                if let Some(data) = msg.get("data").filter(|d| d.get("type") == Some(&json!("ui_error"))) {
                    self.on_downstream(data.clone());
                }
            }
            _ => {}
        }
    }
}

/// Apply a JSON Patch (RFC 6902) to `doc`, in place (all of it, or none).
pub fn apply_patch(doc: &mut Value, patch: &[Value]) -> Result<(), String> {
    let mut out = doc.clone();
    for op in patch {
        let path = op
            .get("path")
            .and_then(Value::as_str)
            .ok_or("an operation needs a `path`")?;
        let value = || op.get("value").cloned().ok_or_else(|| format!("{path}: no `value`"));
        match op.get("op").and_then(Value::as_str) {
            Some("add") => add(&mut out, path, value()?)?,
            Some("remove") => drop(remove(&mut out, path)?),
            Some("replace") => {
                remove(&mut out, path)?;
                add(&mut out, path, value()?)?;
            }
            Some("move") => {
                let from = op.get("from").and_then(Value::as_str).ok_or("move: no `from`")?;
                let moved = remove(&mut out, from)?;
                add(&mut out, path, moved)?;
            }
            Some("copy") => {
                let from = op.get("from").and_then(Value::as_str).ok_or("copy: no `from`")?;
                let copied = out.pointer(from).cloned().ok_or_else(|| format!("{from}: not found"))?;
                add(&mut out, path, copied)?;
            }
            Some("test") => {
                if out.pointer(path) != Some(&value()?) {
                    return Err(format!("{path}: test failed"));
                }
            }
            other => return Err(format!("unknown op {other:?}")),
        }
    }
    *doc = out;
    Ok(())
}

/// `path`'s parent and last token, unescaped.
fn split(path: &str) -> Result<(&str, String), String> {
    let at = path.rfind('/').ok_or_else(|| format!("{path:?}: not a JSON Pointer"))?;
    Ok((&path[..at], path[at + 1..].replace("~1", "/").replace("~0", "~")))
}

fn add(doc: &mut Value, path: &str, value: Value) -> Result<(), String> {
    if path.is_empty() {
        *doc = value;
        return Ok(());
    }
    let (parent, key) = split(path)?;
    match doc.pointer_mut(parent) {
        Some(Value::Object(map)) => {
            map.insert(key, value);
        }
        Some(Value::Array(items)) => {
            let at = if key == "-" {
                items.len()
            } else {
                key.parse().map_err(|_| format!("{path}: bad index"))?
            };
            if at > items.len() {
                return Err(format!("{path}: out of bounds"));
            }
            items.insert(at, value);
        }
        _ => return Err(format!("{path}: no parent")),
    }
    Ok(())
}

fn remove(doc: &mut Value, path: &str) -> Result<Value, String> {
    if path.is_empty() {
        return Ok(std::mem::take(doc));
    }
    let (parent, key) = split(path)?;
    let removed = match doc.pointer_mut(parent) {
        Some(Value::Object(map)) => map.remove(&key),
        Some(Value::Array(items)) => key
            .parse::<usize>()
            .ok()
            .filter(|&i| i < items.len())
            .map(|i| items.remove(i)),
        _ => None,
    };
    removed.ok_or_else(|| format!("{path}: not found"))
}

/// A process's `library` (its files: `{"$blob": {"file", "proof"} | {"content", "encoding"},
/// "mimetype"}`, or the same flat, without `$blob`), its files made flat, as the shell declares
/// them (see Control::declare_library).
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
    // (Its id; where it's for, from a relaying process: a shell in the shell; what bare
    // specifiers in it mean.)
    for key in ["id", "scope", "import_map"] {
        if let Some(v) = message.get(key) {
            declaration[key] = v.clone();
        }
    }
    Ok(declaration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches() {
        let mut doc = json!({ "a": [1, 2], "b": { "c/d": 1 } });
        let patch = json!([
            { "op": "add", "path": "/a/-", "value": 3 },
            { "op": "replace", "path": "/b/c~1d", "value": 2 },
            { "op": "move", "from": "/a/0", "path": "/first" },
            { "op": "remove", "path": "/a/0" },
            { "op": "test", "path": "/a", "value": [3] },
        ]);
        apply_patch(&mut doc, patch.as_array().unwrap()).unwrap();
        assert_eq!(doc, json!({ "a": [3], "b": { "c/d": 2 }, "first": 1 }));
        let bad = json!([{ "op": "add", "path": "/a/-", "value": 4 }, { "op": "remove", "path": "/x" }]);
        assert!(apply_patch(&mut doc, bad.as_array().unwrap()).is_err());
        assert_eq!(doc["a"], json!([3]));
    }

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
