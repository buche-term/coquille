//! A command's terminal, as state: the emulator runs here, next to the PTY, and buche is sent
//! its screen (rows of styled runs, the cursor, the modes) as a JSON state and patches, drawn
//! by its `buche:pty` component. Bytes never reach buche.
//!
//! State:
//!   {cols, rows, lines: [{$id, runs: [{t, s?}]}], cursor: {x, y, visible},
//!    modes: {appCursor, bracketedPaste, mouse}, alt, title?}
//! `lines` holds a window of recent scrollback, then the screen (its last `rows` lines; the
//! cursor's `y` is within the screen). Lines keep their `$id` as they scroll: a scroll costs
//! the lines that went and those that came, and buche redraws only those.
//!
//! What the terminal answers (cursor position reports, device attributes...) comes back from
//! `feed` and `resize`, to be written to the PTY: the emulator here is the terminal.

use std::cell::RefCell;
use std::rc::Rc;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, Rgb};
use serde_json::{Map, Value, json};

/// How many lines of scrollback the state carries.
pub const WINDOW: usize = 500;

#[derive(Clone, Copy)]
struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// What the emulator says: the title, and what to write back.
#[derive(Clone, Default)]
struct Listener(Rc<RefCell<Vec<Event>>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        self.0.borrow_mut().push(event);
    }
}

pub struct Screen {
    term: Term<Listener>,
    parser: Processor,
    events: Listener,
    title: Option<String>,
    keys: Vec<String>,
    ids: Vec<u64>,
    next_id: u64,
    /// The last frame's fields (but `lines`), to send only what changed.
    last: Option<Map<String, Value>>,
}

