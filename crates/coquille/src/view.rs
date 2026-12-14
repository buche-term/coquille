//! What buche is shown of the shell: a state, kept here, sent whole once, then as patches.
//!
//! The shell itself speaks in terms of cells (`configure`, `send`, `close`: its own messages,
//! see protocol.rs). The view turns that into one document, its cells, which buche puts in its
//! window's carreau workspace (one for all the processes it shows, so that the user drags cells
//! anywhere):
//!
//!   {"cells": {"prompt": {"$component": "buche:prompt", "$tab", "$place": {"prompt": true},
//!                         context, color, label, icon, bindings, text, selection, v,
//!                         highlight, filigrane, focus, closed},
//!              <id>: {"$component": "buche:entry", "$tab", "$place": {zone, anchor: "prompt"},
//!                     "$id", submission, status, code, background, fill?,
//!                     term: {"$scope": id, "$component": {...}, ...the screen (screen.rs)},
//!                     ui?: {"$scope": "<id>:ui", ...what the process draws on its fd 3}}
//!                    | {"$component": "buche:entry", "$place", error: {error_type, message}},
//!              <id>.out: {"$component": "buche:entry", "$tab", "$place": {zone: "tab", anchor: id},
//!                         "$id", status, fill?, term}}}
//!
//! A command that draws (a `ui`) and prints too has its terminal in a tab of its own beside it,
//! `<id>.out` (made when both have something to show; what it drew stays in front). Closing that
//! tab only hides the output; closing the command's own stops it, and both tabs go.
//!
//! The prompt is a tab holding a prompt column (a stream of cells, the prompt below them); a
//! command's cell goes into that stream (its `zone`, `@zone cmd`: `inline`, the default), or
//! where its zone says (`right`, `tab`, `float`, a pane's name...: see buche's carreau view,
//! `placeHint`). The layout is the user's: the shell only says where it would like things.
//! Closing a cell's tab stops its command (`{carreau: "close", cells}`). A command that is a
//! shell itself (it sends cells on its channel) has its view relayed to buche as a process of
//! its own (`scope: ["<id>:ui"]`), its cells going by default where its command's cell is.
//!
//! Each command's terminal is a scope of its own (`$scope`: its process id), so that what the
//! user does in it comes back tagged with it (`{"type": "message", "scope": [id], "data"}`).
//! So is what a command sends on its own channel (fd 3: see router.rs), its `$ui`: its
//! components are its scope's, and what they say goes back to it, with the rest of the scope
//! (a shell run in the shell has terminals of its own). What comes back is turned into the
//! requests the shell knows (`command`, `parse`, `text`, `resize`, `signal`, `commit`).
//!
//! The prompt's text is the user's (buche keeps the draft); it is replaced only when the shell
//! says where the cursor goes (a completion, a step in the history, a submission): `v` counts
//! the replacements. Highlighting answers (`parse`) only color the text.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::keys::{key_bytes, mouse_bytes, paste_bytes};
use crate::screen::Screen;

/// A new terminal's size, until buche says what fits.
pub const COLS: u16 = 100;
pub const ROWS: u16 = 24;

pub struct View {
    state: Value,
    screens: HashMap<String, Screen>,
    /// Terminals with output not drawn yet.
    dirty: HashSet<String>,
    /// Changes not sent yet (patch operations on the state), and messages to send after them
    /// (components), in order.
    ops: Vec<Value>,
    out: Vec<Value>,
    /// Requests for the shell (what buche's messages mean to it, what terminals answer).
    requests: Vec<Value>,
    focus: u64,
    errors: u64,
    /// Processes run in the foreground, still running, oldest first.
    foreground: Vec<String>,
    /// What fits in the window, as buche last said: new terminals start at that size.
    size: (u16, u16),
    /// Processes whose cells the user closed: what they still say is dropped.
    closed: HashSet<String>,
    /// Processes declared `ephemeral` (a view of the shell's: the requests): their cells go when
    /// they end, instead of staying, ended.
    ephemeral: HashSet<String>,
    /// Processes whose cells the user closed, asked to end (SIGTERM): their cells go once they
    /// have; until then they say `$closing: true`, which the process may set back to false (it
    /// refuses: the close is off, and the cell's `$refused` counts one more). See `incoming`.
    closing: HashSet<String>,
    /** Relaying processes (shells in the shell) whose view has a prompt: when one ends, its prompt
     *  goes (nothing to type into any more), with what's in its column. */
    relayed_prompts: HashSet<String>,
    /// Processes whose views (cells: shells) are relayed to buche as their own (see `on_ui`).
    relayed: HashSet<String>,
    /// Processes whose output tab (`<id>.out`) the user closed: their output isn't shown again.
    hidden: HashSet<String>,
    /// What processes' views say of their state (`policy`: searched fields, streams, retention),
    /// by process: told to buche as the shell's own, under where each one's view is.
    policies: HashMap<String, Value>,
    /// The prompt's inherited bindings (`inherit: true`): every command's cell has them too, for
    /// the keys pressed in it (see buche's `buche:entry`), which come back with an `anchor`.
    inherited: Map<String, Value>,
}

/// The suffix of a command's output tab (see the module's doc).
const OUT: &str = ".out";

/// The process a cell is of (an output tab's: its command's).
fn owner(cell: &str) -> &str {
    cell.strip_suffix(OUT).unwrap_or(cell)
}

const SELF: [&str; 2] = ["$proc", "cq"];

/// The prompt's cell.
const PROMPT_CELL: &str = "prompt";
const PROMPT: &str = "/cells/prompt";

fn parts_text(parts: &Value) -> String {
    parts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect()
}

/// Apply one operation (add, remove, replace; paths into objects and arrays) in place.
fn apply(doc: &mut Value, op: &Value) {
    let path = op["path"].as_str().unwrap_or_default();
    let tokens: Vec<String> = path
        .split('/')
        .skip(1)
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect();
    let Some((last, parents)) = tokens.split_last() else {
        if let Some(v) = op.get("value") {
            *doc = v.clone();
        }
        return;
    };
    let mut at = doc;
    for t in parents {
        at = match at {
            Value::Object(m) => match m.get_mut(t) {
                Some(v) => v,
                None => return,
            },
            Value::Array(a) => match t.parse::<usize>().ok().and_then(|i| a.get_mut(i)) {
                Some(v) => v,
                None => return,
            },
            _ => return,
        };
    }
    let kind = op["op"].as_str().unwrap_or_default();
    match at {
        Value::Object(m) => match kind {
            "remove" => {
                m.shift_remove(last);
            }
            _ => {
                m.insert(last.clone(), op["value"].clone());
            }
        },
        Value::Array(a) => {
            let i = if last == "-" {
                a.len()
            } else {
                last.parse().unwrap_or(usize::MAX)
            };
            match kind {
                "remove" if i < a.len() => {
                    a.remove(i);
                }
                "add" if i <= a.len() => a.insert(i, op["value"].clone()),
                "replace" if i < a.len() => a[i] = op["value"].clone(),
                _ => {}
            }
        }
        _ => {}
    }
}

impl Default for View {
    fn default() -> Self {
        Self::new()
    }
}

impl View {
    pub fn new() -> Self {
        View {
            state: json!({
                "cells": {
                    PROMPT_CELL: {
                        "$component": "buche:prompt",
                        "$place": { "prompt": true },
                        "text": "", "selection": { "start": 0, "end": 0 }, "v": 0, "focus": 1,
                    },
                },
            }),
            screens: HashMap::new(),
            dirty: HashSet::new(),
            ops: Vec::new(),
            out: Vec::new(),
            requests: Vec::new(),
            focus: 1,
            errors: 0,
            foreground: Vec::new(),
            size: (COLS, ROWS),
            closed: HashSet::new(),
            ephemeral: HashSet::new(),
            closing: HashSet::new(),
            relayed_prompts: HashSet::new(),
            relayed: HashSet::new(),
            hidden: HashSet::new(),
            policies: HashMap::new(),
            inherited: Map::new(),
        }
    }

    /// The whole state (what a new viewer is sent).
    pub fn state(&self) -> &Value {
        &self.state
    }

    fn op(&mut self, op: Value) {
        apply(&mut self.state, &op);
        self.ops.push(op);
    }

    fn set(&mut self, path: &str, value: Value) {
        if self.state.pointer(path) == Some(&value) {
            return;
        }
        self.op(json!({ "op": "add", "path": path, "value": value }));
    }

    fn remove(&mut self, path: &str) {
        if self.state.pointer(path).is_some() {
            self.op(json!({ "op": "remove", "path": path }));
        }
    }

    /// Where process `id`'s cell is (if it has one).
    fn base(&self, id: &str) -> Option<String> {
        (id != PROMPT_CELL && self.state["cells"].get(id).is_some()).then(|| format!("/cells/{id}"))
    }

    /// The cell of process `id` (made in the prompt's stream if it isn't there).
    fn entry(&mut self, id: &str) -> String {
        self.cell(id, "inline", &Value::Null)
    }

