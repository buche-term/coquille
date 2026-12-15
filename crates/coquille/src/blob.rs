//! Blobs: content a process's state refers to, which buche fetches by byte range when something
//! shows it (an image, a video), instead of the bytes travelling in the state.
//!
//! In a state (or a patch's values), a node `{"$blob": spec, "mimetype"?: ...}` is a blob; the
//! shell resolves its spec and puts a plain reference in its place (the node's other keys stay,
//! and it gets a `size` when known):
//!
//! - `{"file": "/abs/path", "proof": "<hex>"}`: a file, immutable, which the shell reads when asked.
//!   Its proof is HMAC-SHA256, keyed by `$BUCHE_LIB_SALT`, of its size (in decimal), a newline, its
//!   first 64 KiB and its last 64 KiB (overlapping, for a file under 128 KiB): so that a process
//!   can only have the shell read what it could read itself, without either of them reading all
//!   of a file (a video may be large). Its reference is `file-<random>`, the same for the same file
//!   as long as it is unchanged (size and modification time; changed, it is another blob, and the
//!   old reference is refused).
//! - `{"content": "...", "encoding"?: "utf-8" | "base64"}`: inline (kept here), `sha256:<hex>`.
//! - `{"stream": "<name>"}`: an append-only stream the process holds and serves itself: asked
//!   `{"type": "want", "blob": name, "range": [start, end], "id"}` on its channel, it answers
//!   `{"type": "blob", "blob": name, "id", "offset", "content", "encoding"?: "base64", "size"?}`
//!   (`size`: its length so far), or with an `error` ("gone": bytes it no longer keeps). Its
//!   reference is `stream-<random>`, the same for the same name for the process's lifetime.
//!
//! A spec may say `"scope": [...]`: the blob is for that scope under the process's ui (what a
//! shell run in a shell relays: its process's ui, in its own ui). Under a shell that relays us
//! (it gave us a salt, as for libraries), specs aren't resolved here but made for it (`forward`):
//! a file's proof made again with its salt, inline content as is, a stream ours to serve to it
//! (`{"stream": ref}`, which it asks us for as a process would be: see `fetch_relayed`); each with
//! its scope, our process's ui's, in front.
//!
//! buche asks `{"type": "want", "hash": ref, "range": [start, end], "req", "scope"}` (end
//! excluded, at most MAX_RANGE bytes), and gets `{"type": "blob", "req", "hash", "offset",
//! "content", "encoding", "size", "mimetype"}` or an `error`. A blob is only served to the scope
//! that referred to it (the ui of the process whose state did).
//!
//! A shell beyond a relay that gives it no salt (+ssh: stdembed, over ssh) takes it for buche: it
//! resolves its blobs itself, and its state has its references in place of specs, which it
//! serves. Asked for a reference we don't have for a scope under a process's ui (`<id>:ui/rest`,
//! or `<id>:ui`), we pass the want on to that process, as buche made it, for the rest of the scope
//! (its own, which it checks): `{"type": "want", "hash": ref, "range", "req": ours, "scope":
//! rest}`. Its answer, `{"type": "blob", "req": ours, ...}`, goes back to buche as it is, under
//! buche's request (`relaying`). References keep their kind (a stream's stays one: buche doesn't
//! keep its bytes), and each shell on the way checks its own scopes.
//!
//! A stage of a pipeline may read its upstream's blobs too (a filter of a camera's frames): it
//! asks on its channel as buche would, by reference, `{"type": "want", "blob": ref, "range":
//! [start, end], "id"}`, and is answered as a stream's process answers, `{"type": "blob", "blob":
//! ref, "id", "offset", "content", "encoding", "size"?, "mimetype"?}` or with an `error`. It is
//! served what the pipeline's ui may have: the blobs of its stages' states (router.rs).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::SystemTime;

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::router::Router;

/// The most bytes one answer carries (buche asks for more in several).
pub const MAX_RANGE: u64 = 4 << 20;

enum Source {
    /// A file, as it was when declared (served only while it still is).
    File { path: PathBuf, size: u64, modified: Option<SystemTime> },
    Inline(Rc<Vec<u8>>),
    /// Held by a process, which answers for it.
    Stream { router: Weak<Router>, name: String },
}

