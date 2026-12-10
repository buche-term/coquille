//! Keys, as buche sends them (data: key, code, modifiers), into what a terminal program reads:
//! here, next to the emulator, which knows the modes (application cursor keys, bracketed
//! paste).

use serde_json::Value;

const CSI: &str = "\x1b[";
const SS3: &str = "\x1bO";

fn tilde(key: &str) -> Option<u8> {
    Some(match key {
        "Insert" => 2,
        "Delete" => 3,
        "PageUp" => 5,
        "PageDown" => 6,
        "F5" => 15,
        "F6" => 17,
        "F7" => 18,
        "F8" => 19,
        "F9" => 20,
        "F10" => 21,
        "F11" => 23,
        "F12" => 24,
        _ => return None,
    })
}

fn cursor(key: &str) -> Option<char> {
    Some(match key {
        "ArrowUp" => 'A',
        "ArrowDown" => 'B',
        "ArrowRight" => 'C',
        "ArrowLeft" => 'D',
        "Home" => 'H',
        "End" => 'F',
        _ => return None,
    })
}

fn ss3_f(key: &str) -> Option<char> {
    Some(match key {
        "F1" => 'P',
        "F2" => 'Q',
        "F3" => 'R',
        "F4" => 'S',
        _ => return None,
    })
}

/// The bytes for a key event (`{key, code, altKey, ctrlKey, metaKey, shiftKey}`); empty: none
/// (a modifier alone, a chord left to the system).
pub fn key_bytes(k: &Value, app_cursor: bool) -> String {
    let flag = |name: &str| k.get(name).and_then(Value::as_bool).unwrap_or(false);
    let (shift, alt, ctrl, meta) = (flag("shiftKey"), flag("altKey"), flag("ctrlKey"), flag("metaKey"));
    let key = k.get("key").and_then(Value::as_str).unwrap_or_default();
    let m = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    if meta {
        return String::new();
    }
    if let Some(c) = cursor(key) {
        return if m > 1 {
            format!("{CSI}1;{m}{c}")
        } else {
            format!("{}{c}", if app_cursor { SS3 } else { CSI })
        };
    }
    if let Some(n) = tilde(key) {
        return if m > 1 {
            format!("{CSI}{n};{m}~")
        } else {
            format!("{CSI}{n}~")
        };
    }
    if let Some(c) = ss3_f(key) {
        return if m > 1 {
            format!("{CSI}1;{m}{c}")
        } else {
            format!("{SS3}{c}")
        };
    }
    match key {
        "Enter" => return if alt { "\x1b\r" } else { "\r" }.into(),
        "Backspace" => {
            return if ctrl {
                "\x08"
            } else if alt {
                "\x1b\x7f"
            } else {
                "\x7f"
            }
            .into();
        }
        "Tab" => return if shift { format!("{CSI}Z") } else { "\t".into() },
        "Escape" => return "\x1b".into(),
        _ => {}
    }
    let mut chars = key.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return String::new();
    };
    if ctrl {
        let up = ch.to_ascii_uppercase() as u32;
        let b = if (64..=95).contains(&up) {
            char::from_u32(up & 31).unwrap_or('\0')
        } else if ch == ' ' || ch == '2' {
            '\0'
        } else if ch == '/' {
            '\x1f'
        } else {
            return String::new();
        };
        return if alt { format!("\x1b{b}") } else { b.to_string() };
    }
    if alt { format!("\x1b{ch}") } else { ch.to_string() }
}

/// Pasted text: bracketed if the program asked; lines end in CR, as typed.
pub fn paste_bytes(text: &str, bracketed: bool) -> String {
    let t = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed { format!("\x1b[200~{t}\x1b[201~") } else { t }
}

/// What mouse reporting the program asked for: which events (`level`), and how to encode them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct MouseMode {
    /// 0: none; 1: presses, releases, wheel (1000); 2: and motion with a button held (1002);
    /// 3: and all motion (1003).
    pub level: u8,
    /// SGR encoding (1006): `CSI < b ; x ; y M/m`, any size.
    pub sgr: bool,
    /// UTF-8 encoding of the coordinates (1005).
    pub utf8: bool,
}

