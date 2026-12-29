//! Port of `lineValidatorFactory.ts`: finds the unknown words of a text segment.
use crate::dict::{Collection, Suggestion};
use crate::split::split;
use crate::uni::{self, CJK, L, LL, LU, M, WORD, char_at, char_before, class, len16, lower};
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;
use std::sync::LazyLock;

pub struct Options {
    pub min_word_length: usize,
    pub ignore_random_strings: bool,
    pub min_random_length: usize,
    pub flag_words: FxHashSet<String>,
}

#[derive(Clone, Debug)]
pub struct Issue {
    pub start: usize,
    pub text: Rc<str>,
    pub flagged: bool,
    /// Preferred suggestions.
    pub fixes: Rc<Vec<Suggestion>>,
    /// UTF-16 length in the source.
    pub len: usize,
    /// Found by the word splitter.
    pub split: bool,
}

#[derive(Clone, Copy, Default)]
struct Info {
    found: Option<bool>,
    flagged: Option<bool>,
    ignored: Option<bool>,
    fin: bool,
}

/// Word being checked: a byte range of the segment.
#[derive(Clone, Copy)]
struct Word<'a> {
    start: usize,
    text: &'a str,
    /// Length in the source when the text was changed.
    changed: bool,
    flagged: Option<bool>,
}

struct Found<'a> {
    word: Word<'a>,
    text: Option<String>,
    split: bool,
}

/// Answers that do not depend on the file, kept between files.
#[derive(Default)]
pub struct Memo {
    known: FxHashMap<Box<str>, u8>,
}

const HAS: u8 = 1;
const IGNORED: u8 = 4;
const FORBIDDEN: u8 = 16;

impl Memo {
    fn get(&mut self, word: &str, bit: u8, compute: impl FnOnce() -> bool) -> bool {
        // Each question uses two bits: the answer and whether it is known.
        if let Some(v) = self.known.get_mut(word) {
            if *v & (bit << 1) == 0 {
                *v |= bit << 1 | if compute() { bit } else { 0 };
            }
            return *v & bit != 0;
        }
        let yes = compute();
        if self.known.len() > 2_000_000 {
            self.known.clear();
        }
        self.known.insert(word.into(), bit << 1 | if yes { bit } else { 0 });
        yes
    }
}

/// State of one file.
pub struct Validator<'a> {
    dict: &'a Collection,
    options: &'a Options,
    memo: &'a mut Memo,
    info: FxHashMap<Box<str>, Info>,
    successful: FxHashSet<Box<str>>,
    issues: FxHashMap<Box<str>, (usize, Vec<Issue>)>,
}

/// `[\p{L}\w'’`.+\u00AD-]`
fn is_word_start(c: char) -> bool {
    class(c) & (L | WORD) != 0 || matches!(c, '\'' | '’' | '`' | '.' | '+' | '\u{ad}' | '-')
}

/// Matches `regExWordsAndDigits` from `from`.
pub fn next_possible_word(s: &str, from: usize) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let mut i = from;
    let start = loop {
        let c = char_at(s, i)?;
        if is_word_start(c) {
            break i;
        }
        i += c.len_utf8();
    };
    while i < b.len() {
        let j = if b[i] == b'\\' && b.get(i + 1) == Some(&b'\'') { i + 1 } else { i };
        let c = char_at(s, j).unwrap();
        if !is_word_start(c) && class(c) & M == 0 {
            break;
        }
        i = j + c.len_utf8();
    }
    Some((start, i))
}

/// Matches `regExWords` from `from`; ideographs are not letters here.
fn next_word(s: &str, from: usize) -> Option<(usize, usize)> {
    let letter = |i: usize| char_at(s, i).filter(|c| class(*c) & (L | CJK) == L).map(|c| i + c.len_utf8());
    let mark = |i: usize| char_at(s, i).filter(|c| class(*c) & (M | CJK) == M).map_or(i, |c| i + c.len_utf8());
    let mut i = from;
    while letter(i).is_none() {
        i += char_at(s, i)?.len_utf8();
    }
    let start = i;
    i = mark(letter(i).unwrap());
    loop {
        let rest = &s[i..];
        let quoted = rest.strip_prefix('\\').unwrap_or(rest);
        let skip = quoted.chars().next().filter(|c| matches!(c, '\'' | '’')).map(|c| rest.len() - quoted.len() + c.len_utf8());
        match skip.and_then(|n| letter(i + n)).or_else(|| letter(i)) {
            Some(j) => i = mark(j),
            None => return Some((start, i)),
        }
    }
}

