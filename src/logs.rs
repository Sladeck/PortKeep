//! In-memory log store per service: a capped ring of lines with ANSI codes stripped.

use regex::{Regex, RegexBuilder};
use std::collections::{BTreeMap, VecDeque};
use std::sync::LazyLock;

const MAX_LINES: usize = 5000;
const MAX_LINE_LEN: usize = 4000;
/// How far back from its end the output of a program is searched for what ended it.
const CAUSE_WITHIN: usize = 40;
const MAX_CAUSE_LEN: usize = 200;

#[derive(Debug, Default)]
pub struct LogBuf {
    lines: VecDeque<(u64, String)>,
    next: u64,
    /// What each output stream has written after its last line end (a prompt, say), and the
    /// number that the next line had when it did.
    open: BTreeMap<Stream, (u64, String)>,
}

/// One output of one process: its pid, and which of its outputs.
pub type Stream = (u32, usize);

impl LogBuf {
    /// Sequence number the next pushed line will get.
    pub fn next_seq(&self) -> u64 {
        self.next
    }

    pub fn push(&mut self, raw: &str) {
        let line = clean_line(raw);
        if self.lines.len() == MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back((self.next, line));
        self.next += 1;
    }

    /// Set the line that `stream` has yet to end: it stands last until then. Empty: none.
    pub fn set_open(&mut self, stream: Stream, raw: &str) {
        let line = clean_line(raw);
        if line.trim().is_empty() {
            self.open.remove(&stream);
        } else {
            self.open.insert(stream, (self.next, line));
        }
    }

    /// A new run begins with the number this returns. What an earlier one has yet to end no
    /// longer stands last: it comes in when it ends.
    pub fn begin_run(&mut self) -> u64 {
        self.open.clear();
        self.next
    }

    /// All lines, the last one first, with their numbers.
    fn newest_first(&self) -> impl Iterator<Item = &(u64, String)> {
        self.open.values().rev().chain(self.lines.iter().rev())
    }

    /// Last `n` lines, optionally only those matching `grep`.
    pub fn tail(&self, n: usize, grep: Option<&Regex>) -> Vec<String> {
        let mut out: Vec<String> = self
            .newest_first()
            .filter(|(_, l)| grep.is_none_or(|re| re.is_match(l)))
            .take(n)
            .map(|(_, l)| l.clone())
            .collect();
        out.reverse();
        out
    }

    pub fn any_since(&self, seq: u64, re: &Regex) -> bool {
        let open = self.open.values().filter(|(s, _)| *s >= seq);
        open.chain(self.lines.iter().rev().take_while(|(s, _)| *s >= seq)).any(|(_, l)| re.is_match(l))
    }

    /// Why a program ended, in its own words: the error that its last output since `seq` names.
    pub fn cause(&self, seq: u64) -> Option<String> {
        let mut last: Vec<&str> =
            self.newest_first().take(CAUSE_WITHIN).filter(|(s, _)| *s >= seq).map(|(_, l)| l.as_str()).collect();
        last.reverse();
        // Python and Rust say it on a line of its own, after one that announces it.
        let after = |found: fn(&str) -> bool| last.iter().rposition(|l| found(l)).map(|i| &last[i + 1..]);
        let raised = after(|l| l.contains("Traceback (most recent call last):"))
            .and_then(|l| l.iter().find(|l| l.starts_with(|c: char| !c.is_whitespace())));
        let panicked = after(|l| l.contains("panicked at ") && l.ends_with(':')).and_then(|l| l.first());
        let text = match raised.or(panicked) {
            Some(l) => l.trim().to_string(),
            None => last.iter().rev().find_map(|l| named_error(l))?,
        };
        let short: String = text.chars().take(MAX_CAUSE_LEN).collect();
        Some(if short.len() < text.len() { format!("{short}…") } else { text }).filter(|t| !t.is_empty())
    }
}

/// `Error: x` says "x", but `KeyError: x` says all of it. A shell's `sh: x: command not found`
/// says "x: command not found".
fn named_error(line: &str) -> Option<String> {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)^\W* (?:Uncaught\ |Unhandled\ )?
              (?: (?i:(?:fatal\ )?error|fatal|panic)(?:\[\w+\])? | (?<kind>[\w.]*(?:Error|Exception)) )
              (?:\ \[\w+\])? :\ +(?<text>\S.*)$",
        )
        .unwrap()
    });
    static SHELL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:/\S*/)?\w*sh:(?:\d+:)? (?:(?:line )?\d+: )?(.*(?:not found|No such file or directory|Permission denied).*)$").unwrap()
    });
    if let Some(c) = ERROR.captures(line) {
        let text = c["text"].trim_end();
        return Some(c.name("kind").map_or(text.to_string(), |k| format!("{}: {text}", k.as_str())));
    }
    SHELL.captures(line).map(|c| c[1].to_string())
}

/// Case-insensitive regex; falls back to a literal match when `pattern` is not valid regex.
pub fn grep_regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|_| RegexBuilder::new(&regex::escape(pattern)).case_insensitive(true).build().unwrap())
}

/// A line as it is kept: without escape sequences, and not too long.
fn clean_line(raw: &str) -> String {
    let mut line = strip_ansi(raw.trim_end_matches(['\r', '\n']));
    if line.len() > MAX_LINE_LEN {
        let mut cut = MAX_LINE_LEN;
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push_str(" …");
    }
    line
}