struct Entry {
    source: Source,
    mimetype: Option<String>,
    /// The scopes that referred to it (and may fetch it).
    scopes: HashSet<String>,
}

/// What resolving a process's blobs needs to know of it.
pub struct Owner<'a> {
    pub process: &'a str,
    /// The scope its state is drawn in (its ui's): who may fetch its blobs.
    pub scope: String,
    pub salt: &'a str,
    pub router: Weak<Router>,
}

/// What a fetch found: bytes, or a stream to ask.
pub enum Fetched {
    Data { offset: u64, data: Vec<u8>, size: u64, mimetype: Option<String> },
    Stream { router: Rc<Router>, name: String },
}

/// How much of each end of a file its proof covers.
pub const SAMPLE: u64 = 64 << 10;

/// A file, as it was declared.
type FileKey = (PathBuf, u64, Option<SystemTime>);

/// A want passed on to a process (see the header): the process, buche's request, and the
/// reference.
type Relay = (Weak<Router>, String, String);

#[derive(Default)]
pub struct Blobs {
    entries: RefCell<HashMap<String, Entry>>,
    /// Streams' references, by process and name.
    streams: RefCell<HashMap<(String, String), String>>,
    /// Files' references, by what they were when declared.
    files: RefCell<HashMap<FileKey, String>>,
    /// Wants a stream's process has to answer: by request, the reference, and who asked (none:
    /// buche).
    pending: RefCell<HashMap<String, (String, Option<Asker>)>>,
    /// The last of the requests made for stages (`stage-<n>`).
    stage_reqs: std::cell::Cell<u64>,
    /// Wants passed on to a process, by our request.
    relays: RefCell<HashMap<String, Relay>>,
    /// The last of the requests made for those (`relay-<n>`).
    relay_reqs: std::cell::Cell<u64>,
}

/// A stage of a pipeline that asked for a stream's bytes (see the header): its router, and the
/// `id` it gave.
#[derive(Clone)]
pub struct Asker {
    pub router: Weak<Router>,
    pub id: Value,
}

impl Blobs {
    /// Put plain references in place of the `$blob` specs in `value` (a state, or a patch's ops).
    pub async fn resolve(&self, value: &mut Value, owner: &Owner<'_>) -> anyhow::Result<()> {
        let mut found = Vec::new();
        find(value, &mut String::new(), &mut found);
        for pointer in found {
            let Some(node) = value.pointer(&pointer) else { continue };
            let spec = node["$blob"].clone();
            let mimetype = node.get("mimetype").and_then(Value::as_str).map(str::to_owned);
            let (reference, size) = self.resolve_one(&spec, mimetype, owner).await?;
            if let Some(Value::Object(node)) = value.pointer_mut(&pointer) {
                node.insert("$blob".into(), json!(reference));
                if let Some(size) = size {
                    node.entry("size").or_insert(json!(size));
                }
            }
        }
        Ok(())
    }

    /// Under a shell that relays us: the `$blob` specs in `value` made for it (see the header).
    pub async fn forward(&self, value: &mut Value, owner: &Owner<'_>, parent_salt: &str) -> anyhow::Result<()> {
        let mut found = Vec::new();
        find(value, &mut String::new(), &mut found);
        for pointer in found {
            let Some(node) = value.pointer(&pointer) else { continue };
            let spec = node["$blob"].clone();
            let mimetype = node.get("mimetype").and_then(Value::as_str).map(str::to_owned);
            let up = self.forward_one(&spec, mimetype, owner, parent_salt).await?;
            if let Some(Value::Object(node)) = value.pointer_mut(&pointer) {
                node.insert("$blob".into(), up);
            }
        }
        Ok(())
    }