/// Splits at `regExpCamelCaseWordBreaksWithEnglishSuffix`; offsets are relative to `s`.
fn camel_pieces(s: &str) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let mut start = 0;
    let has = |i: usize, m: u8| char_at(s, i).is_some_and(|c| class(c) & m != 0);
    let len = |i: usize| char_at(s, i).map_or(0, char::len_utf8);
    // `(?<=X\p{M}?)`
    let behind = |i: usize, m: u8| {
        let Some(c) = char_before(s, i) else { return false };
        class(c) & m != 0 || class(c) & M != 0 && char_before(s, i - c.len_utf8()).is_some_and(|c| class(c) & m != 0)
    };
    for (i, c) in s.char_indices() {
        if c == '\u{ad}' {
            out.push((start, i));
            start = i + 2;
            continue;
        }
        if i == 0 || class(c) & LU == 0 {
            continue;
        }
        let after = i + c.len_utf8();
        let marked = if has(after, M) { after + len(after) } else { after };
        let cut = behind(i, LL) || behind(i, LU) && (has(marked, LL) || has(after, LL)) && {
            let suffix = |at: usize| {
                ["s", "ing", "ies", "es", "ings", "ed", "ning"].iter().any(|e| s[at..].starts_with(e) && !has(at + e.len(), LL))
            };
            !(suffix(marked) || suffix(after))
        };
        // A split at the end of the previous one gives an empty piece in JavaScript too.
        if cut && i >= start {
            out.push((start, i));
            start = i;
        }
    }
    out.push((start.min(s.len()), s.len()));
    out
}

/// `/^([\p{Lu}\p{M}]{2,})['’]?(?:s|ing|ies|es|ings|ize|ed|ning)$/u`
fn caps_stem(s: &str) -> Option<&str> {
    if !s.ends_with(['s', 'g', 'e', 'd']) {
        return None;
    }
    let end = s.char_indices().find(|(_, c)| class(*c) & (LU | M) == 0).map(|(i, _)| i)?;
    s[..end].chars().nth(1)?;
    let rest = &s[end..];
    let tail = rest.strip_prefix(['\'', '’']).unwrap_or(rest);
    ["s", "ing", "ies", "es", "ings", "ize", "ed", "ning"].contains(&tail).then_some(&s[..end])
}

/// `isRandomString`: too many character kinds for the length.
fn is_random(s: &str) -> bool {
    static STEPS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            ("[0-9]+", "0"),
            (r"\p{Ll}\p{M}+", "a"),
            (r"\p{Lu}\p{M}+", "A"),
            (r"\p{Lu}?\p{Ll}+", "1"),
            (r"\p{Lu}+", "2"),
            (r"\p{M}", "4"),
            ("_", ""),
            ("[-_.']+", "3"),
        ]
        .map(|(p, r)| (Regex::new(p).unwrap(), r))
        .to_vec()
    });
    if s.contains('\u{ad}') {
        return false;
    }
    let mut t = s.to_owned();
    for (re, to) in STEPS.iter() {
        t = re.replace_all(&t, *to).into_owned();
    }
    len16(&t) * 2 >= len16(s)
}

/// Long hexadecimal sequences, in one case and with a digit or a dash.
fn hex_sequences(s: &str) -> Vec<(usize, usize)> {
    let b = s.as_bytes();
    let hex = |i: usize| b[i].is_ascii_hexdigit();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        // The sequence starts at a word boundary or after `_`.
        if !hex(i) || i > 0 && b[i - 1].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let run = b[i..].iter().take_while(|c| c.is_ascii_hexdigit() || **c == b'-').count();
        // Gives characters back until the end is a boundary too.
        let end = (i + 2..=i + run).rev().find(|e| hex(e - 1) && (*e == b.len() || !b[*e].is_ascii_alphanumeric()));
        let Some(end) = end else {
            i += 1;
            continue;
        };
        let t = &s[i..end];
        let one_case = !t.bytes().any(|c| c.is_ascii_uppercase()) || !t.bytes().any(|c| c.is_ascii_lowercase());
        let letter = |c: Option<char>| c.is_some_and(|c| class(c) & L != 0);
        if t.len() >= 8 && one_case && t.bytes().any(|c| c.is_ascii_digit() || c == b'-') && !letter(char_before(s, i)) && !letter(char_at(s, end)) {
            out.push((i, end));
        }
        i = end;
    }
    out
}

