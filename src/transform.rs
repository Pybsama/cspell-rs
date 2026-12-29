//! Changes to the text before it is checked: `substitutions`, `softWordBreaks` and `useIntlWordSegmentation`.
use crate::jsre::JsRegex;
use crate::settings::{Settings, Substitution};
use crate::uni::{self, len16};
use icu_segmenter::{WordSegmenter, WordSegmenterBorrowed, options::WordBreakInvariantOptions};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// Splits a word without changing it.
const BREAK: &str = "\u{ad}";

/// New text for a range of bytes.
type Edit = (usize, usize, String);
/// Lengths of matching parts before and after a change, in UTF-16 units.
type Map = Vec<(usize, usize)>;

#[derive(Default)]
pub struct Transformer {
    replace: BTreeMap<String, String>,
    /// Longest key of `replace`.
    longest: usize,
    /// First bytes of the keys.
    first: Vec<u8>,
    breaks: Vec<JsRegex>,
    segment: bool,
}

/// A text after all changes.
pub struct Changed<'a> {
    pub text: Cow<'a, str>,
    maps: Vec<Map>,
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '-' => out += "\\x2d",
            c if r"|\{}()[]^$+*?.".contains(c) => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out
}

fn break_pattern(rule: &str) -> Result<JsRegex, String> {
    if rule.trim_start().starts_with('/') && rule.trim_start()[1..].contains('/') {
        return JsRegex::parse(rule, "gimu").ok_or_else(|| format!("Invalid soft word break regular expression: \"{rule}\""));
    }
    let Some((before, after)) = rule.split_once('|') else { return Err(format!("Invalid soft word break pattern: \"{rule}\"")) };
    let before = before.strip_prefix('^').map_or_else(|| escape(before), |b| format!("\\b{}", escape(b)));
    let after = after.strip_suffix('$').map_or_else(|| escape(after), |a| format!("{}\\b", escape(a)));
    JsRegex::new(&format!("(?<={before})(?={after})"), "gu").ok_or_else(|| format!("Invalid soft word break pattern: \"{rule}\""))
}

impl Transformer {
    /// `None` if the settings change nothing.
    pub fn new(s: &Settings) -> Result<Option<Transformer>, String> {
        let mut t = Transformer { segment: s.use_intl_word_segmentation == Some(true), ..Default::default() };
        let mut missing = vec![];
        let mut add = |from: &str, to: &str| drop(t.replace.insert(from.to_owned(), to.to_owned()));
        for sub in &s.substitutions {
            match sub {
                Substitution::Pair(from, to) => add(from, to),
                Substitution::Name(name) => match s.substitution_definitions.iter().rev().find(|d| d.0 == *name) {
                    Some(d) => d.1.iter().for_each(|(from, to)| add(from, to)),
                    None => missing.push(name.as_str()),
                },
            }
        }
        if !missing.is_empty() {
            return Err(format!("Missing substitutions: {}", missing.join(", ")));
        }
        t.replace.remove("");
        t.longest = t.replace.keys().map(String::len).max().unwrap_or(0);
        t.first = t.replace.keys().map(|k| k.as_bytes()[0]).collect();
        t.first.dedup();
        for (name, _) in s.soft_word_breaks.iter().filter(|b| b.1) {
            for rule in s.soft_word_break_definitions.iter().filter(|d| d.0 == *name).flat_map(|d| &d.1) {
                t.breaks.push(break_pattern(rule)?);
            }
        }
        Ok((t.segment || t.longest > 0 || !t.breaks.is_empty()).then_some(t))
    }

    /// Longest replacement at a place: its length and the new text.
    fn replacement(&self, text: &str, at: usize) -> Option<(usize, &str)> {
        if !text.is_char_boundary(at) {
            return None;
        }
        let end = (at + self.longest).min(text.len());
        (at + 1..=end).rev().filter(|e| text.is_char_boundary(*e)).find_map(|e| self.replace.get(&text[at..e]).map(|to| (e - at, to.as_str())))
    }

