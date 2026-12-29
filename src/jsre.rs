//! JavaScript regular expressions: runs on the linear `regex` engine when possible, on `regress` otherwise.
use regex::Regex;
use std::fmt::Write;

pub type Range = (usize, usize);

pub struct JsRegex {
    everything: bool,
    /// Without the flag `g`, only the first match counts.
    once: bool,
    fast: Option<Regex>,
    slow: Option<regress::Regex>,
    /// Same pattern without assertions: no match here means no match at all.
    guard: Option<Regex>,
}

const SPACE: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
const DIGIT: &str = "0-9";
const WORD: &str = "0-9A-Za-z_";

/// Rewrites a JavaScript pattern for the `regex` crate. With `relax`, assertions are dropped and
/// back references match anything, so the result accepts a superset.
fn translate(src: &str, multiline: bool, unicode: bool, dot_all: bool, relax: bool) -> Option<String> {
    let c: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut in_class = false;
    while i < c.len() {
        let ch = c[i];
        i += 1;
        if ch == '\\' {
            let e = *c.get(i)?;
            i += 1;
            let class = match e {
                'd' => Some((DIGIT, false)),
                'w' => Some((WORD, false)),
                's' => Some((SPACE, false)),
                'D' => Some((DIGIT, true)),
                'W' => Some((WORD, true)),
                'S' => Some((SPACE, true)),
                _ => None,
            };
            if let Some((set, negated)) = class {
                match (in_class, negated) {
                    (true, false) => out += set,
                    _ => write!(out, "[{}{set}]", if negated { "^" } else { "" }).ok()?,
                }
                continue;
            }
            match e {
                'b' if in_class => out += r"\x08",
                'b' => out += if relax { "" } else { r"(?-u:\b)" },
                'B' if relax => {}
                'n' | 'r' | 't' => write!(out, "\\{e}").ok()?,
                'v' => out += r"\x0B",
                'f' => out += r"\x0C",
                '0' if !c.get(i).is_some_and(char::is_ascii_digit) => out += r"\x00",
                '1'..='9' if !in_class && relax => {
                    while c.get(i).is_some_and(char::is_ascii_digit) {
                        i += 1;
                    }
                    out += r"(?s:.*?)";
                }
                'x' | 'u' => {
                    let n = if e == 'x' { 2 } else { 4 };
                    let hex: String = if e == 'u' && unicode && c.get(i) == Some(&'{') {
                        let end = i + c[i..].iter().position(|x| *x == '}')?;
                        let h = c[i + 1..end].iter().collect();
                        i = end + 1;
                        h
                    } else {
                        let h = c.get(i..i + n)?.iter().collect();
                        i += n;
                        h
                    };
                    char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?;
                    write!(out, "\\x{{{hex}}}").ok()?;
                }
                'p' | 'P' if unicode => {
                    let end = i + c[i..].iter().position(|x| *x == '}')?;
                    write!(out, "\\{e}{}", c[i..=end].iter().collect::<String>()).ok()?;
                    i = end + 1;
                }
                e if e.is_ascii_alphanumeric() => return None,
                e if e.is_ascii() && e != ' ' && !e.is_ascii_control() => write!(out, "\\{e}").ok()?,
                e => out.push(e),
            }
            continue;
        }
        if in_class {
            match ch {
                ']' => {
                    in_class = false;
                    out.push(']');
                }
                '[' | '&' | '~' => write!(out, "\\{ch}").ok()?,
                '-' if c.get(i) == Some(&'-') || out.ends_with("\\-") => out += r"\-",
                // `\w-x` is a literal dash in JavaScript.
                '-' if out.ends_with(WORD) || out.ends_with(DIGIT) || out.ends_with(SPACE) => out += r"\-",
                '-' if c.get(i) == Some(&'\\') && matches!(c.get(i + 1), Some('w' | 'd' | 's')) => out += r"\-",
                _ => out.push(ch),
            }
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                if c.get(i) == Some(&'^') && c.get(i + 1) == Some(&']') {
                    out += r"[\s\S]";
                    in_class = false;
                    i += 2;
                } else if c.get(i) == Some(&']') {
                    return None;
                } else {
                    out.push('[');
                    if c.get(i) == Some(&'^') {
                        out.push('^');
                        i += 1;
                    }
                }
            }
            '.' if dot_all => out += r"[\s\S]",
            '.' => out += r"[^\n\r\x{2028}\x{2029}]",
            '^' | '$' if relax => {}
            '^' | '$' if multiline => write!(out, "(?mR:{ch})").ok()?,
            '(' if c.get(i) == Some(&'?') => {
                let look = matches!((c.get(i + 1), c.get(i + 2)), (Some('=' | '!'), _) | (Some('<'), Some('=' | '!')));
                if !look {
                    out.push('(');
                    continue;
                }
                if !relax {
                    return None;
                }
                let (mut depth, mut cls) = (1, false);
                while depth > 0 {
                    match *c.get(i)? {
                        '\\' => i += 1,
                        '[' => cls = true,
                        ']' => cls = false,
                        '(' if !cls => depth += 1,
                        ')' if !cls => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                // A quantifier on an assertion would have nothing to repeat.
                out += "(?:)";
            }
            _ => out.push(ch),
        }
    }
    (!in_class).then_some(out)
}

impl JsRegex {
    pub fn new(source: &str, flags: &str) -> Option<JsRegex> {
        if source == ".*" {
            return Some(JsRegex { everything: true, once: false, fast: None, slow: None, guard: None });
        }
        // Deeply nested groups would need too much stack.
        let mut depth = 0i32;
        if source.bytes().any(|b| {
            depth += (b == b'(') as i32 - (b == b')') as i32;
            depth > 200
        }) {
            return None;
        }
        let (multiline, unicode, icase) = (flags.contains('m'), flags.contains('u'), flags.contains('i'));
        let dot_all = flags.contains('s');
        let slow = regress::Regex::with_flags(source, regress::Flags { icase, multiline, unicode, dot_all, ..Default::default() }).ok()?;
        let build = |relax: bool| {
            let pattern = translate(source, multiline, unicode, dot_all, relax)?;
            regex::RegexBuilder::new(&pattern).case_insensitive(icase).size_limit(20 << 20).build().ok()
        };
        if flags.contains('y') {
            return Some(JsRegex { everything: false, once: false, fast: None, slow: Some(slow), guard: None });
        }
        let fast = build(false);
        let guard = if fast.is_none() { build(true) } else { None };
        Some(JsRegex { everything: false, once: false, slow: fast.is_none().then_some(slow), fast, guard })
    }

    /// Parses `/pattern/flags` or a bare pattern, see `stringToRegExp`.
    pub fn parse(text: &str, default_flags: &str) -> Option<JsRegex> {
        if let Some((source, flags)) = text.strip_prefix(crate::js::LITERAL).and_then(|t| t.strip_prefix('/')?.rsplit_once('/')) {
            return Self::new(source, flags).map(|r| JsRegex { once: !flags.contains('g'), ..r });
        }
        let t = crate::uni::trim(text);
        let mut parts = None;
        if let Some(body) = t.strip_prefix('/') {
            // The first closing slash followed only by flags wins.
            let mut from = 0;
            while let Some(at) = body[from..].find('/').map(|p| p + from) {
                let flags = &body[at + 1..];
                if flags.chars().all(|c| "gimuxy".contains(c)) {
                    parts = Some((&body[..at], flags));
                    break;
                }
                from = at + 1;
            }
        }
        let (pattern, flags) = parts.unwrap_or((t, default_flags));
        if pattern.is_empty() {
            return None;
        }
        if flags.contains('x') { Self::new(&remove_verbose(pattern), flags) } else { Self::new(pattern, flags) }
    }

    pub fn find_all(&self, text: &str, out: &mut Vec<Range>) {
        let from = out.len();
        self.find_each(text, out);
        if self.once {
            out.truncate(from + 1);
        }
    }

    fn find_each(&self, text: &str, out: &mut Vec<Range>) {
        if self.everything {
            out.push((0, text.len()));
        } else if let Some(re) = &self.fast {
            out.extend(re.find_iter(text).map(|m| (m.start(), m.end())));
        } else if let Some(re) = &self.slow {
            let start = match &self.guard {
                Some(g) => match g.find(text) {
                    Some(m) => m.start(),
                    None => return,
                },
                None => 0,
            };
            out.extend(re.find_from(text, start).map(|m| (m.range.start, m.range.end)));
        }
    }
}

/// Flag `x`: white space and comments are not part of the pattern.
fn remove_verbose(pattern: &str) -> String {
    let c: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '\\' => {
                i += 1;
                match c.get(i) {
                    Some(n @ ('#' | ' ' | '\n' | '\r' | '\t')) => out.push(*n),
                    Some(n) => out.extend(['\\', *n]),
                    None => {}
                }
            }
            '[' => {
                out.push('[');
                let mut escaped = false;
                while i + 1 < c.len() {
                    i += 1;
                    out.push(c[i]);
                    if c[i] == ']' && !escaped {
                        break;
                    }
                    escaped = c[i] == '\\' && !escaped;
                }
            }
            ' ' | '\n' | '\r' | '\t' => {}
            '#' => {
                while i + 1 < c.len() && c[i + 1] != '\n' {
                    i += 1;
                }
            }
            ch => out.push(ch),
        }
        i += 1;
    }
    out
}