    async fn forward_one(&self, spec: &Value, mimetype: Option<String>, owner: &Owner<'_>, parent_salt: &str) -> anyhow::Result<Value> {
        let mut scope = vec![json!(owner.scope)];
        scope.extend(spec_scope(spec).into_iter().map(Value::from));
        let field = |k: &str| spec.get(k).and_then(Value::as_str);
        if field("stream").is_some() {
            let (reference, _) = self.resolve_one(spec, mimetype, owner).await?;
            return Ok(json!({ "stream": reference, "scope": scope }));
        }
        if field("content").is_some() {
            let mut up = spec.clone();
            up["scope"] = json!(scope);
            return Ok(up);
        }
        let (Some(file), Some(proof)) = (field("file"), field("proof")) else {
            bail!("a `$blob` is {{\"file\", \"proof\"}}, {{\"content\"}} or {{\"stream\"}}");
        };
        let path = PathBuf::from(file);
        if !path.is_absolute() {
            bail!("blob: not an absolute path: {file}");
        }
        let given = hex::decode(proof.to_lowercase()).unwrap_or_default();
        let (p, salt, parent) = (path.clone(), owner.salt.to_owned(), parent_salt.to_owned());
        let (mac, up) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> { Ok((sample_file(&p, &salt)?.2, sample_file(&p, &parent)?.2)) })
            .await?
            .with_context(|| format!("blob: {file}"))?;
        if !same(&mac, &given) {
            bail!("blob: the proof does not match {file}");
        }
        Ok(json!({ "file": file, "proof": hex::encode(up), "scope": scope }))
    }

    async fn resolve_one(&self, spec: &Value, mimetype: Option<String>, owner: &Owner<'_>) -> anyhow::Result<(String, Option<u64>)> {
        let field = |k: &str| spec.get(k).and_then(Value::as_str);
        // (For its ui, or a scope under it the spec names.)
        let scope = std::iter::once(owner.scope.clone()).chain(spec_scope(spec)).collect::<Vec<_>>().join("/");
        let scope = &scope;
        if let Some(name) = field("stream") {
            let key = (owner.process.to_owned(), name.to_owned());
            let reference = self
                .streams
                .borrow_mut()
                .entry(key)
                .or_insert_with(|| format!("stream-{}", hex::encode(rand::random::<[u8; 16]>())))
                .clone();
            self.add(&reference, Source::Stream { router: owner.router.clone(), name: name.to_owned() }, mimetype, scope);
            return Ok((reference, None));
        }
        if let Some(content) = field("content") {
            let data = match spec.get("encoding").and_then(Value::as_str).unwrap_or("utf-8") {
                "utf-8" => content.as_bytes().to_vec(),
                "base64" => BASE64.decode(content).context("blob: its base64")?,
                other => bail!("blob: unknown encoding {other:?}"),
            };
            let reference = format!("sha256:{}", hex::encode(Sha256::digest(&data)));
            let size = data.len() as u64;
            self.add(&reference, Source::Inline(Rc::new(data)), mimetype, scope);
            return Ok((reference, Some(size)));
        }
        let (Some(file), Some(proof)) = (field("file"), field("proof")) else {
            bail!("a `$blob` is {{\"file\", \"proof\"}}, {{\"content\"}} or {{\"stream\"}}");
        };
        let path = PathBuf::from(file);
        if !path.is_absolute() {
            bail!("blob: not an absolute path: {file}");
        }
        let given = hex::decode(proof.to_lowercase()).unwrap_or_default();
        let (p, salt) = (path.clone(), owner.salt.to_owned());
        let (size, modified, mac) = tokio::task::spawn_blocking(move || sample_file(&p, &salt))
            .await?
            .with_context(|| format!("blob: {file}"))?;
        if !same(&mac, &given) {
            bail!("blob: the proof does not match {file}");
        }
        let reference = self
            .files
            .borrow_mut()
            .entry((path.clone(), size, modified))
            .or_insert_with(|| format!("file-{}", hex::encode(rand::random::<[u8; 16]>())))
            .clone();
        self.add(&reference, Source::File { path, size, modified }, mimetype, scope);
        Ok((reference, Some(size)))
    }

    fn add(&self, reference: &str, source: Source, mimetype: Option<String>, scope: &str) {
        let mut entries = self.entries.borrow_mut();
        let entry = entries.entry(reference.to_owned()).or_insert_with(|| Entry { source, mimetype: None, scopes: HashSet::new() });
        if mimetype.is_some() {
            entry.mimetype = mimetype;
        }
        entry.scopes.insert(scope.to_owned());
    }

    /// Whether blob `reference` is ours, for `scope`.
    pub fn has(&self, reference: &str, scope: &str) -> bool {
        self.entries.borrow().get(reference).is_some_and(|e| e.scopes.contains(scope))
    }

    /// Bytes `start..end` of blob `reference`, for `scope` (if it referred to it).
    pub async fn fetch(&self, reference: &str, start: u64, end: u64, scope: &str) -> anyhow::Result<Fetched> {
        self.fetch_for(reference, start, end, Some(scope)).await
    }

    /// Bytes of blob `reference`, for the shell that relays us (which checks who may have them).
    pub async fn fetch_relayed(&self, reference: &str, start: u64, end: u64) -> anyhow::Result<Fetched> {
        self.fetch_for(reference, start, end, None).await
    }

    async fn fetch_for(&self, reference: &str, start: u64, end: u64, scope: Option<&str>) -> anyhow::Result<Fetched> {
        let (source, mimetype) = {
            let entries = self.entries.borrow();
            let entry = entries
                .get(reference)
                .filter(|e| scope.is_none_or(|s| e.scopes.contains(s)))
                .ok_or_else(|| anyhow!("no blob {reference} for this scope"))?;
            let source = match &entry.source {
                Source::File { path, size, modified } => Source::File { path: path.clone(), size: *size, modified: *modified },
                Source::Inline(data) => Source::Inline(data.clone()),
                Source::Stream { router, name } => Source::Stream { router: router.clone(), name: name.clone() },
            };
            (source, entry.mimetype.clone())
        };
        let end = end.min(start.saturating_add(MAX_RANGE));
        match source {
            Source::Inline(data) => {
                let size = data.len() as u64;
                let (s, e) = (start.min(size) as usize, end.min(size) as usize);
                Ok(Fetched::Data { offset: s as u64, data: data[s..e.max(s)].to_vec(), size, mimetype })
            }
            Source::File { path, size, modified } => {
                let data = tokio::task::spawn_blocking(move || read_range(&path, size, modified, start, end)).await??;
                Ok(Fetched::Data { offset: start.min(size), data, size, mimetype })
            }
            Source::Stream { router, name } => {
                let router = router.upgrade().ok_or_else(|| anyhow!("gone: its process ended"))?;
                Ok(Fetched::Stream { router, name })
            }
        }
    }

    /// A want of buche's (request `req`, for `reference`) passed on to `router`'s process, which
    /// serves that reference itself (see the header): the request to make of it.
    pub fn relaying(&self, router: &Rc<Router>, req: &str, reference: &str) -> String {
        let n = self.relay_reqs.get() + 1;
        self.relay_reqs.set(n);
        let ours = format!("relay-{n}");
        let mut relays = self.relays.borrow_mut();
        // (Those of processes that have ended won't be answered.)
        relays.retain(|_, (r, _, _)| r.strong_count() > 0);
        relays.insert(ours.clone(), (Rc::downgrade(router), req.to_owned(), reference.to_owned()));
        ours
    }

    /// `router`'s process answering a want passed on to it (our request `ours`): buche's request
    /// and the reference, if it was one (and passed on to that process).
    pub fn relay_answered(&self, ours: &str, router: &Rc<Router>) -> Option<(String, String)> {
        let mut relays = self.relays.borrow_mut();
        let (to, _, _) = relays.get(ours)?;
        if !to.upgrade().is_some_and(|r| Rc::ptr_eq(&r, router)) {
            return None;
        }
        relays.remove(ours).map(|(_, req, reference)| (req, reference))
    }

    /// A want a stream's process is to answer (request `req`, for `reference`).
    pub fn waiting(&self, req: &str, reference: &str) {
        self.pending.borrow_mut().insert(req.to_owned(), (reference.to_owned(), None));
    }

    /// A want a stream's process is to answer, for a stage of a pipeline: the request to make
    /// of it.
    pub fn waiting_for(&self, reference: &str, asker: Asker) -> String {
        let n = self.stage_reqs.get() + 1;
        self.stage_reqs.set(n);
        let req = format!("stage-{n}");
        self.pending.borrow_mut().insert(req.clone(), (reference.to_owned(), Some(asker)));
        req
    }

    /// A process's answer to a want: the reference it was for, its mimetype, and the stage that
    /// asked (none: buche), if the want was one (and the stream that process's).
    pub fn answered(&self, req: &str, router: &Rc<Router>) -> Option<(String, Option<String>, Option<Asker>)> {
        let (reference, asker) = self.pending.borrow().get(req).cloned()?;
        let entries = self.entries.borrow();
        let entry = entries.get(&reference)?;
        let Source::Stream { router: owner, .. } = &entry.source else { return None };
        if !owner.upgrade().is_some_and(|o| Rc::ptr_eq(&o, router)) {
            return None;
        }
        self.pending.borrow_mut().remove(req);
        Some((reference, entry.mimetype.clone(), asker))
    }

    /// What buche is told for a fetch: the fields of a `blob` answer.
    pub fn answer_fields(offset: u64, data: &[u8], size: Option<u64>, mimetype: Option<&str>) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("offset".into(), json!(offset));
        out.insert("content".into(), json!(BASE64.encode(data)));
        out.insert("encoding".into(), json!("base64"));
        if let Some(size) = size {
            out.insert("size".into(), json!(size));
        }
        if let Some(m) = mimetype {
            out.insert("mimetype".into(), json!(m));
        }
        out
    }
}

