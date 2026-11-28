//! A plain-text log of a terminal's output, for readers that are not
//! terminals. It removes control sequences from the byte stream, applies
//! carriage returns, backspaces, and line erases to the current line, and keeps
//! the last [`MAX_LINES`] lines. Every line has a stable number from the start
//! of the output, so a reader can continue from a cursor while output arrives.
//!
//! Full-screen programs (the alternate screen) are not in the log, and other
//! cursor movement is ignored, so a program that redraws its interface reads
//! approximately.
//!
//! The log also recognizes one private sequence, the exit report of a
//! wrapped command: `OSC 7771 ; suplex-exit ; <token> ; <code> BEL`. Only a
//! report with the log's own token counts.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// The same bound as the terminal scrollback.
pub const MAX_LINES: usize = 2_000;
/// Characters after this column are dropped.
pub const MAX_LINE_CHARS: usize = 4_000;
const MAX_SEQUENCE_BYTES: usize = 512;
const EXIT_PREFIX: &str = "7771;suplex-exit;";

/// The printf format a wrapper uses to report its command's exit.
pub const EXIT_REPORT_FORMAT: &str = "\\033]7771;suplex-exit;%s;%s\\007";

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    /// ESC followed by an intermediate byte: one more byte ends it.
    EscapeIntermediate,
    Csi,
    Osc,
    OscEscape,
    /// DCS, SOS, PM, or APC: a string that ends at ST or BEL.
    Text,
    TextEscape,
}

/// The kept output: complete lines from `first`, and the unfinished line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainText {
    pub first: u64,
    pub lines: Vec<String>,
    pub partial: String,
}

/// One page of [`PlainText`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The number of the first returned line.
    pub cursor: u64,
    pub lines: Vec<String>,
    /// The number of the line after the last returned one.
    pub next_cursor: u64,
    /// More complete lines follow `next_cursor` now.
    pub has_more: bool,
    /// Lines between the requested cursor and `cursor` that are no longer kept.
    pub dropped_lines: u64,
    /// The unfinished last line, when this page reaches the end.
    pub partial_line: Option<String>,
}

/// The bytes one character takes in a JSON string.
fn json_bytes(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        character if character < ' ' => 6,
        character => character.len_utf8(),
    }
}

impl PlainText {
    fn end(&self) -> u64 {
        self.first + self.lines.len() as u64
    }

    /// Up to `limit` lines and about `max_bytes` serialized bytes from
    /// `cursor`, at least one line when one is there. A cursor before the
    /// kept lines starts at the oldest kept line; one after the end returns
    /// no lines.
    pub fn page(&self, cursor: Option<u64>, limit: usize, max_bytes: usize) -> Page {
        let requested = cursor.unwrap_or(self.first);
        let start = requested.clamp(self.first, self.end());
        let offset = (start - self.first) as usize;
        let mut lines = Vec::new();
        let mut bytes = 0;
        for line in self.lines[offset..].iter().take(limit.max(1)) {
            let size = line.chars().map(json_bytes).sum::<usize>() + 3;
            if !lines.is_empty() && bytes + size > max_bytes {
                break;
            }
            bytes += size;
            lines.push(line.clone());
        }
        let next_cursor = start + lines.len() as u64;
        let has_more = next_cursor < self.end();
        Page {
            cursor: start,
            dropped_lines: start.saturating_sub(requested.min(start)),
            partial_line: (!has_more && !self.partial.is_empty()).then(|| self.partial.clone()),
            lines,
            next_cursor,
            has_more,
        }
    }

    /// The output after the process ended: the unfinished line is the last line.
    pub fn finished(mut self) -> Self {
        if !self.partial.is_empty() {
            self.lines.push(std::mem::take(&mut self.partial));
            if self.lines.len() > MAX_LINES {
                self.lines.remove(0);
                self.first += 1;
            }
        }
        self
    }