/// `/^[-+]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][-+]?\d+)?$/`
pub fn is_numeric(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    s.bytes().next().is_some_and(|c| c.is_ascii_digit() || c == b'.')
        && s.bytes().any(|c| c.is_ascii_digit())
        && s.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-'))
        && s.parse::<f64>().is_ok()
}

fn drop_excluded<'a>(issues: Vec<Found<'a>>, hex: &[(usize, usize)]) -> Vec<Found<'a>> {
    let mut j = 0;
    issues
        .into_iter()
        .filter(|f| {
            while j < hex.len() && hex[j].1 <= f.word.start {
                j += 1;
            }
            j >= hex.len() || f.word.flagged == Some(true) || f.word.start < hex[j].0
        })
        .collect()
}

impl<'a> Validator<'a> {
    pub fn new(dict: &'a Collection, options: &'a Options, memo: &'a mut Memo) -> Self {
        Validator { dict, options, memo, info: Default::default(), successful: Default::default(), issues: Default::default() }
    }

    fn info(&self, word: &str) -> Info {
        self.info.get(word).copied().unwrap_or_default()
    }

    fn update(&mut self, word: &str, f: impl FnOnce(&mut Info)) {
        match self.info.get_mut(word) {
            Some(i) => f(i),
            None => {
                let mut i = Info::default();
                f(&mut i);
                self.info.insert(word.into(), i);
            }
        }
    }

    fn ignored(&mut self, word: &str) -> bool {
        if let Some(v) = self.info(word).ignored {
            return v;
        }
        let dict = self.dict;
        let v = self.memo.get(word, IGNORED, || dict.is_no_suggest(word));
        self.update(word, |i| i.ignored = Some(v));
        v
    }

    fn flagged(&mut self, word: &str) -> bool {
        if let Some(v) = self.info(word).flagged {
            return v;
        }
        let flags = &self.options.flag_words;
        let dict = self.dict;
        let listed = !flags.is_empty() && (flags.contains(word) || flags.contains(&*lower(word)));
        let v = (listed || self.memo.get(word, FORBIDDEN, || dict.is_forbidden(word))) && !self.ignored(word);
        self.update(word, |i| i.flagged = Some(v));
        v
    }

    fn has(&mut self, word: &str) -> bool {
        let info = self.info(word);
        if let Some(v) = info.found {
            return v;
        }
        if info.flagged == Some(true) {
            return true;
        }
        let dict = self.dict;
        let v = self.memo.get(word, HAS, || dict.has(word));
        self.update(word, |i| i.found = Some(v));
        v
    }

    fn valid_with_escape(&mut self, line: &str, start: usize, word: &str) -> bool {
        let plain = |w: &str| w.replace('\\', "");
        let first = if word.contains('\\') { self.has(&plain(word)) } else { self.has(word) };
        if first {
            return true;
        }
        start > 0 && line.as_bytes()[start - 1] == b'\\' && {
            let rest = &word[word.chars().next().map_or(0, char::len_utf8)..];
            if rest.contains('\\') { self.has(&plain(rest)) } else { self.has(rest) }
        }
    }

    /// Returns (flagged, found).
    fn check(&mut self, line: &str, w: &Word) -> (bool, bool) {
        let info = self.info(w.text);
        if info.fin {
            let flagged = w.flagged.unwrap_or(info.ignored != Some(true) && info.flagged == Some(true));
            return (flagged, !flagged && info.found == Some(true));
        }
        let ignored = self.ignored(w.text);
        let flagged = w.flagged.unwrap_or_else(|| self.flagged(w.text));
        let found = match self.info(w.text).found {
            Some(f) => f,
            None => !flagged && (ignored || self.valid_with_escape(line, w.start, w.text)),
        };
        self.update(w.text, |i| {
            // Replaces the answer for the word as written: `\nother` makes `nother` valid in the rest of the file.
            i.found = Some(found);
            i.flagged = Some(flagged);
            i.fin = true;
        });
        (flagged, !flagged && found)
    }