/// The scope a spec names, under its process's ui: plain names.
fn spec_scope(spec: &Value) -> Vec<String> {
    spec.get("scope")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty() && !s.contains('/'))
        .map(str::to_owned)
        .collect()
}

/// The JSON pointers of the nodes in `v` whose `$blob` is a spec (an object) to resolve.
fn find(v: &Value, at: &mut String, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if m.get("$blob").is_some_and(Value::is_object) {
                out.push(at.clone());
            }
            for (k, c) in m {
                if k == "$blob" {
                    continue;
                }
                let len = at.len();
                at.push('/');
                at.push_str(&k.replace('~', "~0").replace('/', "~1"));
                find(c, at, out);
                at.truncate(len);
            }
        }
        Value::Array(a) => {
            for (i, c) in a.iter().enumerate() {
                let len = at.len();
                at.push('/');
                at.push_str(&i.to_string());
                find(c, at, out);
                at.truncate(len);
            }
        }
        _ => {}
    }
}

/// A file's size, modification time, and its proof's HMAC under `salt` (its size, its first and
/// last SAMPLE bytes). Opened non-blocking, so a FIFO can't hang the shell.
fn sample_file(path: &PathBuf, salt: &str) -> anyhow::Result<(u64, Option<SystemTime>, Vec<u8>)> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    let size = meta.len();
    let n = size.min(SAMPLE);
    let mut head = vec![0u8; n as usize];
    file.read_exact_at(&mut head, 0)?;
    let mut tail = vec![0u8; n as usize];
    file.read_exact_at(&mut tail, size - n)?;
    Ok((size, meta.modified().ok(), sample_proof(salt, size, &head, &tail)))
}