    /// The last line with text, for a failure summary.
    pub fn last_line(&self) -> Option<&str> {
        std::iter::once(self.partial.as_str())
            .chain(self.lines.iter().rev().map(String::as_str))
            .map(str::trim)
            .find(|line| !line.is_empty())
    }
}

/// Builds [`PlainText`] from terminal output bytes.
pub struct PlainLog {
    lines: VecDeque<String>,
    first: u64,
    current: Vec<char>,
    column: usize,
    state: State,
    sequence: Vec<u8>,
    utf8: Vec<u8>,
    alternate: bool,
    exit_token: Option<String>,
}

impl PlainLog {
    /// `exit_token` enables the exit report for this log only.
    pub fn new(exit_token: Option<String>) -> Self {
        Self {
            lines: VecDeque::new(),
            first: 0,
            current: Vec::new(),
            column: 0,
            state: State::Ground,
            sequence: Vec::new(),
            utf8: Vec::new(),
            alternate: false,
            exit_token,
        }
    }

    /// Adds output. Returns the exit code of a valid exit report in it.
    pub fn process(&mut self, bytes: &[u8]) -> Option<i32> {
        let mut exit = None;
        for &byte in bytes {
            if let Some(code) = self.byte(byte) {
                exit = Some(code);
            }
        }
        exit
    }

    pub fn snapshot(&self) -> PlainText {
        PlainText {
            first: self.first,
            lines: self.lines.iter().cloned().collect(),
            partial: self.partial(),
        }
    }

    /// A page without copying every kept line.
    pub fn page(&self, cursor: Option<u64>, limit: usize, max_bytes: usize) -> Page {
        let first = self.first;
        let requested = cursor.unwrap_or(first);
        let end = first + self.lines.len() as u64;
        let start = requested.clamp(first, end);
        let offset = (start - first) as usize;
        let window = PlainText {
            first: start,
            lines: self
                .lines
                .iter()
                .skip(offset)
                .take(limit.max(1))
                .cloned()
                .collect(),
            partial: String::new(),
        };
        let mut page = window.page(Some(start), limit, max_bytes);
        page.has_more = page.next_cursor < end;
        page.dropped_lines = start.saturating_sub(requested.min(start));
        let partial = self.partial();
        page.partial_line = (!page.has_more && !partial.is_empty()).then_some(partial);
        page
    }