    /// The cell of process `id` (made for `zone` if it isn't there: see the module's doc).
    fn cell(&mut self, id: &str, zone: &str, msg: &Value) -> String {
        if let Some(base) = self.base(id) {
            return base;
        }
        let inline = zone == "inline";
        // (A pop: a window as tall as its content, over the prompt; it takes the focus.)
        let pop = zone == "pop";
        let background = msg["background"].as_bool().unwrap_or(false);
        let mut tab = json!({ "status": "running" });
        for key in ["label", "icon"] {
            if let Some(v) = msg.get(key).filter(|v| !v.is_null()) {
                tab[key] = v.clone();
            }
        }
        // (Relative to the prompt, or to the cell an inherited binding fired in: its `anchor`.)
        let anchor = self.anchor_cell(&msg["anchor"]).unwrap_or_else(|| PROMPT_CELL.to_owned());
        let mut cell = json!({
            "$component": "buche:entry",
            "$id": id,
            "$tab": tab,
            "$place": { "zone": zone, "anchor": anchor, "focus": !background && !inline },
            "status": "running",
        });
        if !inline && !pop {
            cell["fill"] = json!(true);
        }
        if !self.inherited.is_empty() {
            cell["bindings"] = Value::Object(self.inherited.clone());
        }
        self.set(&format!("/cells/{id}"), cell);
        format!("/cells/{id}")
    }

    /// The cell a shell address is of (`["$proc", "cq", id]`: an inherited binding's `anchor`),
    /// if there is one.
    fn anchor_cell(&self, anchor: &Value) -> Option<String> {
        let a = anchor.as_array()?;
        let id = match a.as_slice() {
            [p, c, id] if *p == "$proc" && *c == "cq" => id.as_str()?,
            _ => return None,
        };
        self.base(id).map(|_| id.to_owned())
    }

