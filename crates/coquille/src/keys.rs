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
}