    fn partial(&self) -> String {
        self.current
            .iter()
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn byte(&mut self, byte: u8) -> Option<i32> {
        match self.state {
            State::Ground => return self.ground(byte),
            State::Escape => {
                self.state = match byte {
                    b'[' => State::Csi,
                    b']' => State::Osc,
                    b'P' | b'X' | b'^' | b'_' => State::Text,
                    0x20..=0x2f => State::EscapeIntermediate,
                    _ => State::Ground,
                };
                self.sequence.clear();
            }
            State::EscapeIntermediate => self.state = State::Ground,
            State::Csi => match byte {
                0x40..=0x7e => {
                    self.state = State::Ground;
                    self.csi(byte);
                }
                0x1b => self.state = State::Escape,
                _ => self.collect(byte),
            },
            State::Osc => match byte {
                0x07 => return self.osc(),
                0x1b => self.state = State::OscEscape,
                _ => self.collect(byte),
            },
            State::OscEscape => {
                if byte == b'\\' {
                    return self.osc();
                }
                self.state = State::Escape;
                return self.byte(byte);
            }
            State::Text => match byte {
                0x07 => self.state = State::Ground,
                0x1b => self.state = State::TextEscape,
                _ => {}
            },
            State::TextEscape => {
                self.state = if byte == b'\\' {
                    State::Ground
                } else {
                    State::Text
                };
            }
        }
        None
    }

    fn collect(&mut self, byte: u8) {
        if self.sequence.len() < MAX_SEQUENCE_BYTES {
            self.sequence.push(byte);
        }
    }

    fn ground(&mut self, byte: u8) -> Option<i32> {
        if byte >= 0x80 {
            self.utf8.push(byte);
            let expected = match self.utf8[0] {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            if self.utf8.len() >= expected {
                let character = std::str::from_utf8(&self.utf8)
                    .ok()
                    .and_then(|text| text.chars().next())
                    .unwrap_or('\u{fffd}');
                self.utf8.clear();
                self.put(character);
            }
            return None;
        }
        if !self.utf8.is_empty() {
            self.utf8.clear();
            self.put('\u{fffd}');
        }
        match byte {
            0x1b => self.state = State::Escape,
            b'\n' => self.newline(),
            b'\r' => self.column = 0,
            0x08 => self.column = self.column.saturating_sub(1),
            b'\t' => {
                let stop = (self.column / 8 + 1) * 8;
                while self.column < stop {
                    self.put(' ');
                }
            }
            0x20..=0x7e => self.put(char::from(byte)),
            _ => {}
        }
        None
    }

    fn put(&mut self, character: char) {
        if self.alternate || self.column >= MAX_LINE_CHARS {
            return;
        }
        if self.column < self.current.len() {
            self.current[self.column] = character;
        } else {
            self.current.resize(self.column, ' ');
            self.current.push(character);
        }
        self.column += 1;
    }

    fn newline(&mut self) {
        if self.alternate {
            return;
        }
        self.lines.push_back(self.partial());
        self.current.clear();
        self.column = 0;
        if self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.first += 1;
        }
    }

    fn csi(&mut self, last: u8) {
        let parameters = String::from_utf8_lossy(&self.sequence).into_owned();
        let private = parameters.starts_with('?');
        let numbers = parameters
            .trim_start_matches(['?', '>', '<', '='])
            .split(';')
            .map(|value| value.parse::<usize>().ok())
            .collect::<Vec<_>>();
        let first = numbers.first().copied().flatten();
        let count = first.unwrap_or(1).max(1);
        match last {
            b'h' | b'l' if private => {
                if numbers
                    .iter()
                    .any(|number| matches!(number, Some(47 | 1047 | 1049)))
                {
                    self.alternate = last == b'h';
                }
            }
            _ if self.alternate || private => {}
            b'K' => match first.unwrap_or(0) {
                0 => self.current.truncate(self.column),
                1 => {
                    let end = (self.column + 1).min(self.current.len());
                    self.current[..end].fill(' ');
                }
                _ => self.current.clear(),
            },
            b'C' => self.column = (self.column + count).min(MAX_LINE_CHARS),
            b'D' => self.column = self.column.saturating_sub(count),
            b'G' => self.column = (count - 1).min(MAX_LINE_CHARS),
            _ => {}
        }
    }

    fn osc(&mut self) -> Option<i32> {
        self.state = State::Ground;
        let text = String::from_utf8_lossy(&self.sequence).into_owned();
        let token = self.exit_token.as_deref()?;
        let (reported, code) = text.strip_prefix(EXIT_PREFIX)?.split_once(';')?;
        (reported == token)
            .then(|| code.trim().parse().ok())
            .flatten()
    }
}

/// Plain text from a saved terminal replay, for a run saved before the log.
pub fn from_replay(cols: u16, rows: u16, output: &[u8]) -> PlainText {
    let mut parser = vt100::Parser::new(rows.max(1), cols.max(1), MAX_LINES);
    parser.process(output);
    let screen = parser.screen_mut();
    let (rows, cols) = screen.size();
    let mut lines = Vec::new();
    screen.set_scrollback(usize::MAX);
    let history = screen.scrollback();
    let mut line = 0;
    while line < history {
        screen.set_scrollback(history - line);
        let count = (history - line).min(rows.into());
        lines.extend(screen.rows(0, cols).take(count));
        line += count;
    }
    screen.set_scrollback(0);
    lines.extend(screen.rows(0, cols));
    let mut lines = lines
        .into_iter()
        .map(|line| line.trim_end().to_owned())
        .collect::<Vec<_>>();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    PlainText {
        first: 0,
        lines,
        partial: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(bytes: &[u8]) -> PlainText {
        let mut log = PlainLog::new(None);
        log.process(bytes);
        log.snapshot()
    }

    #[test]
    fn control_sequences_are_removed_and_the_line_is_edited() {
        let text = log(
            b"\x1b[1;32mgreen\x1b[m plain\r\n50%\r100%\r\nab\x08c\r\n\x1b]0;title\x07x\ty\r\n\
            keep\x1b[Kgone\r\n\x1b(Bok\x1bPdcs\x1b\\\r\nwide \xe2\x9c\x93\r\n\x1b[?1049hfull screen\x1b[?1049lafter",
        );
        assert_eq!(
            text.lines,
            [
                "green plain",
                "100%",
                "ac",
                "x       y",
                "keepgone",
                "ok",
                "wide ✓"
            ]
        );
        assert_eq!(text.partial, "after");
    }

    #[test]
    fn an_erase_after_a_carriage_return_clears_the_old_text() {
        assert_eq!(log(b"loading...\r\x1b[Kdone\n").lines, ["done"]);
    }

    #[test]
    fn only_the_own_token_reports_an_exit_even_across_reads() {
        let mut log = PlainLog::new(Some("secret".into()));
        assert_eq!(log.process(b"\x1b]7771;suplex-exit;other;0\x07"), None);
        assert_eq!(log.process(b"out\r\n\x1b]7771;suplex-ex"), None);
        assert_eq!(log.process(b"it;secret;3\x07$ "), Some(3));
        let text = log.snapshot();
        assert_eq!(
            (text.lines.as_slice(), text.partial.as_str()),
            (&["out".to_owned()][..], "$")
        );
        assert_eq!(
            PlainLog::new(None).process(b"\x1b]7771;suplex-exit;;0\x07"),
            None
        );
    }

    #[test]
    fn lines_stay_bounded_and_keep_their_numbers() {
        let mut log = PlainLog::new(None);
        for line in 0..MAX_LINES + 5 {
            log.process(format!("{line}\n").as_bytes());
        }
        let text = log.snapshot();
        assert_eq!((text.first, text.lines.len()), (5, MAX_LINES));
        assert_eq!(text.lines[0], "5");
        let page = log.page(Some(2), 2, 60_000);
        assert_eq!(
            (
                page.cursor,
                page.dropped_lines,
                page.lines,
                page.next_cursor
            ),
            (5, 3, vec!["5".to_owned(), "6".to_owned()], 7)
        );
        assert!(page.has_more);
        let long = "x".repeat(MAX_LINE_CHARS + 10);
        assert_eq!(
            super::tests::log(long.as_bytes()).partial.len(),
            MAX_LINE_CHARS
        );
    }

    #[test]
    fn pages_cover_every_line_once_within_the_byte_bound() {
        let lines = (0..300)
            .map(|line| format!("{line:0>100}"))
            .collect::<Vec<_>>();
        let text = PlainText {
            first: 0,
            lines: lines.clone(),
            partial: "tail".into(),
        };
        let (mut cursor, mut read) = (None, Vec::new());
        loop {
            let page = text.page(cursor, 1_000, 10_000);
            assert!(page.lines.len() <= 100, "{}", page.lines.len());
            read.extend(page.lines);
            cursor = Some(page.next_cursor);
            if !page.has_more {
                assert_eq!(page.partial_line.as_deref(), Some("tail"));
                break;
            }
            assert_eq!(page.partial_line, None);
        }
        assert_eq!(read, lines);
        assert_eq!(text.page(Some(900), 10, 10_000).lines.len(), 0);
    }

    #[test]
    fn a_saved_replay_reads_as_plain_lines() {
        let text = from_replay(
            20,
            5,
            b"\x1b[31mone\x1b[m\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\n",
        );
        assert_eq!(text.lines, ["one", "two", "three", "four", "five", "six"]);
    }
}