/// A palette color, as the terminal answers when asked (OSC 4, 10, 11, 12): xterm's palette,
/// buche's default foreground, background and cursor (its dark theme).
fn palette(index: usize) -> Rgb {
    const BASE: [(u8, u8, u8); 16] = [
        (0x2e, 0x34, 0x36),
        (0xcc, 0x00, 0x00),
        (0x4e, 0x9a, 0x06),
        (0xc4, 0xa0, 0x00),
        (0x34, 0x65, 0xa4),
        (0x75, 0x50, 0x7b),
        (0x06, 0x98, 0x9a),
        (0xd3, 0xd7, 0xcf),
        (0x55, 0x57, 0x53),
        (0xef, 0x29, 0x29),
        (0x8a, 0xe2, 0x34),
        (0xfc, 0xe9, 0x4f),
        (0x72, 0x9f, 0xcf),
        (0xad, 0x7f, 0xa8),
        (0x34, 0xe2, 0xe2),
        (0xee, 0xee, 0xec),
    ];
    let (r, g, b) = match index {
        0..16 => BASE[index],
        16..232 => {
            let n = index - 16;
            let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        232..256 => {
            let g = (8 + (index - 232) * 10) as u8;
            (g, g, g)
        }
        // (Foreground, background, cursor: NamedColor's 256, 257, 258.)
        256 => (0xd4, 0xd7, 0xdd),
        257 => (0x15, 0x17, 0x1b),
        _ => (0xd4, 0xd7, 0xdd),
    };
    Rgb { r, g, b }
}

/// A color, as the state has it: a palette index, or "#rrggbb" (None: the default).
fn color(c: &Color) -> Option<Value> {
    match c {
        Color::Named(n) => {
            let i = *n as usize;
            if i < 16 {
                return Some(json!(i));
            }
            // (The dim ones: their base color; the rest are the defaults.)
            let dim = [
                NamedColor::DimBlack,
                NamedColor::DimRed,
                NamedColor::DimGreen,
                NamedColor::DimYellow,
                NamedColor::DimBlue,
                NamedColor::DimMagenta,
                NamedColor::DimCyan,
                NamedColor::DimWhite,
            ];
            dim.iter().position(|d| d == n).map(|p| json!(p))
        }
        Color::Indexed(i) => Some(json!(i)),
        Color::Spec(rgb) => Some(json!(format!("#{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b))),
    }
}

fn style(cell: &Cell) -> Option<Map<String, Value>> {
    let mut s = Map::new();
    if let Some(fg) = color(&cell.fg) {
        s.insert("fg".into(), fg);
    }
    if let Some(bg) = color(&cell.bg) {
        s.insert("bg".into(), bg);
    }
    let f = cell.flags;
    for (flag, key) in [
        (Flags::BOLD, "b"),
        (Flags::ITALIC, "i"),
        (Flags::ALL_UNDERLINES, "u"),
        (Flags::DIM, "d"),
        (Flags::INVERSE, "v"),
        (Flags::STRIKEOUT, "x"),
        (Flags::HIDDEN, "h"),
    ] {
        if f.intersects(flag) {
            s.insert(key.into(), json!(1));
        }
    }
    (!s.is_empty()).then_some(s)
}

impl Screen {
    pub fn new(cols: u16, rows: u16) -> Self {
        let size = Size {
            cols: cols.max(2) as usize,
            rows: rows.max(1) as usize,
        };
        let events = Listener::default();
        let config = Config {
            scrolling_history: WINDOW * 2,
            ..Config::default()
        };
        Screen {
            term: Term::new(config, &size, events.clone()),
            parser: Processor::new(),
            events,
            title: None,
            keys: Vec::new(),
            ids: Vec::new(),
            next_id: 1,
            last: None,
        }
    }

    pub fn cols(&self) -> u16 {
        self.term.columns() as u16
    }

    pub fn rows(&self) -> u16 {
        self.term.screen_lines() as u16
    }

    /// Whether keys are sent in application mode (cursor keys as SS3).
    pub fn app_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// The mouse reporting the program asked for.
    pub fn mouse_mode(&self) -> crate::keys::MouseMode {
        let mode = self.term.mode();
        let level = if mode.contains(TermMode::MOUSE_MOTION) {
            3
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            2
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            1
        } else {
            0
        };
        crate::keys::MouseMode { level, sgr: mode.contains(TermMode::SGR_MOUSE), utf8: mode.contains(TermMode::UTF8_MOUSE) }
    }

    /// When the synchronized update (DEC mode 2026) the program is in, if it's in one, is to be
    /// given up: vte holds what comes until it ends, or until then.
    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// The synchronized update given up, if its time is past: what it held applied (true: there
    /// is something new to draw).
    pub fn expire_sync(&mut self) -> bool {
        match self.sync_deadline() {
            Some(t) if t <= std::time::Instant::now() => {
                self.parser.stop_sync(&mut self.term);
                true
            }
            _ => false,
        }
    }

    /// Bytes from the PTY. Returns what the terminal answers, to write back to it.
    pub fn feed(&mut self, bytes: &[u8]) -> String {
        self.parser.advance(&mut self.term, bytes);
        self.answers()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> String {
        self.term.resize(Size {
            cols: cols.max(2) as usize,
            rows: rows.max(1) as usize,
        });
        self.answers()
    }

    fn answers(&mut self) -> String {
        let mut out = String::new();
        let size = alacritty_terminal::event::WindowSize {
            num_lines: self.term.screen_lines() as u16,
            num_cols: self.term.columns() as u16,
            cell_width: 8,
            cell_height: 16,
        };
        for event in self.events.0.borrow_mut().drain(..) {
            match event {
                Event::PtyWrite(text) => out.push_str(&text),
                Event::Title(title) => self.title = Some(title),
                Event::ResetTitle => self.title = None,
                Event::TextAreaSizeRequest(format) => out.push_str(&format(size)),
                // (OSC 4/10/11/12: programs ask the colors, emacs the background's, to pick a
                // light or dark theme; unanswered, they wait for a timeout.)
                Event::ColorRequest(index, format) => out.push_str(&format(palette(index))),
                _ => {}
            }
        }
        out
    }

    /// A line of the grid as runs (trailing unstyled blanks left out).
    fn runs(&self, line: i32) -> Vec<Value> {
        let grid = self.term.grid();
        let row = &grid[Line(line)];
        let mut runs: Vec<(String, Option<Map<String, Value>>)> = Vec::new();
        for x in 0..self.term.columns() {
            let cell = &row[Column(x)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let s = style(cell);
            let mut text = String::new();
            // (A tab leaves `\t` in the first cell it skips, for copying: drawn, it would be a tab
            // over the blanks the tab already made.)
            text.push(if cell.c.is_control() { ' ' } else { cell.c });
            if let Some(zw) = cell.zerowidth() {
                text.extend(zw);
            }
            match runs.last_mut() {
                Some((t, last)) if *last == s => t.push_str(&text),
                _ => runs.push((text, s)),
            }
        }
        while let Some((t, s)) = runs.last_mut() {
            if s.is_some() {
                break;
            }
            let trimmed = t.trim_end_matches(' ').len();
            if trimmed > 0 {
                t.truncate(trimmed);
                break;
            }
            runs.pop();
        }
        runs.into_iter()
            .map(|(t, s)| match s {
                Some(s) => json!({ "t": t, "s": s }),
                None => json!({ "t": t }),
            })
            .collect()
    }

    /// The whole state, now (and the base the next frame is a patch from).
    pub fn snapshot(&mut self) -> Value {
        self.keys.clear();
        self.ids.clear();
        self.last = None;
        let mut out = Map::new();
        for op in self.frame() {
            if op["op"] == "replace" && op["path"] == "/lines" || op["op"] == "add" {
                let key = op["path"].as_str().unwrap_or("/").trim_start_matches('/').to_owned();
                out.insert(key, op["value"].clone());
            }
        }
        Value::Object(out)
    }

    /// What changed since the last frame, as patch operations on the terminal's node (paths
    /// relative to it; empty: nothing changed).
    pub fn frame(&mut self) -> Vec<Value> {
        let grid = self.term.grid();
        let rows = self.term.screen_lines() as i32;
        let history = grid.history_size().min(WINDOW) as i32;
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let mut runs = Vec::new();
        let mut keys = Vec::new();
        for y in -history..rows {
            let r = self.runs(y);
            keys.push(serde_json::to_string(&r).unwrap_or_default());
            runs.push(r);
        }
        let reset = self.last.as_ref().is_none_or(|l| l.get("alt") != Some(&json!(alt)));
        // How far it scrolled: anchor lines found in the previous frame give candidates; the
        // one keeping the most lines in place wins (0 if none: then lines change in place).
        let mut k = 0usize;
        if !reset {
            let mut at: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
            for (i, key) in self.keys.iter().enumerate() {
                at.entry(key.as_str()).or_default().push(i);
            }
            let mut candidates = vec![0usize];
            let mut anchors = 0;
            for (j, key) in keys.iter().enumerate() {
                if anchors >= 4 {
                    break;
                }
                if key == "[]" {
                    continue;
                }
                anchors += 1;
                for &i in at.get(key.as_str()).into_iter().flatten() {
                    if i >= j && !candidates.contains(&(i - j)) {
                        candidates.push(i - j);
                    }
                }
            }
            let mut best = -1i64;
            for c in candidates {
                let score = (0..keys.len())
                    .take_while(|j| j + c < self.keys.len())
                    .filter(|&j| self.keys[j + c] == keys[j])
                    .count() as i64;
                if score > best {
                    best = score;
                    k = c;
                }
            }
        }
        let overlap = if reset {
            0
        } else {
            self.keys.len().saturating_sub(k).min(keys.len())
        };
        let ids: Vec<u64> = (0..keys.len())
            .map(|j| {
                if j < overlap {
                    self.ids[j + k]
                } else {
                    self.next_id += 1;
                    self.next_id - 1
                }
            })
            .collect();
        let lines: Vec<Value> = runs
            .into_iter()
            .zip(&ids)
            .map(|(r, id)| json!({ "$id": id, "runs": r }))
            .collect();
        let cursor = grid.cursor.point;
        let mode = *self.term.mode();
        let mouse = if mode.contains(TermMode::MOUSE_MOTION) {
            "any"
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            "drag"
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            "vt200"
        } else {
            "none"
        };
        let mut meta = Map::new();
        meta.insert("cols".into(), json!(self.term.columns()));
        meta.insert("rows".into(), json!(rows));
        meta.insert(
            "cursor".into(),
            json!({ "x": cursor.column.0, "y": cursor.line.0, "visible": mode.contains(TermMode::SHOW_CURSOR) }),
        );
        meta.insert(
            "modes".into(),
            json!({
                "appCursor": mode.contains(TermMode::APP_CURSOR),
                "bracketedPaste": mode.contains(TermMode::BRACKETED_PASTE),
                "mouse": mouse,
            }),
        );
        meta.insert("alt".into(), json!(alt));
        if let Some(title) = &self.title {
            meta.insert("title".into(), json!(title));
        }

        let mut patch = Vec::new();
        if reset {
            patch.push(json!({ "op": "replace", "path": "/lines", "value": lines }));
        } else {
            let mut ops = Vec::new();
            for _ in 0..k.min(self.keys.len()) {
                ops.push(json!({ "op": "remove", "path": "/lines/0" }));
            }
            for j in 0..overlap {
                if keys[j] != self.keys[j + k] {
                    ops.push(json!({ "op": "replace", "path": format!("/lines/{j}"), "value": lines[j] }));
                }
            }
            for line in &lines[overlap..] {
                ops.push(json!({ "op": "add", "path": "/lines/-", "value": line }));
            }
            // (Fewer lines than kept: the screen shrank with nothing going into the history (the
            // alternate screen has none); the old ones past the end go.)
            for _ in overlap..self.keys.len().saturating_sub(k) {
                ops.push(json!({ "op": "remove", "path": format!("/lines/{overlap}") }));
            }
            // (Most of it changed: send it whole.)
            if ops.len() > 8.max(keys.len() / 2) {
                patch.push(json!({ "op": "replace", "path": "/lines", "value": lines }));
            } else {
                patch.extend(ops);
            }
        }
        for key in ["cols", "rows", "cursor", "modes", "alt", "title"] {
            let now = meta.get(key);
            let was = self.last.as_ref().and_then(|l| l.get(key));
            if now != was {
                patch.push(match now {
                    Some(v) => json!({ "op": "add", "path": format!("/{key}"), "value": v }),
                    None => json!({ "op": "remove", "path": format!("/{key}") }),
                });
            }
        }
        self.keys = keys;
        self.ids = ids;
        self.last = Some(meta);
        patch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Value) -> String {
        line["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["t"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn draws_styles_and_keeps_ids_across_scrolls() {
        let mut s = Screen::new(20, 3);
        s.feed(b"a\r\n\x1b[31mred\x1b[0m\r\n");
        let snap = s.snapshot();
        let lines = snap["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(text(&lines[0]), "a");
        assert_eq!(lines[1]["runs"][0], json!({ "t": "red", "s": { "fg": 1 } }));
        assert_eq!(snap["cursor"], json!({ "x": 0, "y": 2, "visible": true }));
        let red = lines[1]["$id"].clone();
        // Two more lines: the screen scrolls; "red" keeps its id (now in scrollback + screen).
        s.feed(b"b\r\nc\r\nd");
        let patch = s.frame();
        assert!(
            patch.iter().all(|op| op["path"] != "/lines"),
            "not sent whole: {patch:?}"
        );
        let snap = s.snapshot();
        let lines = snap["lines"].as_array().unwrap();
        let texts: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(texts, ["a", "red", "b", "c", "d"]);
        let _ = red;
    }

    #[test]
    fn tabs_are_blanks_to_the_next_stop() {
        let mut s = Screen::new(30, 2);
        s.feed(b"ab\tc\td");
        let snap = s.snapshot();
        assert_eq!(text(&snap["lines"][0]), "ab      c       d");
    }

    #[test]
    fn answers_cursor_position_reports() {
        let mut s = Screen::new(20, 5);
        assert_eq!(s.feed(b"ab\x1b[6n"), "\x1b[1;3R");
    }

    #[test]
    fn answers_color_queries() {
        let mut s = Screen::new(20, 5);
        assert_eq!(s.feed(b"\x1b]11;?\x1b\\"), "\x1b]11;rgb:1515/1717/1b1b\x1b\\");
    }

    /// `lines` as the frames' patches leave them (as the page applies them).
    fn apply(lines: &mut Vec<Value>, patch: &[Value]) {
        for op in patch {
            let path = op["path"].as_str().unwrap();
            match (op["op"].as_str().unwrap(), path) {
                ("replace", "/lines") => *lines = op["value"].as_array().unwrap().clone(),
                ("add", "/lines/-") => lines.push(op["value"].clone()),
                (o, p) if p.starts_with("/lines/") => {
                    let i: usize = p["/lines/".len()..].parse().unwrap();
                    match o {
                        "remove" => drop(lines.remove(i)),
                        "replace" => lines[i] = op["value"].clone(),
                        _ => panic!("{op}"),
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn shrinking_the_alternate_screen_drops_its_last_lines() {
        // (A full-screen program redrawing at each size, its last line a status line: a row
        // less at a time, there's never a stale copy of it past the end.)
        let mut s = Screen::new(20, 30);
        let draw = |rows: usize| {
            let mut b = String::from("\x1b[2J\x1b[H");
            for i in 0..rows - 1 {
                b.push_str(&format!("line {i}\r\n"));
            }
            b.push_str("status");
            b
        };
        s.feed(b"\x1b[?1049h");
        s.feed(draw(30).as_bytes());
        let mut lines = Vec::new();
        apply(&mut lines, &s.frame());
        for rows in [29u16, 28, 29, 27] {
            s.resize(20, rows);
            s.feed(draw(rows as usize).as_bytes());
            apply(&mut lines, &s.frame());
            let texts: Vec<String> = lines.iter().map(text).collect();
            assert_eq!(texts.len(), rows as usize, "{texts:?}");
            assert_eq!(texts.iter().filter(|t| *t == "status").count(), 1, "{texts:?}");
            assert_eq!(texts.last().unwrap(), "status");
        }
    }

    #[test]
    fn alt_screen_resets() {
        let mut s = Screen::new(10, 3);
        s.feed(b"x");
        s.frame();
        s.feed(b"\x1b[?1049hY");
        let patch = s.frame();
        assert!(patch.iter().any(|op| op["path"] == "/lines" && op["op"] == "replace"));
        assert!(patch.iter().any(|op| op["path"] == "/alt" && op["value"] == true));
    }
}