fn union(mut ranges: Vec<Range>) -> Vec<Range> {
    ranges.sort();
    let mut out: Vec<Range> = vec![];
    let mut it = ranges.into_iter();
    let Some((mut start, mut end)) = it.next() else { return out };
    for (a, b) in it {
        if a > end {
            out.push((start, end));
            (start, end) = (a, b);
        } else {
            end = end.max(b);
        }
    }
    if start < end {
        out.push((start, end));
    }
    out
}

/// Text ranges to check: everything matched by `include` that `ignore` does not match, unless `counts` refuses the match.
pub fn included_ranges(text: &str, include: &[std::sync::Arc<JsRegex>], ignore: &[std::sync::Arc<JsRegex>], counts: impl Fn(&Range) -> bool) -> Vec<Range> {
    let find = |list: &[std::sync::Arc<JsRegex>]| {
        let mut out = vec![];
        list.iter().for_each(|r| r.find_all(text, &mut out));
        union(out)
    };
    let mut excluded = find(ignore);
    excluded.retain(counts);
    let included = if include.is_empty() { vec![(0, text.len())] } else { find(include) };
    if excluded.is_empty() {
        return included;
    }
    let mut out = Vec::with_capacity(included.len() + excluded.len());
    let mut ex = 0;
    for (mut start, end) in included {
        while ex < excluded.len() {
            let (a, b) = excluded[ex];
            if a >= end {
                break;
            }
            if b > start {
                if a > start {
                    out.push((start, a));
                }
                start = b;
                if start >= end {
                    break;
                }
            }
            ex += 1;
        }
        if start < end {
            out.push((start, end));
        }
    }
    out
}