    /// True if one replacement takes the place of the whole text.
    pub fn replaces_all(&self, text: &str) -> bool {
        self.replacement(text, 0).is_some_and(|(len, to)| len == text.len() && to != text)
    }

    pub fn replaces(&self) -> bool {
        self.longest > 0
    }

    pub fn apply<'a>(&self, text: &'a str) -> Changed<'a> {
        let mut out = Changed { text: Cow::Borrowed(text), maps: vec![] };
        if self.longest > 0 {
            let (mut edits, mut at) = (vec![], 0);
            while let Some(next) = text.as_bytes()[at..].iter().position(|b| self.first.contains(b)) {
                at += next;
                match self.replacement(text, at) {
                    Some((len, to)) => {
                        edits.push((at, at + len, to.to_owned()));
                        at += len;
                    }
                    None => at += 1,
                }
            }
            out.edit(edits);
        }
        if self.segment {
            out.edit(segments(&out.text));
        }
        if !self.breaks.is_empty() {
            let mut found = vec![];
            self.breaks.iter().for_each(|b| b.find_all(&out.text, &mut found));
            found.sort_unstable();
            let mut last = None;
            // The same place counts once, and parts do not overlap.
            found.retain(|r| {
                let keep = last.is_none_or(|(a, b)| r.0 >= b && *r != (a, b));
                if keep {
                    last = Some(*r);
                }
                keep
            });
            let edits = found.into_iter().map(|(a, b)| (a, b, if a == b { BREAK.to_owned() } else { format!("{BREAK}{}{BREAK}", &out.text[a..b]) })).collect();
            out.edit(edits);
        }
        out
    }
}

/// Group of letters that ICU does not join with letters of other groups; 0 for most scripts.
fn group(c: char) -> u8 {
    match c {
        '\u{e00}'..='\u{e7f}' => 1,
        '\u{e80}'..='\u{eff}' => 2,
        '\u{1000}'..='\u{109f}' | '\u{a9e0}'..='\u{a9ff}' | '\u{aa60}'..='\u{aa7f}' => 3,
        '\u{1780}'..='\u{17ff}' => 4,
        '\u{1950}'..='\u{19df}' | '\u{1a20}'..='\u{1aaf}' | '\u{aa80}'..='\u{aadf}' | '\u{11700}'..='\u{1173f}' => 5,
        '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7ff}' => 6,
        '\u{2e80}'..='\u{31ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}' | '\u{20000}'.. => 7,
        _ => 0,
    }
}

/// Words that are written without a space between them.
fn segments(text: &str) -> Vec<Edit> {
    static SEGMENTER: LazyLock<WordSegmenterBorrowed<'static>> = LazyLock::new(|| WordSegmenter::new_dictionary(WordBreakInvariantOptions::default()));
    if !text.chars().any(|c| group(c) > 0) {
        return vec![];
    }
    let letter = |c: char| uni::is(c, uni::L | uni::M);
    let mut found = SEGMENTER.segment_str(text).peekable();
    let mut out = vec![];
    let mut last: Option<char> = None;
    for (at, c) in text.char_indices() {
        while found.next_if(|f| *f < at).is_some() {}
        if let Some(b) = last.filter(|b| letter(*b) && letter(c) && !uni::is(c, uni::M)) {
            // The first and last words of scripts that need a dictionary join letters of other scripts.
            let breaks = match (group(b), group(c)) {
                (x, y) if x == y => found.peek() == Some(&at),
                (x, y) => x > 5 || y > 5,
            };
            if breaks {
                out.push((at, at, BREAK.to_owned()));
            }
        }
        last = Some(c);
    }
    out
}