/// The proof's HMAC, of a file of `size` bytes beginning with `head` and ending with `tail`.
fn sample_proof(salt: &str, size: u64, head: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(salt.as_bytes()).expect("HMAC takes any key");
    mac.update(format!("{size}\n").as_bytes());
    mac.update(head);
    mac.update(tail);
    mac.finalize().into_bytes().to_vec()
}

/// A file blob's proof (hex), for content `data` (what a process computes).
#[cfg(test)]
pub fn blob_proof(salt: &str, data: &[u8]) -> String {
    let n = data.len().min(SAMPLE as usize);
    hex::encode(sample_proof(salt, data.len() as u64, &data[..n], &data[data.len() - n..]))
}

/// Bytes `start..end` of a file declared as `size` bytes, last modified `modified`: only if it
/// still is (a file changed since is not the blob any more).
fn read_range(path: &PathBuf, size: u64, modified: Option<SystemTime>, start: u64, end: u64) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| path.display().to_string())?;
    let meta = file.metadata()?;
    if meta.len() != size || meta.modified().ok() != modified {
        bail!("{}: changed since it was declared", path.display());
    }
    let (s, e) = (start.min(size), end.min(size).max(start.min(size)));
    let mut data = vec![0u8; (e - s) as usize];
    file.read_exact_at(&mut data, s)?;
    Ok(data)
}

