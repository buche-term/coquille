//! Pending approval requests: things the shell wants the user's go-ahead
//! for (reloading a configuration that changed, trusting a directory's). The
//! prompt's context says when some are pending; the `requests` builtin opens
//! a view of them (a cell drawn by a component of the shell's), where the
//! user approves or ignores each one. An answered request stays in the view,
//! done, saying what came of it; once none is left to answer, the view goes
//! after a moment (ANSWERED_SHOWN_MS).

use serde_json::{Value, json};


/// A pending request, as the requests view shows it.
#[derive(Clone, Debug)]
pub struct PendingRequest {
    /// Identifies the request (answers name it).
    pub id: String,
    /// What is asked, in a few words: in the prompt's context, when it is
    /// the only one pending.
    pub summary: String,
    /// What is asked, as the view's heading.
    pub title: String,
    /// Details, one line each (e.g. the files that changed).
    pub details: Vec<String>,
    /// The labels of the approve and ignore buttons.
    pub approve: String,
    pub ignore: String,
}

impl PendingRequest {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "summary": self.summary,
            "title": self.title,
            "details": self.details,
            "approve": self.approve,
            "ignore": self.ignore,
        })
    }
}

/// How long the requests view stays once nothing is left to answer, showing what was done (ms).
pub const ANSWERED_SHOWN_MS: u64 = 1500;

/// How an answer went: done as asked, set aside, or not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutcomeKind {
    Done,
    Ignored,
    Failed,
}

/// What came of an answer, as the view says it.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub kind: OutcomeKind,
    pub text: String,
}

impl Outcome {
    pub fn new(kind: OutcomeKind, text: impl Into<String>) -> Self {
        Outcome { kind, text: text.into() }
    }
}

/// A reload's outcome: `what` (done), or done with problems (shown apart, as errors).
pub fn reloaded(problems: usize, what: &str) -> Outcome {
    match problems {
        0 => Outcome::new(OutcomeKind::Done, what),
        1 => Outcome::new(OutcomeKind::Failed, format!("{what}, with a problem (see the error)")),
        n => Outcome::new(OutcomeKind::Failed, format!("{what}, with {n} problems (see the errors)")),
    }
}

/// A request answered, and what came of it.
#[derive(Clone, Debug)]
pub struct AnsweredRequest {
    pub request: PendingRequest,
    pub outcome: Outcome,
}

/// The user's answer to a request, from the view.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    Approve,
    Ignore,
}

/// What the prompt's context says about the pending requests (None: none).
pub fn pending_summary(requests: &[PendingRequest]) -> Option<String> {
    match requests {
        [] => None,
        [one] => Some(one.summary.clone()),
        many => Some(format!("{} requests are pending", many.len())),
    }
}

/// The requests view's component (`cq-requests`: confined, see resources/requests.js). It shows
/// the requests in its node, and says `{request, answer}` (approve or ignore) or `{dismiss: true}`
/// (Escape). Keyboard: ↑/↓ (or k/j) select, Enter or a approves, i or Delete ignores, Escape
/// closes.
const COMPONENT: &str = include_str!("../resources/requests.js");

/// The component's name.
const NAME: &str = "cq-requests";

/// What the requests view's `$ui` is sent first: its component.
pub fn requests_components() -> Value {
    json!({ "type": "components", "components": { NAME: COMPONENT.trim() } })
}

/// What the requests view's `$ui` is sent to show `requests` (again, as they change), and those
/// `answered` since it opened.
pub fn render_requests(requests: &[PendingRequest], answered: &[AnsweredRequest]) -> Value {
    let requests: Vec<Value> = requests.iter().map(PendingRequest::to_json).collect();
    let answered: Vec<Value> = answered
        .iter()
        .map(|a| {
            let kind = match a.outcome.kind {
                OutcomeKind::Done => "done",
                OutcomeKind::Ignored => "ignored",
                OutcomeKind::Failed => "failed",
            };
            json!({ "id": a.request.id, "title": a.request.title, "details": a.request.details, "outcome": a.outcome.text, "kind": kind })
        })
        .collect();
    json!({ "type": "state", "state": { "$component": NAME, "requests": requests, "answered": answered } })
}