impl Changed<'_> {
    fn edit(&mut self, edits: Vec<Edit>) {
        if edits.is_empty() {
            return;
        }
        let mut new = String::with_capacity(self.text.len() + edits.len() * 2);
        let mut map = vec![];
        let mut last = 0;
        for (a, b, to) in edits {
            let kept = &self.text[last..a];
            if !kept.is_empty() {
                let n = len16(kept);
                map.push((n, n));
                new += kept;
            }
            map.push((len16(&self.text[a..b]), len16(&to)));
            new += &to;
            last = b;
        }
        let kept = &self.text[last..];
        map.push((len16(kept), len16(kept)));
        new += kept;
        self.text = Cow::Owned(new);
        self.maps.push(map);
    }

    /// Finds the places of parts of the changed text in the source. Fast if they are asked for in order.
    pub fn places<'a>(&'a self, source: &'a str) -> Places<'a> {
        let start = || vec![(0, 0, 0); self.maps.len()];
        Places { changed: self, source, new: (0, 0), old: (0, 0), starts: start(), ends: start() }
    }
}

/// Number of a part of a map, and the length of all parts before it on both sides.
type At = (usize, usize, usize);

pub struct Places<'a> {
    changed: &'a Changed<'a>,
    source: &'a str,
    /// Bytes and UTF-16 units seen so far.
    new: (usize, usize),
    old: (usize, usize),
    starts: Vec<At>,
    ends: Vec<At>,
}

/// Goes to a place that is given in bytes or in UTF-16 units.
fn walk(text: &str, seen: &mut (usize, usize), reached: impl Fn(&(usize, usize)) -> bool, passed: bool) {
    if passed {
        *seen = (0, 0);
    }
    for c in text[seen.0..].chars() {
        if reached(seen) {
            break;
        }
        *seen = (seen.0 + c.len_utf8(), seen.1 + c.len_utf16());
    }
}

impl Places<'_> {
    /// Place in the text before the changes, in UTF-16 units.
    fn before(maps: &[Map], state: &mut [At], at: usize) -> usize {
        // At the start of a replaced part: an earlier part that was removed right there does not count.
        let mut replaced = false;
        maps.iter().zip(state).rev().fold(at, |at, (map, s)| {
            if at < s.2 || (replaced && at == s.2) {
                *s = (0, 0, 0);
            }
            while let Some((a, b)) = map.get(s.0).filter(|p| at >= s.2 + p.1 && !(replaced && at == s.2 && p.0 != p.1)) {
                *s = (s.0 + 1, s.1 + a, s.2 + b);
            }
            let inside = map.get(s.0).is_some_and(|(a, b)| a != b);
            replaced |= inside;
            if inside { s.1 } else { s.1 + at - s.2 }
        })
    }

    /// Start in bytes and UTF-16 length in the source of a part of the changed text.
    pub fn origin(&mut self, start: usize, len: usize) -> (usize, usize) {
        let passed = start < self.new.0;
        walk(&self.changed.text, &mut self.new, |s| s.0 >= start, passed);
        let from = Self::before(&self.changed.maps, &mut self.starts, self.new.1);
        let to = Self::before(&self.changed.maps, &mut self.ends, self.new.1 + len);
        let passed = from < self.old.1;
        walk(self.source, &mut self.old, |s| s.1 >= from, passed);
        (self.old.0, to.saturating_sub(from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let replace: BTreeMap<String, String> = [("&eacute;", "é"), ("x", "yyy"), ("&e", "?")].map(|(a, b)| (a.to_owned(), b.to_owned())).into();
        let t = Transformer { longest: 8, first: b"&x".to_vec(), replace, breaks: vec![break_pattern("^ab|").unwrap()], segment: true };
        let source = "caf&eacute; x abcd";
        let c = t.apply(source);
        assert_eq!(c.text, "café yyy ab\u{ad}cd");
        let mut p = c.places(source);
        assert_eq!(p.origin(0, 4), (0, 11));
        assert_eq!(p.origin(14, 2), (16, 2));
        assert_eq!(p.origin(6, 3), (12, 1));
        assert!(t.replaces_all("&eacute;") && !t.replaces_all("&eacute;x"));
        assert!(break_pattern("ab").is_err());
    }
}