/// Whether two MACs are the same, in constant time.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(salt: &str) -> Owner<'_> {
        Owner { process: "4", scope: "4:ui".into(), salt, router: Weak::new() }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_inline_and_streams_resolve_to_references() {
        let dir = std::env::temp_dir().join(format!("cq-blob-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let salt = "s".repeat(64);
        let proof = blob_proof(&salt, b"0123456789");
        let blobs = Blobs::default();
        let mut state = json!({
            "video": { "$blob": { "file": path, "proof": proof }, "mimetype": "video/webm" },
            "list": [{ "$blob": { "content": "aGk=", "encoding": "base64" } }],
            "live": { "$blob": { "stream": "cam" } },
        });
        blobs.resolve(&mut state, &owner(&salt)).await.unwrap();
        let video = state["video"]["$blob"].as_str().unwrap().to_owned();
        assert!(video.starts_with("file-") && video.len() == 37);
        // (The same file again: the same reference.)
        let mut again = json!({ "$blob": { "file": path, "proof": proof } });
        blobs.resolve(&mut again, &owner(&salt)).await.unwrap();
        assert_eq!(again["$blob"], video);
        assert_eq!(state["video"]["size"], 10);
        assert_eq!(state["video"]["mimetype"], "video/webm");
        // (Ours, for the scope that referred to it only.)
        assert!(blobs.has(&video, "4:ui"));
        assert!(!blobs.has(&video, "5:ui"));
        assert!(!blobs.has(&format!("file-{}", "0".repeat(32)), "4:ui"));
        assert_eq!(state["list"][0]["$blob"], format!("sha256:{}", crate::util::sha256_hex(b"hi")));
        let live = state["live"]["$blob"].as_str().unwrap().to_owned();
        assert!(live.starts_with("stream-"));
        // (The same stream again: the same reference.)
        let mut again = json!({ "$blob": { "stream": "cam" } });
        blobs.resolve(&mut again, &owner(&salt)).await.unwrap();
        assert_eq!(again["$blob"], live);
        // Ranges, for its scope only; a range past the end is cut; a file changed is refused.
        match blobs.fetch(&video, 2, 5, "4:ui").await.unwrap() {
            Fetched::Data { offset, data, size, mimetype } => {
                assert_eq!((offset, data.as_slice(), size), (2, &b"234"[..], 10));
                assert_eq!(mimetype.as_deref(), Some("video/webm"));
            }
            Fetched::Stream { .. } => panic!("a file"),
        }
        match blobs.fetch(&video, 8, 100, "4:ui").await.unwrap() {
            Fetched::Data { data, .. } => assert_eq!(data, b"89"),
            Fetched::Stream { .. } => panic!("a file"),
        }
        assert!(matches!(blobs.fetch(&video, 0, 4, "5:ui").await, Err(_)));
        // (A stream whose process is gone.)
        assert!(matches!(blobs.fetch(&live, 0, 4, "4:ui").await, Err(e) if e.to_string().starts_with("gone")));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, b"0123456789!").unwrap();
        assert!(matches!(blobs.fetch(&video, 0, 4, "4:ui").await, Err(_)));
        // (Changed: another proof, another reference.)
        let mut changed = json!({ "$blob": { "file": path, "proof": blob_proof(&salt, b"0123456789!") } });
        blobs.resolve(&mut changed, &owner(&salt)).await.unwrap();
        assert_ne!(changed["$blob"], video);
        // A wrong proof (a full-content HMAC, say).
        let mut full = json!({ "$blob": { "file": path, "proof": crate::library::library_proof(&salt, b"0123456789!") } });
        assert!(blobs.resolve(&mut full, &owner(&salt)).await.is_err());
        // A large file: only its ends count.
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let bigpath = dir.join("big.bin");
        std::fs::write(&bigpath, &big).unwrap();
        let mut b = json!({ "$blob": { "file": bigpath, "proof": blob_proof(&salt, &big) } });
        blobs.resolve(&mut b, &owner(&salt)).await.unwrap();
        assert_eq!(b["size"], 300_000);
        // A wrong proof.
        let mut bad = json!({ "$blob": { "file": path, "proof": "00" } });
        assert!(blobs.resolve(&mut bad, &owner(&salt)).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