/// Remove ANSI escape sequences (colors, cursor moves) and other control characters except tab.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters then one final byte in 0x40..=0x7e
                    for c2 in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c2) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: ends with BEL or ESC \
                    while let Some(c2) = chars.next() {
                        if c2 == '\x07' {
                            break;
                        }
                        if c2 == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Others: any of 0x20..=0x2f, then one final character. `ESC ( B` picks a
                // character set, for one.
                Some(_) => {
                    while chars.next_if(|c2| ('\x20'..='\x2f').contains(c2)).is_some() {}
                    chars.next_if(|c2| ('\x30'..='\x7e').contains(c2));
                }
                None => {}
            }
        } else if c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Keep the last `n` lines of `text` that match `grep`.
pub fn tail_text(text: &str, n: usize, grep: Option<&Regex>) -> Vec<String> {
    let mut out: Vec<String> = text
        .lines()
        .rev()
        .map(strip_ansi)
        .filter(|l| grep.is_none_or(|re| re.is_match(l)))
        .take(n)
        .collect();
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_that_has_not_ended_stands_last() {
        let (mut b, out, err) = (LogBuf::default(), (1, 0), (1, 1));
        b.push("one");
        b.set_open(out, "\x1b[1mName?\x1b[0m ");
        b.set_open(err, "10%");
        b.set_open(err, "20%");
        assert_eq!(b.tail(9, None), ["one", "Name? ", "20%"]);
        assert_eq!(b.tail(1, Some(&grep_regex("name"))), ["Name? "]);
        assert!(b.any_since(1, &grep_regex("name")) && !b.any_since(2, &grep_regex("name")));
        // Another output goes on while it stands.
        b.push("two");
        assert_eq!(b.tail(2, None), ["Name? ", "20%"]);
        b.push("Name? x");
        b.set_open(out, "");
        b.set_open(err, " ");
        assert_eq!(b.tail(9, None), ["one", "two", "Name? x"]);
        b.set_open(err, "Error: no disk");
        assert_eq!(b.cause(0).as_deref(), Some("no disk"));
        let run = b.begin_run();
        assert_eq!((b.tail(1, None), b.cause(run)), (vec!["Name? x".to_string()], None), "that was the run before");
    }

    #[test]
    fn strips_colors_and_osc() {
        assert_eq!(strip_ansi("\x1b[32mready\x1b[0m in 300ms"), "ready in 300ms");
        assert_eq!(strip_ansi("\x1b]8;;http://x\x07link\x1b]8;;\x07"), "link");
        assert_eq!(strip_ansi("a\rb\tc"), "ab\tc");
        // What `tput sgr0` prints, and a two-character sequence.
        assert_eq!(strip_ansi("\x1b[1mready\x1b(B\x1b[m now\x1b7!"), "ready now!");
        // One cut short does not take the start of the next.
        assert_eq!(strip_ansi("\x1b(\x1b[31mred\x1b\x1b[0m\x1b("), "red");
    }

    #[test]
    fn tail_and_grep() {
        let mut b = LogBuf::default();
        for i in 0..10 {
            b.push(&format!("line {i}{}", if i % 3 == 0 { " ERROR" } else { "" }));
        }
        assert_eq!(b.tail(2, None), ["line 8", "line 9 ERROR"]);
        let re = grep_regex("error");
        assert_eq!(b.tail(2, Some(&re)), ["line 6 ERROR", "line 9 ERROR"]);
        assert!(b.any_since(9, &re));
        assert!(!b.any_since(10, &re));
    }

    #[test]
    fn the_cause_of_a_failure_is_what_the_program_said_last() {
        let cause = |text: &str| {
            let mut b = LogBuf::default();
            b.push("Error: from the run before");
            text.lines().for_each(|l| b.push(l));
            b.cause(1)
        };
        let is = |text: &str, want: &str| assert_eq!(cause(text).as_deref(), Some(want), "{text}");
        is("redis ready\nError: DATABASE_URL is not set\n    at main (worker.js:31:3)\n\nNode.js v22", "DATABASE_URL is not set");
        is("Uncaught Error: no\n", "no");
        is("app.js:3\n  x()\nTypeError: x is not a function\n    at a", "TypeError: x is not a function");
        is("Error [ERR_MODULE_NOT_FOUND]: Cannot find package 'x'", "Cannot find package 'x'");
        is("Traceback (most recent call last):\n  File \"a.py\", line 1\n    f()\nKeyError: 'PORT'\nERROR:    Exiting.", "KeyError: 'PORT'");
        is("thread 'main' panicked at src/main.rs:3:5:\nno port\nnote: run with RUST_BACKTRACE", "no port");
        is("error[E0425]: cannot find value `x`\nerror: could not compile `a`", "could not compile `a`");
        is("ERROR:    [Errno 48] address already in use", "[Errno 48] address already in use");
        is("panic: no config", "no config");
        is("sh: vite: command not found\nnpm error code 127", "vite: command not found");
        is("sh: line 1: vite: command not found", "vite: command not found");
        is("sh: 1: vite: not found", "vite: not found");
        is("zsh:1: command not found: vite", "command not found: vite");
        is(&format!("error: {}", "é".repeat(300)), &format!("{}…", "é".repeat(200)));
        for none in ["", "listening on :3000\n0 errors", "GET /error 200", "errors: 0", "throw new Error(\"x\")", "Error:", "Traceback (most recent call last):"] {
            assert_eq!(cause(none), None, "{none}");
        }
        assert_eq!(cause(&format!("Error: long ago\n{}", "GET / 200\n".repeat(40))), None);
    }

    #[test]
    fn invalid_regex_falls_back_to_literal() {
        let re = grep_regex("foo(");
        assert!(re.is_match("a FOO( b"));
    }

    #[test]
    fn caps_line_count() {
        let mut b = LogBuf::default();
        for i in 0..(MAX_LINES + 10) {
            b.push(&i.to_string());
        }
        assert_eq!(b.tail(usize::MAX, None).len(), MAX_LINES);
        assert_eq!(b.tail(1, None), [(MAX_LINES + 9).to_string()]);
    }
}
