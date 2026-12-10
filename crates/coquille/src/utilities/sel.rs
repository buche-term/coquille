//! sel: run a command (a picker: fzf, say) on the prompt's selection, and put
//! its output back into the prompt.
//!
//! Run from coquille, sel finds the prompt as it stood when it was submitted
//! (its text and selection) in $CQ_CURRENT_COMMAND, the command message
//! coquille dispatched. It replaces %selection, %dirname and %basename in the
//! command's arguments, runs it, and sends the shell a prompt `configure`
//! with the output (each line shell-quoted, joined with spaces) in place of
//! the selection — or, with --submit, submits the resulting command line.
//! It addresses the shell (["$shell"]), so it must be one of coquille's
//! control-commands. It says so on its channel (fd $BUCHE_FD, 3: coquille's
//! router passes what is for the shell on), after its ack. The command it
//! runs gets no channel (it draws on the terminal, /dev/tty): neither our
//! fd 3 nor $BUCHE_FD/$BUCHE_CHANNEL.
//!
//! Outside of buche (no channel), it prints what it would insert.
//!
//! Positions (--start, --end, and the selection in $CQ_CURRENT_COMMAND) are
//! in UTF-16 code units, as buche counts them.

use std::os::fd::RawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

use clap::Parser;
use coquille::channel::{claim, write_line};
use coquille::util::{expand_user, utf16_len, utf16_to_byte};
use coquille::words::{quote, units, unquote};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "sel",
    about = "Run a command on the prompt's selection; put its output back into the prompt"
)]
struct Cli {
    /// Prompt text in which to replace a range (default: from $CQ_CURRENT_COMMAND)
    #[arg(long)]
    text: Option<String>,

    /// Start of the replaced range
    #[arg(long)]
    start: Option<usize>,

    /// End of the replaced range
    #[arg(long)]
    end: Option<usize>,

    /// Replace the whole prompt (not just the range)
    #[arg(long)]
    replace: bool,

    /// Widen the range to the space-separated unit(s) it is in
    #[arg(long)]
    select_unit: bool,

    /// Wrap the result in this command line (%result: where it goes) rather
    /// than put it back where the selection was
    #[arg(long)]
    pattern: Option<String>,

    /// Submit the resulting command to the shell instead of leaving it in the
    /// prompt for the user to run
    #[arg(long)]
    submit: bool,