    /// The prompt's bindings changed: its inherited ones, in every command's cell.
    fn inherit_bindings(&mut self, bindings: &Value) {
        let inherited: Map<String, Value> = bindings
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, a)| a["inherit"] == true)
            .map(|(k, a)| (k.clone(), a.clone()))
            .collect();
        if inherited == self.inherited {
            return;
        }
        self.inherited = inherited;
        let ids: Vec<String> = self.state["cells"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(id, c)| id.as_str() != PROMPT_CELL && c["$component"] == "buche:entry")
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let path = format!("/cells/{id}/bindings");
            if self.inherited.is_empty() {
                self.remove(&path);
            } else {
                self.set(&path, Value::Object(self.inherited.clone()));
            }
        }
    }

    /// Whether process `id`'s cell is in the prompt's stream.
    fn inline(&self, id: &str) -> bool {
        self.state["cells"][owner(id)]["$place"]["zone"]
            .as_str()
            .is_none_or(|z| z == "inline")
    }

    /// Whether process `id`'s cell is a pop (see buche's carreau view).
    fn pop(&self, id: &str) -> bool {
        self.state["cells"][owner(id)]["$place"]["zone"] == "pop"
    }

    /// Where process `id`'s terminal is in the state (none: not made yet, or hidden).
    fn term_path(&self, id: &str) -> Option<String> {
        [format!("/cells/{id}{OUT}/term"), format!("/cells/{id}/term")]
            .into_iter()
            .find(|p| id != PROMPT_CELL && self.state.pointer(p).is_some())
    }

    /// Process `id` draws and its terminal shows something: the terminal goes to a tab of its own,
    /// beside (what it draws stays in front).
    fn split_output(&mut self, id: &str) {
        let Some(e) = self.base(id) else { return };
        let path = format!("{e}/term");
        let Some(term) = self.state.pointer(&path).cloned() else { return };
        let shows = term["lines"]
            .as_array()
            .is_some_and(|ls| ls.iter().any(|l| l["runs"].as_array().is_some_and(|r| !r.is_empty())));
        if self.hidden.contains(id) || self.state.pointer(&format!("{e}/ui")).is_none() || !shows {
            return;
        }
        let main = self.state.pointer(&e).cloned().unwrap_or(Value::Null);
        let mut tab = json!({ "label": "output", "status": main["$tab"]["status"].clone() });
        for key in ["long", "context", "accent"] {
            if let Some(v) = main["$tab"].get(key) {
                tab[key] = v.clone();
            }
        }
        let mut cell = json!({
            "$component": "buche:entry",
            "$id": format!("{id}{OUT}"),
            "$tab": tab,
            "$place": { "zone": "tab", "anchor": id, "focus": false },
            "status": main["status"].clone(),
            "term": term,
        });
        if main["fill"] == true {
            cell["fill"] = json!(true);
        }
        if let Some(b) = main.get("bindings") {
            cell["bindings"] = b.clone();
        }
        self.remove(&path);
        self.set(&format!("/cells/{id}{OUT}"), cell);
    }

    /// Process `id`'s output tab says what its own does (running, done...).
    fn mirror(&mut self, id: &str) {
        let Some(e) = self.base(id) else { return };
        let o = format!("/cells/{id}{OUT}");
        if self.state.pointer(&o).is_none() {
            return;
        }
        let status = self.state.pointer(&format!("{e}/status")).cloned().unwrap_or(Value::Null);
        let tab = self.state.pointer(&format!("{e}/$tab/status")).cloned().unwrap_or(Value::Null);
        self.set(&format!("{o}/status"), status);
        self.set(&format!("{o}/$tab/status"), tab);
    }

    /// The shell's policy: its processes', each under where its view is (`/cells/<id>/ui`).
    fn send_policy(&mut self) {
        let mut all = Map::new();
        let mut ids: Vec<&String> = self.policies.keys().collect();
        ids.sort();
        for id in ids {
            let base = format!("/cells/{}/ui", id.replace('~', "~0").replace('/', "~1"));
            for (path, entry) in self.policies[id].as_object().into_iter().flatten() {
                all.insert(format!("{base}{path}"), entry.clone());
            }
        }
        self.cut();
        self.out.push(json!({ "type": "policy", "policy": all }));
    }

    /// Process `id`'s cells go (its output tab with it).
    fn drop_cells(&mut self, id: &str) {
        if self.policies.remove(id).is_some() {
            self.send_policy();
        }
        self.screens.remove(id);
        self.dirty.remove(id);
        self.remove(&format!("/cells/{id}{OUT}"));
        self.remove(&format!("/cells/{id}"));
    }

    /// The terminal of process `id` (made, and put in its entry, if it isn't there).
    fn screen(&mut self, id: &str) -> String {
        let e = self.entry(id);
        if !self.screens.contains_key(id) {
            let mut screen = Screen::new(self.size.0, self.size.1);
            let mut term = screen.snapshot();
            term["$scope"] = json!(id);
            // (Until buche measured it: its first measure is the shell's to know, even if it's
            // what it started with: the process waits for it to start.)
            term["sized"] = json!(false);
            // (In the stream: as tall as what it shows; in a cell of its own: the cell.)
            let inline = self.inline(id) || self.pop(id);
            term["$component"] = if inline {
                json!({ "name": "buche:pty", "height": "content" })
            } else {
                json!("buche:pty")
            };
            // (What the user ran takes the focus; not what runs on its own, a daemon say.)
            // (A pop's terminal keeps the focus once its command ends: it's to be read.)
            if self.pop(id) {
                term["sticky"] = json!(true);
            }
            let entry = self.state.pointer(&e).cloned().unwrap_or(Value::Null);
            if !entry["background"].as_bool().unwrap_or(false) && entry.get("submission").is_some() {
                self.focus += 1;
                term["focus"] = json!(self.focus);
            }
            self.screens.insert(id.to_owned(), screen);
            self.set(&format!("{e}/term"), term);
        }
        e
    }

    /// The earliest a terminal's synchronized update is to be given up (screen.rs).
    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.screens.values().filter_map(Screen::sync_deadline).min()
    }

    /// The synchronized updates past their time, given up: their terminals to draw.
    pub fn expire_syncs(&mut self) {
        for (id, screen) in &mut self.screens {
            if screen.expire_sync() {
                self.dirty.insert(id.clone());
            }
        }
    }

    /// Whether something waits to be sent; and whether it's only terminal output (which can
    /// wait a little: frames are paced).
    pub fn pending(&self) -> (bool, bool) {
        let urgent = !self.ops.is_empty() || !self.out.is_empty();
        (urgent || !self.dirty.is_empty(), !urgent)
    }

    /// The changes so far, as a patch, before what comes next.
    fn cut(&mut self) {
        if !self.ops.is_empty() {
            let patch = json!({ "type": "patch", "patch": std::mem::take(&mut self.ops) });
            self.out.push(patch);
        }
    }

    /// What to send buche now, in order (patches, components).
    pub fn flush(&mut self) -> Vec<Value> {
        for id in std::mem::take(&mut self.dirty) {
            let t = self.term_path(&id);
            let Some(screen) = self.screens.get_mut(&id) else {
                continue;
            };
            let frame = screen.frame();
            let Some(t) = t else { continue };
            for mut op in frame {
                let path = format!("{t}{}", op["path"].as_str().unwrap_or_default());
                op["path"] = json!(path);
                apply(&mut self.state, &op);
                self.ops.push(op);
            }
            self.split_output(&id);
        }
        self.cut();
        std::mem::take(&mut self.out)
    }

    /// Requests for the shell, from what buche said (and what terminals answer).
    pub fn take_requests(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.requests)
    }

    // What the shell says (to the terminal)

    pub fn outgoing(&mut self, msg: &Value) {
        let from: Vec<&str> = msg["from"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let kind = msg["type"].as_str().unwrap_or_default();
        let is_self = from == SELF;
        let (id, view) = match from.as_slice() {
            ["$proc", "cq", id] => (Some(*id), None),
            ["$proc", "cq", id, view] => (Some(*id), Some(*view)),
            _ => (None, None),
        };
        if id.is_some_and(|id| self.closed.contains(id)) {
            return;
        }
        match (kind, id, view) {
            ("configure", _, _) if is_self && msg["kind"] == "prompt" => self.prompt(msg),
            ("configure", Some(id), None) => self.declare(id, msg),
            ("configure", Some(id), Some("$stdout")) => {
                self.screen(id);
            }
            // (What it draws comes with its first state: a shell's is relayed, not drawn here.)
            ("configure", Some(_), Some("$ui")) => {}
            ("send", Some(id), Some("$ui")) => self.on_ui(id, &msg["message"]),
            // A library, its files checked (router.rs, library.rs): for buche, under the scope of
            // the process that declared it (and, from a relaying one, of what it relays).
            ("library", Some(id), _) => {
                let mut scope = vec![json!(Self::ui_scope(id))];
                scope.extend(msg["scope"].as_array().cloned().unwrap_or_default());
                let mut out = json!({ "type": "library", "id": msg["id"], "files": msg["files"], "scope": scope });
                if let Some(map) = msg.get("import_map") {
                    out["import_map"] = map.clone();
                }
                self.cut();
                self.out.push(out);
            }
            // A library file's content, asked for by buche (`want`: main.rs).
            // A blob's bytes, asked for by buche (`want` with a `req`: blob.rs).
            // (For the shell relaying us, `req` "up:<id>" (main.rs): answered as a process answers
            // for its stream (blob.rs).)
            ("blob_content", _, _) if is_self && msg["req"].as_str().is_some_and(|r| r.starts_with("up:")) => {
                let id = msg["req"].as_str().unwrap_or_default()["up:".len()..].to_owned();
                let mut out = json!({ "type": "blob", "blob": msg["hash"], "id": id });
                for key in ["offset", "content", "encoding", "size", "error"] {
                    if let Some(v) = msg.get(key) {
                        out[key] = v.clone();
                    }
                }
                self.out.push(out);
            }
            ("blob_content", _, _) if is_self => {
                let mut out = json!({ "type": "blob" });
                for key in ["req", "hash", "offset", "content", "encoding", "size", "mimetype", "error"] {
                    if let Some(v) = msg.get(key) {
                        out[key] = v.clone();
                    }
                }
                self.out.push(out);
            }
            ("library_content", _, _) if is_self => {
                let mut out = json!({ "type": "blob", "hash": msg["request_id"] });
                for key in ["content", "encoding", "error"] {
                    if let Some(v) = msg.get(key) {
                        out[key] = v.clone();
                    }
                }
                self.out.push(out);
            }
            ("send", Some(id), Some("$stdout")) if msg["message"]["type"] == "text" => {
                let text = msg["message"]["text"].as_str().unwrap_or_default();
                self.screen(id);
                let answer = self
                    .screens
                    .get_mut(id)
                    .map(|s| s.feed(text.as_bytes()))
                    .unwrap_or_default();
                if !answer.is_empty() {
                    self.requests.push(json!({
                        "type": "text", "to": ["$proc", "cq", id, "$stdout"], "text": answer,
                    }));
                }
                self.dirty.insert(id.to_owned());
            }
            // The shell closes (Ctrl+D): it goes once what it runs has ended. Meanwhile its column
            // is cleared as Ctrl+L does (what's done goes; what runs stays, to be seen ending), and
            // its prompt stays, closed (greyed, nothing to type in); what it put elsewhere stays.
            // (When it's gone, so is all of it: its window closes.)
            ("close", _, _) if is_self => {
                self.clear();
                if self.state.pointer(PROMPT).is_some() {
                    self.set(&format!("{PROMPT}/closed"), json!(true));
                }
            }
            ("close", Some(id), None) => self.ended(id, &msg["outcome"]),
            ("reset", Some(id), _) => {
                if let Some(screen) = self.screens.get_mut(id) {
                    *screen = Screen::new(screen.cols(), screen.rows());
                    self.dirty.insert(id.to_owned());
                }
            }
            ("error", _, _) => {
                self.errors += 1;
                let error = json!({
                    "error_type": msg["error_type"],
                    "message": msg["message"],
                });
                let id = format!("!{}", self.errors);
                self.set(
                    &format!("/cells/{id}"),
                    json!({
                        "$component": "buche:entry", "$id": id, "error": error, "status": "error",
                        "$tab": { "label": "error", "status": "error" },
                        "$place": { "zone": "inline", "anchor": PROMPT_CELL, "focus": false },
                    }),
                );
            }
            ("clear_prompt", _, _) if is_self => self.clear_asked(),
            _ => {}
        }
    }

    /// The scope name of process `id`'s `$ui`.
    fn ui_scope(id: &str) -> String {
        format!("{id}:ui")
    }

    /// Process `id`'s `$ui` (made if it isn't there), with `state` if given.
    fn ui(&mut self, id: &str, state: Option<&Value>) -> String {
        let e = self.entry(id);
        let path = format!("{e}/ui");
        if state.is_none() && self.state.pointer(&path).is_some() {
            return e;
        }
        let mut ui = match state {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            Some(other) => json!({ "$component": "buche:json", "value": other }),
            None => json!({ "$component": "buche:json", "value": null }),
        };
        // (`$standby`: a view mostly only looked at, a listing say, which goes on running to be
        // used: it doesn't keep the focus from the prompt, and `clear` ends it, as a spent one.)
        let standby = ui["$standby"] == true;
        ui["$scope"] = json!(Self::ui_scope(id));
        self.set(&path, ui);
        self.quiet(id);
        self.split_output(id);
        if standby {
            self.set(&format!("{e}/standby"), json!(true));
            if self.state.pointer(&format!("{e}/$tab")).is_some() && self.state.pointer(&format!("{e}/status")) == Some(&json!("running")) {
                self.set(&format!("{e}/$tab/status"), json!("standby"));
            }
            self.done(id);
        }
        e
    }

    /// What process `id` draws takes the focus, not its terminal, which only shows what it prints.
    fn quiet(&mut self, id: &str) {
        if let Some(t) = self.term_path(id) {
            self.remove(&format!("{t}/focus"));
            self.set(&format!("{t}/quiet"), json!(true));
        }
    }

    /// What process `id` says on its channel, for its `$ui` (see router.rs).
    fn on_ui(&mut self, id: &str, m: &Value) {
        let kind = m["type"].as_str().unwrap_or_default();
        // A process's view of cells (a shell), or that of one it relays: to buche, as a process of
        // its own, its cells going by default where this one's cell is.
        // (Its own view only: cells under a scope of its own are extra views, not a shell's.)
        let cells = kind == "state"
            && m.get("scope").is_none()
            && m["state"]["cells"].is_object()
            && m["state"].get("$component").is_none();
        if m.get("scope").is_some_and(Value::is_array) || cells || (matches!(kind, "patch" | "policy") && self.relayed.contains(id)) {
            if cells {
                self.relayed.insert(id.to_owned());
                self.quiet(id);
            }
            // (Whether its own view has a prompt (a shell's), as it changes: see `ended`.)
            if m.get("scope").is_none() && self.relayed.contains(id) {
                let has = match kind {
                    "state" => Some(m["state"]["cells"].get("prompt").is_some()),
                    "patch" => m["patch"].as_array().into_iter().flatten().fold(None, |acc, op| match op["path"].as_str() {
                        Some("/cells/prompt") => Some(op["op"] != "remove"),
                        Some("/cells") | Some("") => Some(op["value"].pointer("/cells/prompt").or(op["value"].get("prompt")).is_some()),
                        _ => acc,
                    }),
                    _ => None,
                };
                match has {
                    Some(true) => drop(self.relayed_prompts.insert(id.to_owned())),
                    Some(false) => drop(self.relayed_prompts.remove(id)),
                    None => {}
                }
            }
            let mut scope = vec![json!(Self::ui_scope(id))];
            scope.extend(m["scope"].as_array().cloned().unwrap_or_default());
            let mut out = match kind {
                "state" => json!({ "type": "state", "state": m["state"] }),
                "patch" => json!({ "type": "patch", "patch": m["patch"] }),
                "components" => json!({ "type": "components", "components": m["components"] }),
                "policy" => json!({ "type": "policy", "policy": m["policy"] }),
                _ => return,
            };
            out["scope"] = json!(scope);
            // (Its default anchor: the cell of the command relaying it, in its relayer's cells.)
            match m.get("anchor") {
                Some(a) => out["anchor"] = a.clone(),
                None if m.get("scope").is_none() && kind == "state" => out["anchor"] = json!(id),
                // (A view of its own besides what it draws (a process that isn't a shell: its extra
                // tabs, say): by its command's cell too, up from its scope: "../<id>".)
                None if kind == "state" && !self.relayed.contains(id) => {
                    let up = m["scope"].as_array().map_or(0, Vec::len);
                    out["anchor"] = json!(format!("{}{id}", "../".repeat(up)));
                }
                None => {}
            }
            self.cut();
            self.out.push(out);
            return;
        }
        match kind {
            "state" => {
                self.ui(id, Some(&m["state"]));
                self.ui_tab(id);
                // (Closing still: its new state says so too.)
                if self.closing.contains(id) {
                    self.set(&format!("/cells/{id}/ui/$closing"), json!(true));
                }
            }
            "patch" => {
                // (Its cell closing, it says `$closing` is false: it refuses (unsaved work, say), and
                // the close is off.)
                let refuses = m["patch"].as_array().into_iter().flatten().any(|op| {
                    op["path"] == "/$closing" && matches!(op["op"].as_str(), Some("add" | "replace")) && op["value"] == false
                });
                if refuses && self.closing.remove(id) {
                    // (`$refused` counts the refusals: what was asked and refused in one go (both in
                    // one patch to buche) still shows.)
                    let n = self.state.pointer(&format!("/cells/{id}/$refused")).and_then(Value::as_u64).unwrap_or(0);
                    self.set(&format!("/cells/{id}/$closing"), json!(false));
                    self.set(&format!("/cells/{id}/$refused"), json!(n + 1));
                }
                let e = self.ui(id, None);
                let tab = m["patch"].as_array().into_iter().flatten().any(|op| op["path"].as_str().is_some_and(|p| p.is_empty() || p == "/$tab" || p.starts_with("/$tab/")));
                for op in m["patch"].as_array().into_iter().flatten() {
                    let path = op["path"].as_str().unwrap_or_default();
                    if path.is_empty() {
                        // (The whole state: it stays a scope.)
                        if matches!(op["op"].as_str(), Some("add" | "replace")) {
                            self.ui(id, Some(&op["value"]));
                        }
                        continue;
                    }
                    let mut op = op.clone();
                    op["path"] = json!(format!("{e}/ui{path}"));
                    if let Some(from) = op.get("from").and_then(Value::as_str) {
                        op["from"] = json!(format!("{e}/ui{from}"));
                    }
                    self.op(op);
                }
                if tab {
                    self.ui_tab(id);
                }
            }
            "policy" => {
                self.policies.insert(id.to_owned(), m["policy"].clone());
                self.send_policy();
            }
            "components" => {
                // (Its scope's, under its own, if it relays others': a shell in the shell.)
                let mut scope = vec![json!(Self::ui_scope(id))];
                scope.extend(m["scope"].as_array().cloned().unwrap_or_default());
                self.cut();
                self.out
                    .push(json!({ "type": "components", "scope": scope, "components": m["components"] }));
            }
            _ => {}
        }
    }

    fn prompt(&mut self, msg: &Value) {
        for key in ["color", "label", "icon", "bindings"] {
            if let Some(v) = msg.get(key) {
                self.set(&format!("{PROMPT}/{key}"), v.clone());
            }
        }
        if let Some(b) = msg.get("bindings") {
            self.inherit_bindings(b);
        }
        // (The keyboard back to it: a picker that ran in a pop, say.)
        if msg["focus"] == true {
            self.focus += 1;
            self.set(&format!("{PROMPT}/focus"), json!(self.focus));
        }
        // (Its tab: the prompt's label and icon, in its color.)
        for (key, tab_key) in [("label", "label"), ("icon", "icon"), ("color", "accent")] {
            if let Some(v) = msg.get(key).filter(|v| !v.is_null()) {
                if self.state.pointer(&format!("{PROMPT}/$tab")).is_none() {
                    self.set(&format!("{PROMPT}/$tab"), json!({}));
                }
                self.set(&format!("{PROMPT}/$tab/{tab_key}"), v.clone());
            }
        }
        let input = &msg["input"];
        if let Some(context) = input.get("context") {
            self.set(&format!("{PROMPT}/context"), context.clone());
        }
        if let Some(content) = input.get("content") {
            let parts = content.get("parts").cloned().unwrap_or(json!([]));
            match content.get("selection") {
                // A replacement: the text, and where the cursor goes.
                Some(selection) => {
                    let v = self
                        .state
                        .pointer(&format!("{PROMPT}/v"))
                        .unwrap_or(&Value::Null)
                        .as_u64()
                        .unwrap_or(0)
                        + 1;
                    self.set(&format!("{PROMPT}/text"), json!(parts_text(&parts)));
                    self.set(&format!("{PROMPT}/selection"), selection.clone());
                    self.set(&format!("{PROMPT}/v"), json!(v));
                    self.set(&format!("{PROMPT}/highlight"), json!({ "rid": null, "parts": parts }));
                }
                // A highlighting answer, to the parse `request_id` asked for.
                None => {
                    self.set(
                        &format!("{PROMPT}/highlight"),
                        json!({ "rid": msg["request_id"], "parts": parts }),
                    );
                }
            }
            match content.get("filigrane") {
                Some(f) => self.set(&format!("{PROMPT}/filigrane"), f.clone()),
                None => self.remove(&format!("{PROMPT}/filigrane")),
            }
        }
    }

    fn declare(&mut self, id: &str, msg: &Value) {
        // (Its zone, the first time: in the stream, or a cell of its own.)
        let zone = msg["zone"].as_str().filter(|z| !z.is_empty()).unwrap_or("inline");
        if msg["ephemeral"] == true {
            self.ephemeral.insert(id.to_owned());
        }
        let e = self.cell(id, zone, msg);
        for key in ["label", "icon", "color", "submission", "background"] {
            if let Some(v) = msg.get(key).filter(|v| !v.is_null()) {
                self.set(&format!("{e}/{key}"), v.clone());
            }
        }
        // Its tab: in a stream, its header (the cell's draggable top) shows the command, where it
        // was typed above it, in its color (as buche's echo did).
        if self.state.pointer(&format!("{e}/$tab")).is_some() {
            for (key, value) in [
                ("long", msg.pointer("/submission/content")),
                ("context", msg.pointer("/submission/context")),
                ("accent", msg.get("color")),
                ("label", msg.get("label")),
                ("icon", msg.get("icon")),
            ] {
                if let Some(v) = value.filter(|v| !v.is_null()) {
                    self.set(&format!("{e}/$tab/{key}"), v.clone());
                }
            }
        }
        // (A pop's end leaves the focus in it, to be read: it closes when the focus leaves.)
        if !msg["background"].as_bool().unwrap_or(false) && msg.get("submission").is_some() && !self.pop(id) {
            self.started(id);
        }
        // Running again (a rerun): as it was when it started.
        if msg["status"] == "running"
            && self.state.pointer(&format!("{e}/status")).and_then(Value::as_str) != Some("running")
        {
            self.set(&format!("{e}/status"), json!("running"));
            self.remove(&format!("{e}/code"));
            if self.state.pointer(&format!("{e}/$tab")).is_some() {
                self.set(&format!("{e}/$tab/status"), json!("running"));
            }
            if let Some(t) = self.term_path(id) {
                self.set(&format!("{t}/ended"), json!(false));
            }
            if self.state.pointer(&format!("{e}/ui/$ended")).is_some() {
                self.remove(&format!("{e}/ui/$ended"));
            }
            if self.state.pointer(&format!("{e}/submission")).is_some() {
                self.started(id);
            }
            self.mirror(id);
        }
        // (Its terminal from the start, not from its first output: what's typed must reach it.)
        self.screen(id);
    }

    fn ended(&mut self, id: &str, outcome: &Value) {
        let Some(e) = self.base(id) else { return };
        // (Its last output first.)
        if self.dirty.contains(id) {
            let t = self.term_path(id);
            if let Some(screen) = self.screens.get_mut(id) {
                self.dirty.remove(id);
                let frame = screen.frame();
                if let Some(t) = t {
                    for mut op in frame {
                        op["path"] = json!(format!("{t}{}", op["path"].as_str().unwrap_or_default()));
                        apply(&mut self.state, &op);
                        self.ops.push(op);
                    }
                    self.split_output(id);
                }
            }
        }
        if let Some(t) = self.term_path(id) {
            self.set(&format!("{t}/ended"), json!(true));
        }
        let status = if outcome["type"] == "success" {
            "success"
        } else {
            "error"
        };
        self.set(&format!("{e}/status"), json!(status));
        if let Some(code) = outcome.get("code") {
            self.set(&format!("{e}/code"), code.clone());
        }
        // (Its tab says so too.)
        if self.state.pointer(&format!("{e}/$tab")).is_some() {
            self.set(
                &format!("{e}/$tab/status"),
                json!(if status == "success" { "done" } else { "error" }),
            );
        }
        // (What it drew is done with it: buche veils and locks it, unless it shows its end itself,
        // `$statusAware`.)
        if self.state.pointer(&format!("{e}/ui")).is_some() {
            self.set(&format!("{e}/ui/$ended"), json!(true));
        }
        self.mirror(id);
        self.done(id);
        // (A shell in the shell, ended (killed, say) with its prompt still there: its prompt goes.)
        if self.relayed_prompts.remove(id) {
            self.cut();
            self.out.push(json!({
                "type": "patch", "scope": [Self::ui_scope(id)], "patch": [{ "op": "remove", "path": "/cells/prompt" }],
            }));
        }
        // (Its cell was closing: it ended, as asked; the cell goes. An ephemeral one goes too.)
        if self.closing.contains(id) || self.ephemeral.remove(id) {
            self.close_cell(id);
            return;
        }
        // (One in standby, done: it was being used if it ended on its own (quit): the prompt
        // takes the keyboard back.)
        if self.state.pointer(&format!("{e}/standby")) == Some(&json!(true)) {
            self.focus += 1;
            self.set(&format!("{PROMPT}/focus"), json!(self.focus));
        }
    }

    /// A process runs in the foreground (again): the newest.
    fn started(&mut self, id: &str) {
        self.foreground.retain(|f| f != id);
        self.foreground.push(id.to_owned());
    }

    /// A process run in the foreground is done (it ended, or its cell was closed): the prompt gets
    /// the focus back, unless one run after it still runs (it has the focus). One run before it
    /// (a shell in the shell, say, which the user left for the prompt) doesn't keep it.
    fn done(&mut self, id: &str) {
        let Some(i) = self.foreground.iter().position(|f| f == id) else { return };
        self.foreground.remove(i);
        if i == self.foreground.len() {
            self.focus += 1;
            self.set(&format!("{PROMPT}/focus"), json!(self.focus));
        }
    }

    /// `clear`: the cells of what has ended, in the prompt's stream, go.
    /// The user asked for a clear (Ctrl+L, `clear`): ours, and the prompt's tab says so
    /// (`$tab.clear`, counting them), for buche to clear what's merged with it (other shells'
    /// prompts' cells, in the same column: carreau's view.ts).
    fn clear_asked(&mut self) {
        self.clear();
        if self.state.pointer(&format!("{PROMPT}/$tab")).is_some() {
            let n = self.state.pointer(&format!("{PROMPT}/$tab/clear")).and_then(Value::as_u64).unwrap_or(0);
            self.set(&format!("{PROMPT}/$tab/clear"), json!(n + 1));
        }
    }

    fn clear(&mut self) {
        let cells = self.state["cells"].as_object().cloned().unwrap_or_default();
        for (id, c) in cells {
            // (An output tab goes with its command's.)
            if id.ends_with(OUT) {
                continue;
            }
            // (One in standby is ended: it was only looked at.)
            if id != PROMPT_CELL && c["status"] == "running" && c["standby"] == true && self.inline(&id) {
                self.requests.push(json!({ "type": "signal", "to": ["$proc", "cq", id] }));
                self.closed.insert(id.clone());
            } else if id == PROMPT_CELL || c["status"] == "running" || !self.inline(&id) {
                continue;
            }
            self.drop_cells(&id);
        }
    }

    // What buche says

    /// A message from one of the shell's components: `scope` is where (`[]`: the shell's own,
    /// `[id]`: process `id`'s terminal).
    pub fn incoming(&mut self, scope: &[String], message: &Value) {
        if let Some((first, rest)) = scope.split_first()
            && let Some(id) = first.strip_suffix(":ui")
        {
            // (Tabs of a view of a process that's gone (no one to take them away): they go.)
            if message["carreau"] == "close" && self.state["cells"][id]["status"] != "running" {
                let patch: Vec<Value> = message["cells"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|c| json!({ "op": "remove", "path": format!("/cells/{}", c.replace('~', "~0").replace('/', "~1")) }))
                    .collect();
                if !patch.is_empty() {
                    self.cut();
                    self.out.push(json!({ "type": "patch", "scope": scope, "patch": patch }));
                }
                return;
            }
            // (For what process `id` draws: back on its channel, with the rest of the scope.)
            self.requests.push(json!({
                "type": "commit", "to": ["$proc", "cq", id, "$ui"], "message": message, "scope": rest,
            }));
            return;
        }
        match scope {
            [] => self.on_shell(message),
            [id] => self.on_terminal(id, message),
            _ => {}
        }
    }

    fn on_shell(&mut self, m: &Value) {
        let to = json!(SELF);
        // An empty slot of the workspace (a new tab) asks for something to run there: a command, or
        // a shell (this one, again). It runs as a bound command line does (the prompt and the
        // history left alone), shown in the slot (`zone`: `~<its tab>`), taking the focus.
        if let Some(slot) = m.get("slot") {
            let text = match (slot["shell"].as_bool(), slot["command"].as_str()) {
                (Some(true), _) => std::env::current_exe()
                    .ok()
                    .map(|exe| shell_quote(&exe.to_string_lossy()))
                    .unwrap_or_else(|| "cq".into()),
                (_, Some(command)) => command.to_owned(),
                _ => return,
            };
            self.requests.push(json!({
                "type": "command", "to": to, "action": { "command": text },
                "zone": slot["zone"], "focus": true,
            }));
            return;
        }
        match m["prompt"].as_str() {
            Some("command") => {
                let mut request = Map::new();
                request.insert("type".into(), json!("command"));
                request.insert("to".into(), to);
                for key in ["action", "text", "selection", "id"] {
                    if let Some(v) = m.get(key) {
                        request.insert(key.into(), v.clone());
                    }
                }
                // (An inherited binding fired in a command's cell: what it runs goes relative to
                // that cell (the shell's `anchor`, an address); the text isn't the prompt's.)
                if let Some(cell) = m["anchor"].as_str().filter(|a| !a.is_empty()) {
                    let id = owner(cell);
                    if self.base(id).is_some() {
                        request.insert("anchor".into(), json!(["$proc", "cq", id]));
                        request.insert("focus".into(), json!(true));
                    }
                    self.requests.push(Value::Object(request));
                    return;
                }
                // (The prompt's text is the user's: it is the shell's to keep in step.)
                if let Some(text) = m.get("text")
                    && let Some(t) = self.state.pointer_mut(&format!("{PROMPT}/text"))
                {
                    *t = text.clone();
                }
                self.requests.push(Value::Object(request));
            }
            Some("parse") => {
                if let Some(text) = m.get("text")
                    && let Some(t) = self.state.pointer_mut(&format!("{PROMPT}/text"))
                {
                    *t = text.clone();
                }
                self.requests.push(json!({
                    "type": "parse", "to": to, "text": m["text"], "request_id": m["request_id"],
                }));
            }
            _ => {}
        }
        // What fits in the window: the size new commands start with.
        if let (Some(cols), Some(rows)) = (
            m.pointer("/size/cols").and_then(Value::as_u64),
            m.pointer("/size/rows").and_then(Value::as_u64),
        ) {
            let size = (cols.clamp(2, 1000) as u16, rows.clamp(1, 1000) as u16);
            if size != self.size {
                self.size = size;
                self.requests
                    .push(json!({ "type": "resize", "to": SELF, "pty": { "width": size.0, "height": size.1 } }));
            }
        }
        if m["prompt"] == "clear" {
            self.clear_asked();
        }
        // Kill a cell's process (keeping the cell), or run it again.
        for id in m["cells"].as_array().into_iter().flatten().filter_map(Value::as_str).map(owner) {
            match m["carreau"].as_str() {
                Some("kill") if id != PROMPT_CELL => {
                    self.requests
                        .push(json!({ "type": "signal", "to": ["$proc", "cq", id] }));
                }
                Some("rerun") if id != PROMPT_CELL => {
                    self.requests
                        .push(json!({ "type": "rerun", "to": ["$proc", "cq", id] }));
                }
                _ => {}
            }
        }
        // Tabs the user closed: their commands stop, their cells go (the shell's own: the shell
        // closes, as Ctrl+D does).
        if m["carreau"] == "close" {
            for id in m["cells"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if id == PROMPT_CELL {
                    self.requests
                        .push(json!({ "type": "command", "to": SELF, "action": { "builtin": "close" } }));
                    continue;
                }
                // (An output tab: only the output is hidden; its command goes on.)
                if let Some(of) = id.strip_suffix(OUT) {
                    self.hidden.insert(of.to_owned());
                    self.remove(&format!("/cells/{id}"));
                    continue;
                }
                let running = self
                    .state
                    .pointer(&format!("/cells/{id}/status"))
                    .and_then(Value::as_str)
                    == Some("running");
                let force = m["force"] == true;
                if running && !force {
                    // (Asked to end: its cell says it's closing, and goes once it has (see `ended`);
                    // the process may refuse, its `$closing` back to false (see `on_ui`). Asked
                    // again (closing again): it's forced.)
                    self.requests.push(json!({ "type": "signal", "to": ["$proc", "cq", id] }));
                    self.closing.insert(id.to_owned());
                    self.set(&format!("/cells/{id}/$closing"), json!(true));
                    if self.state.pointer(&format!("/cells/{id}/ui")).is_some() {
                        self.set(&format!("/cells/{id}/ui/$closing"), json!(true));
                    }
                    continue;
                }
                if running {
                    self.requests
                        .push(json!({ "type": "signal", "to": ["$proc", "cq", id], "code": libc::SIGKILL }));
                }
                self.close_cell(id);
            }
        }
        if let Some(id) = m["kill"].as_str() {
            self.requests
                .push(json!({ "type": "signal", "to": ["$proc", "cq", id] }));
        }
    }

    /// What a process's view says its tab shows (`$tab` at its root: `label`, `icon`), on its
    /// cell's tab (an editor: the file's name).
    fn ui_tab(&mut self, id: &str) {
        let Some(tab) = self.state.pointer(&format!("/cells/{id}/ui/$tab")).cloned() else { return };
        if self.state.pointer(&format!("/cells/{id}/$tab")).is_none() {
            return;
        }
        for key in ["label", "icon"] {
            if let Some(v) = tab.get(key).filter(|v| !v.is_null()) {
                if self.state.pointer(&format!("/cells/{id}/$tab/{key}")) != Some(v) {
                    self.set(&format!("/cells/{id}/$tab/{key}"), v.clone());
                }
            }
        }
    }

    /// A cell closed (its process gone, or never to be heard from again): it goes, and the prompt
    /// gets the focus back, as when what the user ran ends.
    fn close_cell(&mut self, id: &str) {
        self.closing.remove(id);
        self.closed.insert(id.to_owned());
        self.done(id);
        self.drop_cells(id);
    }

    fn on_terminal(&mut self, id: &str, m: &Value) {
        let Some(screen) = self.screens.get_mut(id) else { return };
        let to = json!(["$proc", "cq", id, "$stdout"]);
        let text = match m["pty"].as_str() {
            Some("key") => key_bytes(m, screen.app_cursor()),
            Some("paste") => paste_bytes(m["text"].as_str().unwrap_or_default(), screen.bracketed_paste()),
            Some("mouse") => mouse_bytes(m, screen.mouse_mode()),
            Some("resize") => {
                let dim = |k: &str| m[k].as_u64().map(|n| n.clamp(1, 1000) as u16);
                let (Some(cols), Some(rows)) = (dim("cols"), dim("rows")) else {
                    return;
                };
                let first = self
                    .term_path(id)
                    .is_some_and(|t| self.state.pointer(&format!("{t}/sized")) == Some(&json!(false)));
                let Some(screen) = self.screens.get_mut(id) else { return };
                if (cols, rows) != (screen.cols(), screen.rows()) || first {
                    let answer = screen.resize(cols, rows);
                    self.requests
                        .push(json!({ "type": "resize", "to": to, "pty": { "width": cols, "height": rows } }));
                    if !answer.is_empty() {
                        self.requests.push(json!({ "type": "text", "to": to, "text": answer }));
                    }
                    self.dirty.insert(id.to_owned());
                }
                if first && let Some(t) = self.term_path(id) {
                    self.remove(&format!("{t}/sized"));
                }
                return;
            }
            _ => return,
        };
        if !text.is_empty() {
            self.requests.push(json!({ "type": "text", "to": to, "text": text }));
        }
    }
}

