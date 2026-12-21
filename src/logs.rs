//! In-memory log store per service: a capped ring of lines with ANSI codes stripped.

use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;

const MAX_LINES: usize = 5000;
const MAX_LINE_LEN: usize = 4000;

#[derive(Debug, Default)]
pub struct LogBuf {
    lines: VecDeque<(u64, String)>,
    next: u64,
}

impl LogBuf {
    /// Sequence number the next pushed line will get.
    pub fn next_seq(&self) -> u64 {
        self.next
    }

    pub fn push(&mut self, raw: &str) {
        let mut line = strip_ansi(raw.trim_end_matches(['\r', '\n']));
        if line.len() > MAX_LINE_LEN {
            let mut cut = MAX_LINE_LEN;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            line.truncate(cut);
            line.push_str(" …");
        }
        if self.lines.len() == MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back((self.next, line));
        self.next += 1;
    }

    /// Last `n` lines, optionally only those matching `grep`.
    pub fn tail(&self, n: usize, grep: Option<&Regex>) -> Vec<String> {
        let mut out: Vec<String> = self
            .lines
            .iter()
            .rev()
            .filter(|(_, l)| grep.is_none_or(|re| re.is_match(l)))
            .take(n)
            .map(|(_, l)| l.clone())
            .collect();
        out.reverse();
        out
    }

    pub fn any_since(&self, seq: u64, re: &Regex) -> bool {
        self.lines.iter().rev().take_while(|(s, _)| *s >= seq).any(|(_, l)| re.is_match(l))
    }
}

/// Case-insensitive regex; falls back to a literal match when `pattern` is not valid regex.
pub fn grep_regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|_| RegexBuilder::new(&regex::escape(pattern)).case_insensitive(true).build().unwrap())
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
                Some(_) => {
                    chars.next();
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
    fn strips_colors_and_osc() {
        assert_eq!(strip_ansi("\x1b[32mready\x1b[0m in 300ms"), "ready in 300ms");
        assert_eq!(strip_ansi("\x1b]8;;http://x\x07link\x1b]8;;\x07"), "link");
        assert_eq!(strip_ansi("a\rb\tc"), "ab\tc");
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