    /// The command to run; %selection, %dirname and %basename in its
    /// arguments are replaced by the selection, its directory and its last
    /// component
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// Widen [start, end) to the whole units it touches. (Between two units, a
/// cursor stays an empty range.)
fn select_unit(text: &[char], mut start: usize, mut end: usize) -> (usize, usize) {
    for (s, e) in units(text) {
        if s <= start && start <= e {
            start = s;
        }
        if s <= end && end <= e {
            end = e;
        }
    }
    (start, end)
}

/// A path's directory and last component, as Python's `os.path.split`.
fn split_path(path: &str) -> (String, String) {
    let i = path.rfind('/').map_or(0, |i| i + 1);
    let (head, tail) = path.split_at(i);
    let trimmed = head.trim_end_matches('/');
    let head = if trimmed.is_empty() { head } else { trimmed };
    (head.to_owned(), tail.to_owned())
}

/// %selection, %dirname and %basename in the command's arguments: the
/// selection (unquoted, ~ expanded), its directory ("." if it has none, as
/// with dirname(1)) and its last component (after the last /: a selection
/// ending in / has an empty one). %result: the output, for the --pattern
/// built once the command has run. Each argument stays one argument, even
/// if empty (`-q %basename` gives -q '').
fn substitute(command: &[String], selection: &str, result: Option<&str>) -> Vec<String> {
    let value = unquote(selection);
    let (dirname, basename) = split_path(&value);
    let dirname = if dirname.is_empty() { ".".to_owned() } else { dirname };
    let mut values = vec![
        ("%selection", expand_user(&value)),
        ("%dirname", expand_user(&dirname)),
        ("%basename", basename),
    ];
    if let Some(result) = result {
        values.push(("%result", result.to_owned()));
    }
    command
        .iter()
        .map(|arg| {
            let mut out = String::new();
            let mut rest = arg.as_str();
            while let Some(i) = rest.find('%') {
                out.push_str(&rest[..i]);
                rest = &rest[i..];
                match values.iter().find(|(key, _)| rest.starts_with(key)) {
                    Some((key, value)) => {
                        out.push_str(value);
                        rest = &rest[key.len()..];
                    }
                    None => {
                        out.push('%');
                        rest = &rest[1..];
                    }
                }
            }
            out + rest
        })
        .collect()
}

/// The lines of a text, as Python's `str.splitlines` makes them.
fn split_lines(text: &str) -> Vec<String> {
    let breaks = [
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    let mut lines = vec![];
    let mut rest = text;
    while !rest.is_empty() {
        let Some(i) = rest.find(breaks) else {
            lines.push(rest.to_owned());
            break;
        };
        lines.push(rest[..i].to_owned());
        let len = if rest[i..].starts_with("\r\n") {
            2
        } else {
            rest[i..].chars().next().unwrap().len_utf8()
        };
        rest = &rest[i + len..];
    }
    lines
}

/// Our channel to the shell (fd $BUCHE_FD), its ack written; None outside of buche. (No
/// feedback, nothing read: what we have to say goes up, that's all.) It is kept from the command
/// we run (close-on-exec): that one gets no channel.
fn channel() -> Option<RawFd> {
    let fd = claim(json!({ "feedback_down": false }))?;
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Some(fd)
}

fn send(fd: RawFd, message: &Value) {
    write_line(fd, &message.to_string());
}

/// What the command did: its exit status (128 + the signal, if one ended
/// it), and what it wrote.
struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run the command, its stdout and stderr captured (its stdin and terminal
/// are ours: a picker draws on /dev/tty). It gets no channel: we hold ours
/// (fd 3, close-on-exec, see `channel`), and a claim of its own on it, while
/// we live, would be refused (a violation) — nor does it see the variables
/// that name one.
fn run_command(command: &[String]) -> Result<Outcome, String> {
    let child = Command::new(&command[0])
        .args(&command[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("BUCHE_FD")
        .env_remove("BUCHE_CHANNEL")
        .spawn()
        .map_err(|e| format!("{}: {e}", command[0]))?;
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    let code = output
        .status
        .code()
        .unwrap_or_else(|| 128 + output.status.signal().unwrap_or(0));
    Ok(Outcome {
        code,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn run(cli: Cli) -> Result<i32, String> {
    let current: Option<Value> = match std::env::var("CQ_CURRENT_COMMAND") {
        Ok(raw) => Some(serde_json::from_str(&raw).map_err(|e| format!("bad $CQ_CURRENT_COMMAND: {e}"))?),
        Err(_) => None,
    };

    // With no explicit --text/--start/--end, take the prompt as it stood when
    // sel was submitted, and its selection, from $CQ_CURRENT_COMMAND.
    let (text, start, end) = match (cli.text, cli.start, cli.end) {
        (Some(text), Some(start), Some(end)) => (text, start, end),
        (text, start, end) => {
            let current = current
                .as_ref()
                .ok_or("no --text/--start/--end given and no $CQ_CURRENT_COMMAND")?;
            let text = match text {
                Some(text) => text,
                None => current
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("no text in $CQ_CURRENT_COMMAND")?
                    .into(),
            };
            // A submission that never went through the prompt (`cq -c`, a
            // command we submitted ourselves) carries no selection: the
            // cursor is at the end of the text.
            let at = |name| {
                current
                    .pointer(&format!("/selection/{name}"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
            };
            let start = start.or_else(|| at("start")).unwrap_or(utf16_len(&text));
            let end = end.or_else(|| at("end")).unwrap_or(start);
            (text, start, end)
        }
    };

    // Where the command running us was performed, when not in the prompt (an
    // inherited binding fired in a cell: buche's `anchor`): what we submit is
    // shown relative to that cell.
    let anchor = current
        .as_ref()
        .and_then(|c| c.get("anchor"))
        .filter(|a| !matches!(a, Value::Null) && a.as_array().is_none_or(|a| !a.is_empty()))
        .cloned();

    if cli.command.is_empty() {
        return Err("no command given".into());
    }
    // (In characters, from here on.)
    let char_index = |n| text[..utf16_to_byte(&text, n)].chars().count();
    let (mut start, mut end) = (char_index(start), char_index(end));
    let chars: Vec<char> = text.chars().collect();
    end = end.max(start);
    if cli.replace {
        (start, end) = (0, chars.len());
    } else if cli.select_unit {
        (start, end) = select_unit(&chars, start, end);
    }
    let selection: String = chars[start..end].iter().collect();
    let command = substitute(&cli.command, &selection, None);
    let control = channel();
    // (The picker gets no channel: it draws on the terminal.)
    let outcome = run_command(&command)?;
    eprint!("{}", outcome.stderr);

    // Each line of output is shell-quoted; lines are joined with a space.
    let lines = if outcome.code == 0 {
        split_lines(&outcome.stdout)
    } else {
        vec![]
    };
    let mut insert = lines.iter().map(|l| quote(l)).collect::<Vec<_>>().join(" ");

    if !lines.is_empty()
        && let Some(pattern) = &cli.pattern
    {
        // The output goes into the pattern at %result, which makes a command
        // line of its own: there is no selection left to put it back into,
        // so the pattern stands for the whole prompt.
        insert = substitute(std::slice::from_ref(pattern), &selection, Some(&insert)).remove(0);
        (start, end) = (0, chars.len());
    }

    // The prompt as it would stand with the output in place of the range,
    // and the cursor after it.
    let before: String = chars[..start].iter().collect();
    let new_text = before.clone() + &insert + &chars[end..].iter().collect::<String>();
    let new_pos = utf16_len(&before) + utf16_len(&insert);

    let Some(fd) = control else {
        if !insert.is_empty() {
            println!("{insert}");
        }
        return Ok(outcome.code);
    };

    if !lines.is_empty() && cli.submit {
        // Empty the prompt and take the focus to it first: what it holds is
        // the text we were submitted with, frozen as it stood, and we may
        // well hold the focus ourselves (a `@pop` picker, say) — the command
        // is the prompt's to run, not ours. Not when we were run from a cell
        // (an anchor): the prompt's text isn't what we got (that was empty),
        // and is left alone; what we submit takes the focus instead.
        if anchor.is_none() {
            send(
                fd,
                &json!({
                    "type": "configure",
                    "kind": "prompt",
                    "from": ["$proc"],
                    "to": ["$shell"],
                    "focus": true,
                    "input": { "content": { "parts": [{ "text": "" }], "selection": { "start": 0, "end": 0 } } },
                }),
            );
        }
        // Then submit it as the terminal submits what was typed: a `command`
        // for the shell with the submit action, which echoes the command,
        // records it in the history and runs it as a process of its own.
        let mut command = json!({
            "type": "command",
            "from": ["$proc"],
            "to": ["$shell"],
            "action": { "builtin": "submit" },
            "text": new_text,
        });
        if let Some(anchor) = anchor {
            command["anchor"] = anchor;
            command["focus"] = json!(true);
        }
        send(fd, &command);
        return Ok(outcome.code);
    }

    // Update the shell's prompt in place (the shell relays the configure to
    // the terminal under its own prompt address): the output replaces the
    // range, cursor after it, and the prompt takes the focus back. If the
    // command failed or printed nothing (fzf cancelled, say), the prompt is
    // left as it was, and only takes the focus back. Run from a cell (an
    // anchor), we got no text to put the output into: the prompt's own is
    // left alone.
    if anchor.is_some() {
        return Ok(outcome.code);
    }
    let mut message =
        json!({ "type": "configure", "kind": "prompt", "from": ["$proc"], "to": ["$shell"], "focus": true });
    if !lines.is_empty() {
        message["input"] = json!({ "content": {
            "parts": [{ "text": new_text }],
            "selection": { "start": new_pos, "end": new_pos },
        } });
    }
    send(fd, &message);
    Ok(outcome.code)
}

fn main() {
    let code = run(Cli::parse()).unwrap_or_else(|err| {
        eprintln!("sel: {err}");
        1
    });
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn selects_units() {
        assert_eq!(select_unit(&chars("cat foo/bar baz"), 6, 6), (4, 11));
        assert_eq!(select_unit(&chars("a  b"), 2, 2), (2, 2));
    }

    #[test]
    fn splits_paths_like_python() {
        assert_eq!(split_path("a/b"), ("a".into(), "b".into()));
        assert_eq!(split_path("/a"), ("/".into(), "a".into()));
        assert_eq!(split_path("a//b"), ("a".into(), "b".into()));
        assert_eq!(split_path("a/"), ("a".into(), "".into()));
        assert_eq!(split_path("b"), ("".into(), "b".into()));
    }

    #[test]
    fn substitutes() {
        let cmd = vec!["-q".into(), "%basename".into(), "%dirname/x".into(), "100%".into()];
        assert_eq!(
            substitute(&cmd, "'src/my file'", None),
            vec!["-q", "my file", "src/x", "100%"]
        );
        assert_eq!(substitute(&cmd, "f", None)[2], "./x");
        assert_eq!(substitute(&["bed %result".into()], "", Some("a b")), vec!["bed a b"]);
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            substitute(&["%selection".into()], "~/x", None),
            vec![format!("{home}/x")]
        );
    }

    #[test]
    fn lines_like_python() {
        assert_eq!(split_lines("a\nb\r\nc\rd\n"), vec!["a", "b", "c", "d"]);
        assert_eq!(split_lines(""), Vec::<String>::new());
        assert_eq!(split_lines("\n"), vec![""]);
    }
}