    fn too_short(&self, line: &str, w: &Word, ignore_suffix: bool) -> bool {
        let min = self.options.min_word_length;
        if len16(w.text) >= min * 2 || w.text.chars().count() >= min || w.changed {
            return false;
        }
        if char_before(line, w.start).is_some_and(|c| class(c) & L != 0) {
            return false;
        }
        ignore_suffix || !char_at(line, w.start + w.text.len()).is_some_and(|c| class(c) & L != 0)
    }

    fn caps_suffix_ok(&mut self, line: &str, w: &Word) -> bool {
        let Some(stem) = caps_stem(w.text) else { return false };
        let v = Word { start: w.start, text: stem, changed: false, flagged: None };
        let (flagged, found) = self.check(line, &v);
        !flagged && (found || !w.changed && self.too_short(line, &v, true))
    }

    fn splitter_valid(&mut self, line: &str, start: usize, text: &str) -> bool {
        if self.successful.contains(text) {
            return true;
        }
        if self.flagged(text) {
            return false;
        }
        // The text differs from the source once a soft hyphen was removed.
        let w = Word { start, text, changed: !line[start..].starts_with(text), flagged: None };
        self.valid_with_escape(line, start, text) || self.too_short(line, &w, false) || self.caps_suffix_ok(line, &w)
    }

    fn remember(&mut self, word: &str) {
        self.successful.insert(word.into());
    }

    fn long_enough(&self, word: &str, flagged: bool) -> bool {
        flagged || word.len() >= self.options.min_word_length && len16(word) >= self.options.min_word_length
    }