/// A mouse event, as buche sends it (`{pty: "mouse", event: "press" | "release" | "motion" |
/// "wheel", button?: 0 | 1 | 2, up?, count?, col, row, shiftKey, altKey, ctrlKey}`: cells from
/// the screen's top left, 0-based), as the program asked for it ("" if it asked for none such).
pub fn mouse_bytes(m: &Value, mode: MouseMode) -> String {
    if mode.level == 0 {
        return String::new();
    }
    let (Some(col), Some(row)) = (m["col"].as_u64(), m["row"].as_u64()) else {
        return String::new();
    };
    let button = m["button"].as_u64().filter(|b| *b <= 2);
    let flag = |k: &str| m[k].as_bool().unwrap_or(false);
    let mods = if flag("shiftKey") { 4 } else { 0 } + if flag("altKey") { 8 } else { 0 } + if flag("ctrlKey") { 16 } else { 0 };
    let (code, release, times) = match m["event"].as_str() {
        Some("press") => match button {
            Some(b) => (b, false, 1),
            None => return String::new(),
        },
        Some("release") => match button {
            // (Without SGR, a release doesn't say which button: 3.)
            Some(b) => (if mode.sgr { b } else { 3 }, true, 1),
            None => return String::new(),
        },
        Some("motion") => match button {
            Some(b) if mode.level >= 2 => (32 + b, false, 1),
            None if mode.level >= 3 => (32 + 3, false, 1),
            _ => return String::new(),
        },
        Some("wheel") => {
            let up = m["up"].as_bool().unwrap_or(false);
            let count = m["count"].as_u64().unwrap_or(1).clamp(1, 50) as usize;
            (if up { 64 } else { 65 }, false, count)
        }
        _ => return String::new(),
    };
    let code = code + mods;
    let one = if mode.sgr {
        format!("{CSI}<{code};{};{}{}", col + 1, row + 1, if release { 'm' } else { 'M' })
    } else {
        // (Each value plus 32, as one character: a byte, or with 1005 a UTF-8 character. What
        // doesn't fit isn't said.)
        let max = if mode.utf8 { 2015 } else { 95 };
        if col + 1 > max || row + 1 > max {
            return String::new();
        }
        let ch = |v: u64| char::from_u32(32 + v as u32).unwrap_or(' ');
        format!("{CSI}M{}{}{}", ch(code), ch(col + 1), ch(row + 1))
    };
    one.repeat(times)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys() {
        assert_eq!(key_bytes(&json!({ "key": "a" }), false), "a");
        assert_eq!(key_bytes(&json!({ "key": "c", "ctrlKey": true }), false), "\x03");
        assert_eq!(key_bytes(&json!({ "key": "ArrowUp" }), false), "\x1b[A");
        assert_eq!(key_bytes(&json!({ "key": "ArrowUp" }), true), "\x1bOA");
        assert_eq!(
            key_bytes(&json!({ "key": "ArrowLeft", "ctrlKey": true }), false),
            "\x1b[1;5D"
        );
        assert_eq!(key_bytes(&json!({ "key": "Delete" }), false), "\x1b[3~");
        assert_eq!(key_bytes(&json!({ "key": "x", "altKey": true }), false), "\x1bx");
        assert_eq!(key_bytes(&json!({ "key": "Shift" }), false), "");
        assert_eq!(key_bytes(&json!({ "key": "v", "metaKey": true }), false), "");
        assert_eq!(paste_bytes("a\nb", true), "\x1b[200~a\rb\x1b[201~");
    }

    #[test]
    fn mouse_events_as_asked() {
        let sgr = MouseMode { level: 1, sgr: true, utf8: false };
        let press = serde_json::json!({ "event": "press", "button": 0, "col": 4, "row": 2 });
        assert_eq!(mouse_bytes(&press, sgr), "\x1b[<0;5;3M");
        let release = serde_json::json!({ "event": "release", "button": 2, "col": 0, "row": 0, "ctrlKey": true });
        assert_eq!(mouse_bytes(&release, sgr), "\x1b[<18;1;1m");
        let wheel = serde_json::json!({ "event": "wheel", "up": true, "count": 2, "col": 0, "row": 0 });
        assert_eq!(mouse_bytes(&wheel, sgr), "\x1b[<64;1;1M\x1b[<64;1;1M");
        // Legacy: offset by 32, a release is button 3.
        let x10 = MouseMode { level: 1, sgr: false, utf8: false };
        assert_eq!(mouse_bytes(&press, x10), "\x1b[M %#");
        assert_eq!(mouse_bytes(&release, x10), "\x1b[M3!!");
        // Motion: only as asked.
        let held = serde_json::json!({ "event": "motion", "button": 0, "col": 1, "row": 1 });
        let free = serde_json::json!({ "event": "motion", "col": 1, "row": 1 });
        assert_eq!(mouse_bytes(&held, sgr), "");
        let drag = MouseMode { level: 2, ..sgr };
        assert_eq!(mouse_bytes(&held, drag), "\x1b[<32;2;2M");
        assert_eq!(mouse_bytes(&free, drag), "");
        assert_eq!(mouse_bytes(&free, MouseMode { level: 3, ..sgr }), "\x1b[<35;2;2M");
        // None asked: nothing.
        assert_eq!(mouse_bytes(&press, MouseMode::default()), "");
    }
}