/// `s` as one word of a command line (quoted if need be).
fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:@%".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(kind: &str, from: Value, fields: Value) -> Value {
        let mut m = json!({ "type": kind, "from": from, "to": ["$term"] });
        for (k, v) in fields.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    }

    #[test]
    fn a_command_its_output_and_its_end() {
        let mut v = View::new();
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "2"]),
            json!({ "label": "ls", "background": false, "submission": {} }),
        ));
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "2", "$stdout"]),
            json!({ "kind": "terminal" }),
        ));
        v.outgoing(&shell(
            "send",
            json!(["$proc", "cq", "2", "$stdout"]),
            json!({ "message": { "type": "text", "stream": "stdout", "text": "hi\r\n" } }),
        ));
        v.outgoing(&shell(
            "close",
            json!(["$proc", "cq", "2"]),
            json!({ "outcome": { "type": "success", "code": 0 } }),
        ));
        let out = v.flush();
        let patch = &out[0];
        assert_eq!(patch["type"], "patch");
        let e = &v.state()["cells"]["2"];
        assert_eq!(e["$id"], "2");
        assert_eq!(
            e["$place"],
            json!({ "zone": "inline", "anchor": "prompt", "focus": false })
        );
        assert_eq!(e["status"], "success");
        assert_eq!(e["term"]["$scope"], "2");
        assert_eq!(e["term"]["lines"][0]["runs"][0]["t"], "hi");
        // The state the patches make is the state kept.
        let mut rebuilt = View::new().state().clone();
        for op in patch["patch"].as_array().unwrap() {
            apply(&mut rebuilt, op);
        }
        assert_eq!(&rebuilt, v.state());
        // The prompt gets the focus back.
        assert_eq!(v.state()["cells"]["prompt"]["focus"], 3);
    }

    #[test]
    fn keys_and_resizes_become_requests() {
        let mut v = View::new();
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "5", "$stdout"]),
            json!({ "kind": "terminal" }),
        ));
        v.incoming(&["5".into()], &json!({ "pty": "key", "key": "c", "ctrlKey": true }));
        v.incoming(&["5".into()], &json!({ "pty": "resize", "cols": 80, "rows": 10 }));
        let r = v.take_requests();
        assert_eq!(
            r[0],
            json!({ "type": "text", "to": ["$proc", "cq", "5", "$stdout"], "text": "\u{3}" })
        );
        assert_eq!(r[1]["pty"], json!({ "width": 80, "height": 10 }));
        v.incoming(
            &[],
            &json!({ "prompt": "command", "action": { "builtin": "submit" }, "text": "ls" }),
        );
        let r = v.take_requests();
        assert_eq!(r[0]["type"], "command");
        assert_eq!(r[0]["to"], json!(["$proc", "cq"]));
    }

    #[test]
    fn the_prompt_gets_the_focus_back_unless_a_newer_command_runs() {
        let mut v = View::new();
        let run = |v: &mut View, id: &str| {
            v.outgoing(&shell("configure", json!(["$proc", "cq", id]), json!({ "label": id, "submission": {} })));
        };
        let end = |v: &mut View, id: &str| {
            v.outgoing(&shell("close", json!(["$proc", "cq", id]), json!({ "outcome": { "status": "success" } })));
        };
        let focus = |v: &View| v.state()["cells"]["prompt"]["focus"].as_u64().unwrap();
        // A shell in the shell runs on; a command after it ends: the prompt has the focus back.
        run(&mut v, "1");
        run(&mut v, "2");
        let f = focus(&v);
        end(&mut v, "2");
        assert!(focus(&v) > f);
        // One run after another, still running: the older one's end leaves the focus be.
        run(&mut v, "3");
        let f = focus(&v);
        end(&mut v, "1");
        assert_eq!(focus(&v), f);
    }

    #[test]
    fn an_ephemeral_cell_goes_when_it_ends() {
        let mut v = View::new();
        v.outgoing(&shell("configure", json!(["$proc", "cq", "7"]), json!({ "label": "requests", "ephemeral": true })));
        v.outgoing(&shell("configure", json!(["$proc", "cq", "8"]), json!({ "label": "other" })));
        assert!(v.state()["cells"].get("7").is_some());
        v.outgoing(&shell("close", json!(["$proc", "cq", "7"]), json!({ "outcome": { "type": "success" } })));
        v.outgoing(&shell("close", json!(["$proc", "cq", "8"]), json!({ "outcome": { "type": "success" } })));
        assert!(v.state()["cells"].get("7").is_none());
        assert!(v.state()["cells"].get("8").is_some());
    }

    #[test]
    fn a_terminals_first_measure_is_told_even_if_it_changes_nothing() {
        // (Its process waits for it to start: see Shell::startup_size.)
        let mut v = View::new();
        v.outgoing(&shell("configure", json!(["$proc", "cq", "5"]), json!({ "label": "ls", "submission": {} })));
        assert_eq!(v.state()["cells"]["5"]["term"]["sized"], false);
        let (cols, rows) = (COLS as u64, ROWS as u64);
        v.incoming(&["5".into()], &json!({ "pty": "resize", "cols": cols, "rows": rows }));
        let r = v.take_requests();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["type"], "resize");
        assert_eq!(r[0]["pty"], json!({ "width": cols, "height": rows }));
        assert!(v.state()["cells"]["5"]["term"].get("sized").is_none());
        // (After that, only changes.)
        v.incoming(&["5".into()], &json!({ "pty": "resize", "cols": cols, "rows": rows }));
        assert!(v.take_requests().is_empty());
    }

    #[test]
    fn a_process_ui_is_a_scope_of_its_own() {
        let mut v = View::new();
        let ui = json!(["$proc", "cq", "4", "$ui"]);
        v.outgoing(&shell("configure", ui.clone(), json!({ "kind": "ui" })));
        v.outgoing(&shell(
            "send",
            ui.clone(),
            json!({ "message": { "type": "components", "components": { "c": "x" } } }),
        ));
        v.outgoing(&shell(
            "send",
            ui.clone(),
            json!({ "message": { "type": "state", "state": { "$component": "c", "n": 0 } } }),
        ));
        v.outgoing(&shell(
            "send",
            ui,
            json!({ "message": { "type": "patch", "patch": [{ "op": "replace", "path": "/n", "value": 1 }] } }),
        ));
        let out = v.flush();
        assert_eq!(
            out.iter().find(|m| m["type"] == "components").unwrap(),
            &json!({ "type": "components", "scope": ["4:ui"], "components": { "c": "x" } })
        );
        assert_eq!(
            v.state()["cells"]["4"]["ui"],
            json!({ "$component": "c", "n": 1, "$scope": "4:ui" })
        );
        v.incoming(&["4:ui".into(), "7".into()], &json!({ "action": "inc" }));
        assert_eq!(
            v.take_requests()[0],
            json!({ "type": "commit", "to": ["$proc", "cq", "4", "$ui"], "message": { "action": "inc" }, "scope": ["7"] })
        );
    }

    #[test]
    fn a_command_that_draws_and_prints_has_its_output_in_a_tab_beside() {
        let ui = |id: &str| json!(["$proc", "cq", id, "$ui"]);
        let state = |v: &mut View, id: &str| {
            v.outgoing(&shell(
                "send",
                ui(id),
                json!({ "message": { "type": "state", "state": { "$component": "c" } } }),
            ));
        };
        let print = |v: &mut View, id: &str, text: &str| {
            v.outgoing(&shell(
                "send",
                json!(["$proc", "cq", id, "$stdout"]),
                json!({ "message": { "type": "text", "stream": "stdout", "text": text } }),
            ));
            v.flush();
        };
        let mut v = View::new();
        // Draws, then prints: one tab while there's nothing printed, then the output beside it.
        v.outgoing(&shell("configure", json!(["$proc", "cq", "1"]), json!({ "label": "app", "submission": {} })));
        state(&mut v, "1");
        v.flush();
        assert!(v.state()["cells"].get("1.out").is_none());
        print(&mut v, "1", "hello\r\n");
        let cells = &v.state()["cells"];
        assert!(cells["1"].get("term").is_none());
        assert!(cells["1"].get("ui").is_some());
        assert_eq!(cells["1.out"]["$place"], json!({ "zone": "tab", "anchor": "1", "focus": false }));
        assert_eq!(cells["1.out"]["term"]["$scope"], "1");
        assert_eq!(cells["1.out"]["term"]["lines"][0]["runs"][0]["t"], "hello");
        // More output goes there; the terminal still takes keys and sizes (its scope is the process).
        print(&mut v, "1", "again\r\n");
        assert_eq!(v.state()["cells"]["1.out"]["term"]["lines"][1]["runs"][0]["t"], "again");
        v.incoming(&["1".into()], &json!({ "pty": "key", "key": "a" }));
        assert_eq!(v.take_requests()[0]["to"], json!(["$proc", "cq", "1", "$stdout"]));
        // Its end shows on both tabs.
        v.outgoing(&shell("close", json!(["$proc", "cq", "1"]), json!({ "outcome": { "type": "success" } })));
        assert_eq!(v.state()["cells"]["1.out"]["status"], "success");
        assert_eq!(v.state()["cells"]["1.out"]["$tab"]["status"], "done");
        assert_eq!(v.state()["cells"]["1.out"]["term"]["ended"], true);

        // Prints, then draws: split when the state comes.
        v.outgoing(&shell("configure", json!(["$proc", "cq", "2"]), json!({ "label": "app", "submission": {} })));
        print(&mut v, "2", "first\r\n");
        assert!(v.state()["cells"].get("2.out").is_none());
        state(&mut v, "2");
        assert_eq!(v.state()["cells"]["2.out"]["term"]["lines"][0]["runs"][0]["t"], "first");
        // Closing the output tab: the command goes on, its output isn't shown again.
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["2.out"] }));
        assert!(v.take_requests().is_empty());
        assert!(v.state()["cells"].get("2.out").is_none());
        print(&mut v, "2", "more\r\n");
        assert!(v.state()["cells"].get("2.out").is_none());
        assert!(v.state()["cells"]["2"].get("term").is_none());
        // Closing the command's own tab: it's asked to end, its cell says it's closing; once it has
        // ended, both tabs go.
        v.outgoing(&shell("configure", json!(["$proc", "cq", "3"]), json!({ "label": "app", "submission": {} })));
        state(&mut v, "3");
        print(&mut v, "3", "x\r\n");
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["3"] }));
        assert_eq!(v.take_requests()[0], json!({ "type": "signal", "to": ["$proc", "cq", "3"] }));
        assert_eq!(v.state()["cells"]["3"]["$closing"], true);
        assert_eq!(v.state()["cells"]["3"]["ui"]["$closing"], true);
        v.outgoing(&shell("close", json!(["$proc", "cq", "3"]), json!({ "outcome": { "type": "success" } })));
        assert!(v.state()["cells"].get("3").is_none() && v.state()["cells"].get("3.out").is_none());
        // `clear`: an ended command's two tabs go together.
        v.outgoing(&crate::protocol::clear_prompt());
        assert!(v.state()["cells"].get("1").is_none() && v.state()["cells"].get("1.out").is_none());
    }

    #[test]
    fn a_process_s_extra_views_go_by_its_cell_and_its_own_view_stays_its_own() {
        let mut v = View::new();
        v.outgoing(&shell("configure", json!(["$proc", "cq", "1"]), json!({ "label": "observe", "submission": {} })));
        let ui = json!(["$proc", "cq", "1", "$ui"]);
        v.outgoing(&shell(
            "send",
            ui.clone(),
            json!({ "message": { "type": "state", "scope": ["extra"], "state": { "cells": { "log": {} } } } }),
        ));
        v.outgoing(&shell("send", ui.clone(), json!({ "message": { "type": "state", "state": { "$component": "c", "n": 0 } } })));
        v.outgoing(&shell(
            "send",
            ui,
            json!({ "message": { "type": "patch", "patch": [{ "op": "replace", "path": "/n", "value": 1 }] } }),
        ));
        let out = v.flush();
        // (Relayed under its scope, by its command's cell, up from it.)
        let extra = out.iter().find(|m| m["type"] == "state").unwrap();
        assert_eq!(extra["scope"], json!(["1:ui", "extra"]));
        assert_eq!(extra["anchor"], "../1");
        // (Its own view is still drawn in its cell: it's no shell.)
        assert_eq!(v.state()["cells"]["1"]["ui"]["n"], 1);
        // Once it's gone, closing one of those tabs: the shell takes it away.
        v.outgoing(&shell("close", json!(["$proc", "cq", "1"]), json!({ "outcome": { "type": "success" } })));
        v.flush();
        v.incoming(&["1:ui".into(), "extra".into()], &json!({ "carreau": "close", "cells": ["log"] }));
        assert!(v.take_requests().is_empty());
        let out = v.flush();
        assert_eq!(
            out.last().unwrap(),
            &json!({ "type": "patch", "scope": ["1:ui", "extra"], "patch": [{ "op": "remove", "path": "/cells/log" }] })
        );
    }

    #[test]
    fn a_process_s_view_names_its_tab() {
        let mut v = View::new();
        let ui = json!(["$proc", "cq", "4", "$ui"]);
        v.outgoing(&shell("configure", json!(["$proc", "cq", "4"]), json!({ "label": "bed", "zone": "right", "submission": {} })));
        v.outgoing(&shell("send", ui.clone(), json!({ "message": { "type": "state", "state": { "$tab": { "label": "notes.py" } } } })));
        assert_eq!(v.state()["cells"]["4"]["$tab"]["label"], "notes.py");
        v.outgoing(&shell("send", ui, json!({ "message": { "type": "patch", "patch": [{ "op": "replace", "path": "/$tab/label", "value": "notes.py*" }] } })));
        assert_eq!(v.state()["cells"]["4"]["$tab"]["label"], "notes.py*");
    }

    #[test]
    fn a_shell_in_the_shell_that_ends_with_its_prompt_there_loses_it() {
        let mut v = View::new();
        let ui = json!(["$proc", "cq", "3", "$ui"]);
        v.outgoing(&shell("configure", json!(["$proc", "cq", "3"]), json!({ "label": "cq", "submission": {} })));
        v.outgoing(&shell("send", ui, json!({ "message": { "type": "state", "state": { "cells": { "prompt": { "$component": "buche:prompt" } } } } })));
        v.flush();
        v.outgoing(&shell("close", json!(["$proc", "cq", "3"]), json!({ "outcome": { "type": "error", "signal": 9 } })));
        let out = v.flush();
        assert!(out.iter().any(|m| m == &json!({ "type": "patch", "scope": ["3:ui"], "patch": [{ "op": "remove", "path": "/cells/prompt" }] })), "{out:?}");
    }

    #[test]
    fn an_empty_slot_asks_for_a_command_or_a_shell_shown_there() {
        let mut v = View::new();
        v.incoming(&[], &json!({ "slot": { "zone": "~slot1", "command": "ls -l" } }));
        assert_eq!(
            v.take_requests(),
            vec![json!({ "type": "command", "to": ["$proc", "cq"], "action": { "command": "ls -l" }, "zone": "~slot1", "focus": true })]
        );
        v.incoming(&[], &json!({ "slot": { "zone": "~slot2", "shell": true } }));
        let r = v.take_requests();
        assert_eq!(r[0]["zone"], "~slot2");
        assert!(!r[0]["action"]["command"].as_str().unwrap().is_empty());
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
    }

    #[test]
    fn closing_a_running_command_waits_for_it_and_it_may_refuse_or_be_forced() {
        let mut v = View::new();
        let ui = json!(["$proc", "cq", "5", "$ui"]);
        v.outgoing(&shell("configure", json!(["$proc", "cq", "5"]), json!({ "label": "bed", "submission": {} })));
        v.outgoing(&shell("send", ui.clone(), json!({ "message": { "type": "state", "state": { "text": "x" } } })));
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["5"] }));
        assert_eq!(v.take_requests(), vec![json!({ "type": "signal", "to": ["$proc", "cq", "5"] })]);
        assert_eq!(v.state()["cells"]["5"]["$closing"], true);
        // It refuses (unsaved work): the close is off, and it stays when it ends later.
        let refuse = json!({ "message": { "type": "patch", "patch": [{ "op": "add", "path": "/$closing", "value": false }] } });
        v.outgoing(&shell("send", ui.clone(), refuse));
        assert_eq!(v.state()["cells"]["5"]["$closing"], false);
        assert_eq!(v.state()["cells"]["5"]["$refused"], 1);
        assert_eq!(v.state()["cells"]["5"]["ui"]["$closing"], false);
        // Closed again, then again: forced (SIGKILL), gone at once.
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["5"] }));
        assert_eq!(v.state()["cells"]["5"]["$closing"], true);
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["5"], "force": true }));
        let r = v.take_requests();
        assert_eq!(r.last().unwrap(), &json!({ "type": "signal", "to": ["$proc", "cq", "5"], "code": libc::SIGKILL }));
        assert!(v.state()["cells"].get("5").is_none());
        // An ended one's: gone at once, nothing to ask.
        v.outgoing(&shell("configure", json!(["$proc", "cq", "6"]), json!({ "label": "ls", "submission": {} })));
        v.outgoing(&shell("close", json!(["$proc", "cq", "6"]), json!({ "outcome": { "type": "success" } })));
        v.take_requests();
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["6"] }));
        assert!(v.take_requests().is_empty());
        assert!(v.state()["cells"].get("6").is_none());
    }

    #[test]
    fn a_process_s_policy_is_told_as_the_shell_s_under_its_view() {
        let mut v = View::new();
        let ui = json!(["$proc", "cq", "4", "$ui"]);
        let policy = json!({ "/entries": { "stream": true, "retention": { "last": 3 } } });
        v.outgoing(&shell("send", ui.clone(), json!({ "message": { "type": "policy", "policy": policy } })));
        v.outgoing(&shell("send", ui, json!({ "message": { "type": "state", "state": { "entries": [] } } })));
        let out = v.flush();
        assert_eq!(
            out[0],
            json!({ "type": "policy", "policy": { "/cells/4/ui/entries": { "stream": true, "retention": { "last": 3 } } } })
        );
        // Its cell gone (closed, at once: forced), its policy goes.
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["4"], "force": true }));
        let out = v.flush();
        assert!(out.iter().any(|m| m == &json!({ "type": "policy", "policy": {} })));
    }

    #[test]
    fn inherited_bindings_go_in_command_cells_and_fire_relative_to_them() {
        let mut v = View::new();
        let bindings = json!({
            "Enter": { "builtin": "submit" },
            "Mod+KeyE": { "command": "edit", "inherit": true },
        });
        v.outgoing(&shell("configure", json!(["$proc", "cq"]), json!({ "kind": "prompt", "bindings": bindings })));
        v.outgoing(&shell("configure", json!(["$proc", "cq", "2"]), json!({ "label": "ls", "submission": {} })));
        let inherited = json!({ "Mod+KeyE": { "command": "edit", "inherit": true } });
        assert_eq!(v.state()["cells"]["2"]["bindings"], inherited);
        assert!(v.state()["cells"]["prompt"]["bindings"]["Enter"].is_object());
        // Fired in the cell (its output tab's: its command's): a command anchored at it.
        v.incoming(
            &[],
            &json!({ "prompt": "command", "action": { "command": "edit", "inherit": true }, "text": "", "anchor": "2.out" }),
        );
        let r = v.take_requests();
        assert_eq!(r[0]["type"], "command");
        assert_eq!(r[0]["anchor"], json!(["$proc", "cq", "2"]));
        assert_eq!(v.state()["cells"]["prompt"]["text"], "");
        // What it runs, declared with that anchor: relative to the cell.
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "3"]),
            json!({ "label": "edit", "submission": {}, "anchor": ["$proc", "cq", "2"] }),
        ));
        assert_eq!(v.state()["cells"]["3"]["$place"]["anchor"], "2");
        // No inherited bindings left: they go from the cells.
        v.outgoing(&shell("configure", json!(["$proc", "cq"]), json!({ "kind": "prompt", "bindings": {} })));
        assert!(v.state()["cells"]["2"].get("bindings").is_none());
        assert!(v.state()["cells"]["3"].get("bindings").is_none());
    }

    #[test]
    fn a_command_with_a_zone_is_a_cell_of_its_own() {
        let mut v = View::new();
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "3"]),
            json!({ "zone": "right", "label": "top", "submission": {} }),
        ));
        v.outgoing(&shell(
            "send",
            json!(["$proc", "cq", "3", "$stdout"]),
            json!({ "message": { "type": "text", "stream": "stdout", "text": "x" } }),
        ));
        v.outgoing(&shell(
            "close",
            json!(["$proc", "cq", "3"]),
            json!({ "outcome": { "type": "success" } }),
        ));
        v.flush();
        let cell = &v.state()["cells"]["3"];
        assert_eq!(cell["$component"], "buche:entry");
        assert_eq!(
            cell["$place"],
            json!({ "zone": "right", "anchor": "prompt", "focus": true })
        );
        assert_eq!(cell["$tab"], json!({ "status": "done", "label": "top" }));
        assert_eq!(cell["term"]["lines"][0]["runs"][0]["t"], "x");
        assert_eq!(cell["fill"], true);
        // Its tab closed: the cell goes, and what it says after is dropped.
        v.incoming(&[], &json!({ "carreau": "close", "cells": ["3"] }));
        assert!(v.state()["cells"].get("3").is_none());
        v.outgoing(&shell(
            "send",
            json!(["$proc", "cq", "3", "$stdout"]),
            json!({ "message": { "type": "text", "stream": "stdout", "text": "y" } }),
        ));
        assert!(v.state()["cells"].get("3").is_none());
    }

    #[test]
    fn a_shell_run_in_the_shell_is_relayed_as_a_process_of_its_own() {
        let mut v = View::new();
        let ui = json!(["$proc", "cq", "6", "$ui"]);
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "6"]),
            json!({ "submission": {} }),
        ));
        v.outgoing(&shell(
            "send",
            ui.clone(),
            json!({ "message": { "type": "state", "state": { "cells": { "prompt": {} } } } }),
        ));
        v.outgoing(&shell(
            "send",
            ui.clone(),
            json!({ "message": { "type": "patch", "patch": [{ "op": "add", "path": "/cells/1", "value": {} }] } }),
        ));
        // (What it relays in turn: further in, its anchors its own.)
        v.outgoing(&shell(
            "send",
            ui,
            json!({ "message": { "type": "state", "state": { "cells": {} }, "scope": ["1:ui"], "anchor": "1" } }),
        ));
        let out = v.flush();
        let relayed: Vec<&Value> = out.iter().filter(|m| m.get("scope").is_some()).collect();
        assert_eq!(
            relayed[0],
            &json!({ "type": "state", "state": { "cells": { "prompt": {} } }, "scope": ["6:ui"], "anchor": "6" })
        );
        assert_eq!(relayed[1]["type"], "patch");
        assert_eq!(relayed[1]["scope"], json!(["6:ui"]));
        assert_eq!(relayed[2]["scope"], json!(["6:ui", "1:ui"]));
        assert_eq!(relayed[2]["anchor"], "1");
        assert!(
            v.state()["cells"]["6"].get("ui").is_none(),
            "not drawn in its command's cell"
        );
        assert_eq!(v.state()["cells"]["6"]["term"]["quiet"], true);
    }

    #[test]
    fn kill_rerun_and_clear_from_buche() {
        let mut v = View::new();
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "1"]),
            json!({ "submission": {} }),
        ));
        v.outgoing(&shell(
            "close",
            json!(["$proc", "cq", "1"]),
            json!({ "outcome": { "type": "error", "code": 2 } }),
        ));
        v.incoming(&[], &json!({ "carreau": "kill", "cells": ["1"] }));
        v.incoming(&[], &json!({ "carreau": "rerun", "cells": ["1"] }));
        let r = v.take_requests();
        assert_eq!(r[0], json!({ "type": "signal", "to": ["$proc", "cq", "1"] }));
        assert_eq!(r[1], json!({ "type": "rerun", "to": ["$proc", "cq", "1"] }));
        // The rerun: reset, then running again.
        v.outgoing(&shell("reset", json!(["$proc", "cq", "1"]), json!({})));
        v.outgoing(&shell(
            "configure",
            json!(["$proc", "cq", "1"]),
            json!({ "status": "running" }),
        ));
        let cell = &v.state()["cells"]["1"];
        assert_eq!(cell["status"], "running");
        assert!(cell.get("code").is_none());
        assert_eq!(cell["$tab"]["status"], "running");
        assert_eq!(cell["term"]["ended"], false);
        v.outgoing(&shell(
            "close",
            json!(["$proc", "cq", "1"]),
            json!({ "outcome": { "type": "success" } }),
        ));
        v.incoming(&[], &json!({ "prompt": "clear" }));
        assert!(v.state()["cells"].get("1").is_none());
    }

    #[test]
    fn prompt_replacements_and_highlights() {
        let mut v = View::new();
        let content = |sel: bool| {
            let mut c = json!({ "parts": [{ "text": "ls", "style": "bold" }] });
            if sel {
                c["selection"] = json!({ "start": 2, "end": 2 });
            }
            c
        };
        v.outgoing(&shell(
            "configure",
            json!(SELF),
            json!({ "kind": "prompt", "request_id": 4, "input": { "content": content(false) } }),
        ));
        assert_eq!(v.state()["cells"]["prompt"]["v"], 0);
        assert_eq!(v.state()["cells"]["prompt"]["highlight"]["rid"], 4);
        v.outgoing(&shell(
            "configure",
            json!(SELF),
            json!({ "kind": "prompt", "input": { "content": content(true) } }),
        ));
        assert_eq!(v.state()["cells"]["prompt"]["v"], 1);
        assert_eq!(v.state()["cells"]["prompt"]["text"], "ls");
    }
}