    fn check_full<'l>(&mut self, line: &'l str, mut w: Word<'l>, out: &mut Vec<Found<'l>>) {
        if w.flagged == Some(true) {
            out.push(Found { word: w, text: None, split: false });
            return;
        }
        if self.caps_suffix_ok(line, &w) {
            return;
        }
        if self.ignored(w.text) {
            return self.remember(w.text);
        }
        let (flagged, found) = self.check(line, &w);
        if found {
            return self.remember(w.text);
        }
        if flagged {
            w.flagged = Some(true);
            out.push(Found { word: w, text: None, split: false });
            return;
        }
        let before = out.len();
        for (a, b) in camel_pieces(w.text) {
            let text = &w.text[a..b];
            if self.successful.contains(text) {
                continue;
            }
            let flagged = self.flagged(text);
            if !self.long_enough(text, flagged) {
                continue;
            }
            let mut p = Word { start: w.start + a, text, changed: false, flagged: Some(flagged) };
            let (flagged, found) = self.check(line, &p);
            p.flagged = Some(flagged);
            if !flagged && found || is_repeating(text) {
                self.remember(text);
                continue;
            }
            out.push(Found { word: p, text: None, split: false });
        }
        if out.len() == before {
            self.remember(w.text);
        }
    }

    fn check_possible<'l>(&mut self, line: &'l str, start: usize, end: usize) -> Vec<Found<'l>> {
        let text = &line[start..end];
        let flagged = |text: &'l str| vec![Found { word: Word { start, text, changed: false, flagged: Some(true) }, text: None, split: false }];
        if self.flagged(text) {
            return flagged(text);
        }
        if let Some(t) = text.strip_suffix('.').filter(|t| !t.is_empty())
            && self.flagged(t)
        {
            return flagged(t);
        }
        let mut mismatches = vec![];
        let mut at = 0;
        while let Some((a, b)) = next_word(text, at) {
            at = b;
            let word = &text[a..b];
            if self.successful.contains(word) {
                continue;
            }
            let flagged = self.flagged(word);
            if self.long_enough(word, flagged) {
                self.check_full(line, Word { start: start + a, text: word, changed: false, flagged: Some(flagged) }, &mut mismatches);
            }
        }
        if mismatches.is_empty() {
            return mismatches;
        }
        let hex: Vec<(usize, usize)> =
            if self.options.ignore_random_strings { hex_sequences(text).iter().map(|(a, b)| (a + start, b + start)).collect() } else { vec![] };
        mismatches = drop_excluded(mismatches, &hex);
        if mismatches.is_empty() {
            return mismatches;
        }
        // The splitter reads past numbers.
        let (mut start, mut end) = (start, end);
        while is_numeric(&line[start..end]) {
            match next_possible_word(line, end) {
                Some(r) => (start, end) = r,
                None => return vec![],
            }
        }
        let min = self.options.min_word_length.min(3);
        let mut left = vec![];
        for p in split(line, start, end, &mut |at, t| self.splitter_valid(line, at, t)) {
            if p.found {
                continue;
            }
            let source = &line[p.start..p.end];
            let changed = source != p.text;
            if let Some(stem) = caps_stem(&p.text) {
                let (flagged, found) = self.check(line, &Word { start: p.start, text: stem, changed, flagged: None });
                if !flagged && found {
                    continue;
                }
            }
            let flagged = self.flagged(&p.text);
            let mut units = p.text.encode_utf16();
            let (a, b) = (units.next().unwrap_or(0), units.next().unwrap_or(0));
            if flagged || len16(&p.text) >= min || a & 0xff80 != 0 || b & 0xff80 != 0 {
                let word = Word { start: p.start, text: source, changed, flagged: Some(flagged) };
                left.push(Found { word, text: changed.then_some(p.text), split: true });
            }
        }
        let left = drop_excluded(left, &hex);
        if left.len() < mismatches.len() { left } else { mismatches }
    }

    /// Checks one segment and adds the issues found, with offsets in the segment.
    pub fn validate(&mut self, line: &str, out: &mut Vec<Issue>) {
        let mut at = 0;
        while let Some((start, end)) = next_possible_word(line, at) {
            at = end;
            let text = &line[start..end];
            if text.len() >= self.options.min_random_length
                && self.options.ignore_random_strings
                && len16(text) >= self.options.min_random_length
                && is_random(text)
            {
                continue;
            }
            if self.successful.contains(text) {
                continue;
            }
            if let Some((base, issues)) = self.issues.get(text) {
                out.extend(issues.iter().map(|i| Issue { start: i.start + start - base, ..i.clone() }));
                continue;
            }
            let issues: Vec<Issue> = self
                .check_possible(line, start, end)
                .into_iter()
                .map(|f| {
                    let text = f.text.as_deref().unwrap_or(f.word.text);
                    let fixes = self.dict.suggestions(text);
                    let fixes = if fixes.is_empty() { vec![] } else { crate::dict::adjust_case(text, fixes, self.dict.locale.as_ref()) };
                    Issue { start: f.word.start, text: text.into(), flagged: f.word.flagged == Some(true), fixes: Rc::new(fixes), len: len16(f.word.text), split: f.split }
                })
                .collect();
            out.extend(issues.iter().cloned());
            self.issues.insert(text.into(), (start, issues));
        }
    }
}

/// `/^(\w)\1{3,}$/i`
fn is_repeating(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 4 && uni::is(b[0] as char, WORD) && b[0] < 128 && b.iter().all(|c| c.eq_ignore_ascii_case(&b[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanners() {
        let words = |s: &str| {
            let (mut out, mut at) = (vec![], 0);
            while let Some((a, b)) = next_word(s, at) {
                out.push(s[a..b].to_owned());
                at = b;
            }
            out
        };
        assert_eq!(words("don't can\\'t a_b 漢字x '"), ["don't", "can\\'t", "a", "b", "x"]);
        let camel = |s: &'static str| camel_pieces(s).into_iter().map(|(a, b)| &s[a..b]).collect::<Vec<_>>();
        assert_eq!(camel("myHTTPServer"), ["my", "HTTP", "Server"]);
        assert_eq!(camel("allURLs"), ["all", "URLs"]);
        assert_eq!(caps_stem("URLs"), Some("URL"));
        assert_eq!(caps_stem("Us"), None);
        assert_eq!(hex_sequences("x_0123abcdef-9 zz").len(), 1);
        assert!(is_numeric("1.5e-3") && !is_numeric("e5") && !is_numeric("1e"));
        assert!(is_repeating("aAaa") && !is_repeating("aab"));
    }
}
