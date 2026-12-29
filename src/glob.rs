//! Glob matching with the rules of `cspell-glob` and the syntax of picomatch.
use crate::paths::{self, PathText};
use rustc_hash::FxHashSet;
use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};

pub const CWD: &str = "${cwd}";

#[derive(Clone, Debug, Default)]
pub struct GlobDef {
    pub glob: String,
    pub root: Option<String>,
    /// Configuration file it comes from.
    pub source: Option<std::sync::Arc<str>>,
}

impl PartialEq for GlobDef {
    fn eq(&self, other: &Self) -> bool {
        self.glob == other.glob && self.root == other.root
    }
}

// ---------------------------------------------------------------- paths

/// Resolves `.` and `..` without touching the disk. Paths to other computers have to be allowed.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            Component::Prefix(p) => out.extend(paths::prefix(p.kind(), p.as_os_str())),
            c => out.push(c),
        }
    }
    paths::local(out)
}

/// Absolute folder with a trailing slash.
pub fn dir(path: &str, base: &str) -> String {
    let p = normalize(&Path::new(base).join(path)).text().into_owned();
    if p.ends_with('/') { p } else { p + "/" }
}

/// Relative path from a folder (with trailing slash) to `to`.
pub fn relative(from: &str, to: &str) -> String {
    if let Some(rest) = to.strip_prefix(from) {
        return rest.to_owned();
    }
    let a: Vec<&str> = from.trim_end_matches('/').split('/').collect();
    let b: Vec<&str> = to.split('/').collect();
    let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    // Another drive.
    if same == 0 && !to.starts_with('/') && paths::is_absolute(to) {
        return to.to_owned();
    }
    "../".repeat(a.len() - same) + &b[same.min(b.len())..].join("/")
}

pub fn percent_decode(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16));
        match (b[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn is_nested(rel: &str) -> bool {
    !(rel == ".." || rel.starts_with("../") || paths::is_absolute(rel))
}

// ---------------------------------------------------------------- pattern syntax

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    One,
    Optional,
    Some,
    Any,
}

#[derive(Debug, Clone)]
enum Node {
    Lit(String),
    /// `?`; the flag marks the start of a path segment.
    Char(bool),
    /// `*`; the flag marks the start of a path segment.
    Star(bool),
    /// `.*`: at least one character and not `..`.
    AfterDot,
    /// `**` on its own.
    Globstar,
    /// `**/`
    GlobstarSlash,
    /// `/**/`
    SlashGlobstarSlash,
    /// `/**` at the end.
    SlashGlobstar,
    Class { negated: bool, ranges: Vec<(char, char)>, literal: String },
    Group(Kind, Vec<Vec<Node>>),
    /// `!(a|b)`; the last field is literal text the look-ahead has to cover, `None` when anything may follow.
    Not(Vec<Vec<Node>>, Option<String>),
}

struct Parser {
    c: Vec<char>,
    i: usize,
}

/// Limits for patterns from files of a project; a pattern beyond them matches nothing.
const MAX_PATTERN: usize = 10_000;
const MAX_NESTING: usize = 50;
const MAX_DEPTH: usize = 4000;

fn posix_class(name: &str) -> Option<&'static [(char, char)]> {
    Some(match name {
        "alnum" => &[('a', 'z'), ('A', 'Z'), ('0', '9')],
        "alpha" => &[('a', 'z'), ('A', 'Z')],
        "ascii" => &[('\0', '\x7f')],
        "blank" => &[(' ', ' '), ('\t', '\t')],
        "cntrl" => &[('\0', '\x1f'), ('\x7f', '\x7f')],
        "digit" => &[('0', '9')],
        "graph" => &[('!', '~')],
        "lower" => &[('a', 'z')],
        "print" => &[(' ', '~')],
        "punct" => &[('!', '/'), (':', '@'), ('[', '`'), ('{', '~')],
        "space" => &[(' ', ' '), ('\t', '\r')],
        "upper" => &[('A', 'Z')],
        "word" => &[('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
        "xdigit" => &[('a', 'f'), ('A', 'F'), ('0', '9')],
        _ => return None,
    })
}

impl Parser {
    fn peek(&self, n: usize) -> Option<char> {
        self.c.get(self.i + n).copied()
    }

    /// Index of the bracket closing the one at `open`.
    fn closing(&self, open: usize, a: char, b: char) -> Option<usize> {
        let mut depth = 0;
        let mut i = open;
        while i < self.c.len() {
            match self.c[i] {
                '\\' => i += 1,
                c if c == a => depth += 1,
                c if c == b => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn class(&mut self) -> Option<Node> {
        let start = self.i;
        let mut i = self.i + 1;
        let negated = matches!(self.c.get(i), Some('!' | '^'));
        i += negated as usize;
        let first = i;
        let mut ranges = vec![];
        loop {
            let ch = *self.c.get(i)?;
            if ch == ']' && i > first {
                break;
            }
            if ch == '[' && self.c.get(i + 1) == Some(&':') {
                let end = (i + 2..self.c.len()).find(|j| self.c[*j] == ':' && self.c.get(j + 1) == Some(&']'));
                if let Some(end) = end
                    && let Some(set) = posix_class(&self.c[i + 2..end].iter().collect::<String>())
                {
                    ranges.extend(set);
                    i = end + 2;
                    continue;
                }
            }
            let item = |i: &mut usize| -> Option<char> {
                if self.c.get(*i) == Some(&'\\') {
                    *i += 1;
                }
                let ch = *self.c.get(*i)?;
                *i += 1;
                Some(ch)
            };
            let lo = item(&mut i)?;
            if self.c.get(i) == Some(&'-') && self.c.get(i + 1).is_some_and(|c| *c != ']') {
                i += 1;
                ranges.push((lo, item(&mut i)?));
            } else {
                ranges.push((lo, lo));
            }
        }
        self.i = i + 1;
        let literal: String = self.c[start..=i].iter().collect();
        let special = literal[1..literal.len() - 1].contains(['-', '*', '+', '?', '.', '^', '$', '{', '}', '(', ')', '|', '[', ']', '\\']);
        Some(Node::Class { negated, ranges, literal: if special { String::new() } else { literal } })
    }

    /// Parses until one of `stop` at this nesting level.
    fn list(&mut self, stop: &[char]) -> Vec<Node> {
        let mut out: Vec<Node> = vec![];
        let begin = self.i;
        fn lit(out: &mut Vec<Node>, c: char) {
            match out.last_mut() {
                Some(Node::Lit(s)) => s.push(c),
                _ => out.push(Node::Lit(c.to_string())),
            }
        }
        while let Some(ch) = self.peek(0) {
            if stop.contains(&ch) {
                break;
            }
            let prev = if self.i == 0 { None } else { Some(self.c[self.i - 1]) };
            let at_start = self.i == 0 || prev == Some('/');
            match ch {
                '\\' => {
                    if let Some(n) = self.peek(1) {
                        lit(&mut out, n);
                    }
                    self.i += 2;
                    continue;
                }
                '"' => {
                    self.i += 1;
                    continue;
                }
                '@' | '+' | '*' | '?' | '!' if self.peek(1) == Some('(') && self.closing(self.i + 1, '(', ')').is_some() => {
                    let end = self.closing(self.i + 1, '(', ')').unwrap();
                    self.i += 2;
                    let mut alts = vec![self.list(&['|', ')'])];
                    while self.peek(0) == Some('|') {
                        self.i += 1;
                        alts.push(self.list(&['|', ')']));
                    }
                    self.i = end + 1;
                    let rest: String = self.c[self.i..].iter().collect();
                    out.push(match ch {
                        '@' => Node::Group(Kind::One, alts),
                        '+' => Node::Group(Kind::Some, alts),
                        '*' => Node::Group(Kind::Any, alts),
                        '?' => Node::Group(Kind::Optional, alts),
                        _ => {
                            let star = alts.iter().flatten().any(|n| matches!(n, Node::Star(_) | Node::Globstar | Node::AfterDot));
                            let ext = rest.strip_prefix('.').is_some_and(|r| !r.is_empty() && !r.contains(['.', '/', '\\']));
                            let tail = if rest.chars().all(|c| c == ')') { Some(String::new()) } else if star && ext { Some(rest) } else { None };
                            Node::Not(alts, tail)
                        }
                    });
                    continue;
                }
                '(' if self.closing(self.i, '(', ')').is_some() => {
                    let end = self.closing(self.i, '(', ')').unwrap();
                    self.i += 1;
                    let mut alts = vec![self.list(&['|', ')'])];
                    while self.peek(0) == Some('|') {
                        self.i += 1;
                        alts.push(self.list(&['|', ')']));
                    }
                    self.i = end + 1;
                    out.push(Node::Group(Kind::One, alts));
                    continue;
                }
                '{' => {
                    if let Some(end) = self.closing(self.i, '{', '}')
                        && let Some(node) = self.braces(end)
                    {
                        out.push(node);
                        self.i = end + 1;
                        continue;
                    }
                    lit(&mut out, ch);
                }
                '[' => {
                    if let Some(node) = self.class() {
                        out.push(node);
                        continue;
                    }
                    lit(&mut out, ch);
                }
                '?' => out.push(Node::Char(at_start)),
                '*' => {
                    let stars = self.c[self.i..].iter().take_while(|c| **c == '*').count();
                    let next = self.peek(stars);
                    let open = self.i == begin || prev == Some('/');
                    if stars > 1 && open && (next.is_none() || next == Some('/') || next.is_some_and(|c| stop.contains(&c))) {
                        self.i += stars;
                        // `**/**/` is the same as `**/`.
                        while self.src_at("/**") && matches!(self.peek(3), None | Some('/')) {
                            self.i += 3;
                        }
                        let slash_before = matches!(out.last(), Some(Node::Lit(s)) if s.ends_with('/'));
                        if slash_before && let Some(Node::Lit(s)) = out.last_mut() {
                            s.pop();
                            if s.is_empty() {
                                out.pop();
                            }
                        }
                        let slash_after = self.peek(0) == Some('/');
                        self.i += slash_after as usize;
                        out.push(match (slash_before, slash_after) {
                            (true, true) => Node::SlashGlobstarSlash,
                            (true, false) => Node::SlashGlobstar,
                            (false, true) => Node::GlobstarSlash,
                            (false, false) => Node::Globstar,
                        });
                        continue;
                    }
                    self.i += stars;
                    let after_dot = prev == Some('.') && matches!(out.last(), Some(Node::Lit(s)) if s == "." || s.ends_with("/."));
                    out.push(if after_dot { Node::AfterDot } else { Node::Star(at_start) });
                    continue;
                }
                ch => lit(&mut out, ch),
            }
            self.i += 1;
        }
        out
    }

    fn src_at(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(n, c)| self.peek(n) == Some(c))
    }

    /// `{a,b}` and `{1..3}`; anything else keeps its braces.
    fn braces(&mut self, end: usize) -> Option<Node> {
        let start = self.i;
        let inner: String = self.c[start + 1..end].iter().collect();
        self.i += 1;
        let mut alts = vec![self.list(&[',', '}'])];
        while self.peek(0) == Some(',') {
            self.i += 1;
            alts.push(self.list(&[',', '}']));
        }
        if alts.len() > 1 {
            return Some(Node::Group(Kind::One, alts));
        }
        self.i = start;
        let (a, b) = inner.split_once("..")?;
        let chars = |s: &str| s.chars().next().filter(|c| c.len_utf8() == s.len());
        if let (Ok(a), Ok(b)) = (a.parse::<i64>(), b.parse::<i64>()) {
            let (lo, hi) = (a.min(b), a.max(b));
            if hi - lo > 10_000 {
                return None;
            }
            return Some(Node::Group(Kind::One, (lo..=hi).map(|n| vec![Node::Lit(n.to_string())]).collect()));
        }
        let (a, b) = (chars(a)?, chars(b)?);
        Some(Node::Class { negated: false, ranges: vec![(a.min(b), a.max(b))], literal: String::new() })
    }
}

/// A compiled pattern.
#[derive(Debug, Clone)]
pub struct Pattern {
    nodes: Vec<Node>,
    dot: bool,
}

/// State of one match.
struct Matching {
    dot: bool,
    steps: Cell<usize>,
    depth: Cell<usize>,
    /// Places in the pattern and the path that cannot lead to a match; used once a match takes many steps.
    failed: RefCell<FxHashSet<(*const Node, usize)>>,
}

type Next<'a> = &'a dyn Fn(usize) -> bool;

impl Pattern {
    pub fn new(glob: &str, dot: bool) -> Pattern {
        let glob = glob.strip_prefix("./").unwrap_or(glob);
        let mut p = Parser { c: glob.chars().collect(), i: 0 };
        let never = || vec![Node::Class { negated: false, ranges: vec![], literal: String::new() }];
        if p.c.len() > MAX_PATTERN || nesting(&p.c) >= MAX_NESTING {
            return Pattern { nodes: never(), dot };
        }
        let nodes = p.list(&[]);
        debug_assert!(p.i >= p.c.len(), "{glob}");
        Pattern { nodes, dot }
    }

    pub fn matches(&self, path: &str) -> bool {
        // Cheap test on the fixed ends of the pattern.
        if let Some(Node::Lit(s)) = self.nodes.first()
            && !path.starts_with(s.as_str())
        {
            return false;
        }
        if let Some(Node::Lit(s)) = self.nodes.last()
            && !path.ends_with(s.as_str())
        {
            return false;
        }
        let trailing = matches!(self.nodes.last(), Some(Node::Star(_) | Node::AfterDot | Node::Class { .. }));
        let m = Matching { dot: self.dot, steps: Cell::new(0), depth: Cell::new(0), failed: Default::default() };
        m.run(&self.nodes, path, 0, &|i| i == path.len() || trailing && &path[i..] == "/")
    }
}

/// Deepest level of brackets.
fn nesting(c: &[char]) -> usize {
    let (mut depth, mut most) = (0usize, 0);
    for c in c {
        match c {
            '(' | '{' => depth += 1,
            ')' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        most = most.max(depth);
    }
    most
}

impl Matching {
    /// Whether `**` can start or continue at a segment beginning at `i`.
    fn segment_ok(&self, path: &str, i: usize) -> bool {
        let rest = &path[i..];
        if self.dot { !matches!(rest.split('/').next(), Some("." | "..")) } else { !rest.starts_with('.') }
    }

    /// Calls `next` for each position `**` can reach from `i`.
    fn globstar(&self, path: &str, i: usize, next: Next) -> bool {
        let b = path.as_bytes();
        if (i == 0 || b[i - 1] == b'/') && i < b.len() && !self.segment_ok(path, i) {
            return next(i);
        }
        let mut j = i;
        loop {
            if path.is_char_boundary(j) && next(j) {
                return true;
            }
            if j >= b.len() || b[j] == b'/' && !self.segment_ok(path, j + 1) {
                return false;
            }
            j += 1;
        }
    }

    /// Like `globstar`, but only stops where a segment starts.
    fn globstar_slash(&self, path: &str, i: usize, next: Next) -> bool {
        self.globstar(path, i, &|j| path.as_bytes().get(j) == Some(&b'/') && next(j + 1))
    }

    fn star(&self, path: &str, i: usize, next: Next) -> bool {
        let end = path[i..].find('/').map_or(path.len(), |n| i + n);
        (i..=end).any(|j| path.is_char_boundary(j) && next(j))
    }

    fn run(&self, nodes: &[Node], path: &str, i: usize, end: Next) -> bool {
        if nodes.is_empty() {
            return end(i);
        }
        let steps = self.steps.get() + 1;
        self.steps.set(steps);
        // What follows a node is always the same, so a place that failed once fails again.
        let place = (nodes.as_ptr(), i);
        if self.depth.get() > MAX_DEPTH || steps > 500 && self.failed.borrow().contains(&place) {
            return false;
        }
        self.depth.set(self.depth.get() + 1);
        let found = self.node(nodes, path, i, end);
        self.depth.set(self.depth.get() - 1);
        if !found && self.steps.get() > 500 {
            self.failed.borrow_mut().insert(place);
        }
        found
    }

    fn node(&self, nodes: &[Node], path: &str, i: usize, end: Next) -> bool {
        let Some((node, rest)) = nodes.split_first() else { return end(i) };
        let next = |j: usize| self.run(rest, path, j, end);
        let b = path.as_bytes();
        match node {
            Node::Lit(s) => path[i..].starts_with(s.as_str()) && next(i + s.len()),
            Node::Char(start) => match path[i..].chars().next() {
                None | Some('/') => false,
                Some('.') if *start && !self.dot => false,
                Some(c) => next(i + c.len_utf8()),
            },
            Node::Star(start) => {
                if *start && (i >= b.len() || !self.segment_ok(path, i) || b[i] == b'/') {
                    return false;
                }
                self.star(path, i, &next)
            }
            Node::AfterDot => i < b.len() && b[i] != b'/' && !(b[i] == b'.' && matches!(b.get(i + 1), None | Some(b'/'))) && self.star(path, i, &next),
            Node::Globstar => self.globstar(path, i, &next),
            Node::GlobstarSlash => next(i) || self.globstar_slash(path, i, &next),
            Node::SlashGlobstarSlash => b.get(i) == Some(&b'/') && (next(i + 1) || self.globstar_slash(path, i + 1, &next)),
            Node::SlashGlobstar => i == b.len() && next(i) || b.get(i) == Some(&b'/') && self.globstar(path, i + 1, &next),
            Node::Class { negated, ranges, literal } => {
                if !literal.is_empty() && path[i..].starts_with(literal.as_str()) && next(i + literal.len()) {
                    return true;
                }
                match path[i..].chars().next() {
                    None => false,
                    Some('/') if *negated => false,
                    Some(c) => ranges.iter().any(|(a, z)| *a <= c && c <= *z) != *negated && next(i + c.len_utf8()),
                }
            }
            Node::Group(kind, alts) => {
                if matches!(kind, Kind::Optional | Kind::Any) && next(i) {
                    return true;
                }
                self.repeat(alts, path, i, matches!(kind, Kind::Some | Kind::Any), &next)
            }
            Node::Not(alts, tail) => {
                let blocked = alts.iter().any(|a| {
                    self.run(a, path, i, &|j| match tail {
                        Some(t) if t.is_empty() => j == path.len(),
                        Some(t) => path[j..].starts_with(t.as_str()),
                        None => true,
                    })
                });
                !blocked && self.star(path, i, &next)
            }
        }
    }

    fn repeat(&self, alts: &[Vec<Node>], path: &str, i: usize, again: bool, next: Next) -> bool {
        alts.iter().any(|a| self.run(a, path, i, &|j| next(j) || again && j > i && self.repeat(alts, path, j, true, next)))
    }
}

// ---------------------------------------------------------------- pattern normalisation

fn is_global(glob: &str) -> bool {
    glob.trim_start_matches('!').starts_with("**")
}

/// `escapeGlobPath`
fn escape(path: &str) -> String {
    let mut out = String::new();
    let last = path.chars().count().saturating_sub(1);
    for (i, c) in path.chars().enumerate() {
        match c {
            '(' | ')' | '[' | '{' | '}' | '*' | '?' | '|' | '#' => out.extend(['[', c, ']']),
            '\\' => out += "[\\\\]",
            '!' if i == 0 => out += "@(!)",
            c if c.is_whitespace() && (i == 0 || i == last) => out.extend(['[', c, ']']),
            c => out.push(c),
        }
    }
    out
}

pub fn in_folder(folder: &str, glob: &str) -> String {
    if folder.is_empty() {
        return glob.to_owned();
    }
    let glob = glob.strip_prefix("./").or_else(|| glob.strip_prefix('/')).unwrap_or(glob);
    format!("{}/{glob}", escape(folder.strip_suffix('/').unwrap_or(folder)))
}

fn split_at(parts: &[&str], s: usize) -> (Option<String>, String) {
    let path = (s > 0).then(|| parts[..s].join("/") + "/");
    let mut glob = parts[s..].join("/");
    if path.is_some() {
        glob.insert(0, '/');
    }
    if glob.starts_with("/**") {
        glob.remove(0);
    }
    (path, glob)
}

fn glob_part(p: &str) -> bool {
    p != CWD && p.contains(['*', '?', '{', '}', '[', ']'])
}

fn split_glob(glob: &str) -> (Option<String>, String) {
    let parts: Vec<&str> = glob.split('/').collect();
    split_at(&parts, parts.iter().position(|p| glob_part(p)).unwrap_or(parts.len() - 1))
}

fn split_glob_rel(glob: &str) -> (Option<String>, String) {
    let parts: Vec<&str> = glob.split('/').collect();
    let Some(last) = parts.iter().rposition(|p| *p == "." || *p == "..") else { return (None, glob.to_owned()) };
    split_at(&parts, parts.iter().position(|p| glob_part(p)).map_or(last + 1, |f| f.min(last + 1)))
}

#[derive(Clone, Debug)]
pub struct Rooted {
    pub glob: String,
    pub root: String,
    pub global: bool,
}

fn place_cwd(mut g: Rooted) -> Rooted {
    if let Some(rest) = g.glob.strip_prefix(CWD) {
        g.glob = rest.to_owned();
        g.root = CWD.to_owned();
    }
    g
}

/// `fileOrGlobToGlob` for text.
pub fn from_text(glob: &str, root: &str) -> Rooted {
    let glob = &*paths::slashes(glob);
    let global = is_global(glob);
    let (path, rest) = if paths::is_absolute(glob) { split_glob(glob) } else { split_glob_rel(glob) };
    place_cwd(Rooted { glob: rest, root: dir(path.as_deref().unwrap_or("./"), root), global })
}

/// `fileOrGlobToGlob` for a glob from a configuration file.
pub fn from_def(def: &GlobDef, root: &str) -> Rooted {
    let global = is_global(&def.glob);
    let base = def.root.as_deref().unwrap_or(root);
    if base.starts_with(CWD) {
        let (path, glob) = split_glob_rel(&def.glob);
        let root = path.map_or(base.to_owned(), |p| format!("{base}/{p}"));
        return place_cwd(Rooted { glob, root, global });
    }
    let base = dir(base, root);
    let (path, mut glob) = split_glob_rel(&def.glob);
    let mut new_root = base.clone();
    if let Some(path) = path {
        new_root = dir(&if path.starts_with('/') { format!(".{path}") } else { path }, &base);
    }
    let rel = relative(&base, &new_root);
    if is_nested(&rel) {
        glob = format!("{rel}{glob}");
        new_root = base;
    }
    place_cwd(Rooted { glob, root: new_root, global })
}

fn trim_glob(glob: &str) -> String {
    let mut end = glob.len();
    let mut prev_space = true;
    for (i, c) in glob.char_indices() {
        if c == '#' && prev_space {
            end = i;
            break;
        }
        prev_space = c.is_whitespace();
    }
    let glob = glob[..end].trim_start();
    let cut = glob.trim_end_matches([' ', '\t', '\n', '\r']);
    if cut.ends_with('\\') && cut.len() < glob.len() { glob[..=cut.len()].to_owned() } else { cut.to_owned() }
}

fn expand(pattern: &str, nested: bool, extend: bool) -> Vec<String> {
    let mut p = pattern;
    while let Some(rest) = p.strip_prefix("!!") {
        p = rest;
    }
    let (prefix, p) = p.strip_prefix('!').map_or(("", p), |r| ("!", r));
    let list = if !nested {
        let p = p.strip_prefix('/').unwrap_or(p);
        vec![if p.ends_with('/') { format!("{p}**/*") } else { p.to_owned() }]
    } else if !p.contains('/') {
        match (p, extend) {
            ("**", _) => vec!["**".to_owned()],
            (_, true) => vec![format!("**/{p}"), format!("**/{p}/**")],
            (_, false) => vec![format!("**/{p}")],
        }
    } else {
        let lead = p.starts_with('/');
        let p = p.strip_prefix('/').unwrap_or(p);
        if let Some(body) = p.strip_suffix('/') {
            vec![if lead || body.contains('/') { format!("{p}**/*") } else { format!("**/{p}**/*") }]
        } else if p.ends_with("**") {
            vec![if extend || !p.ends_with("/**") { p.to_owned() } else { format!("{p}/*") }]
        } else if extend {
            vec![p.to_owned(), format!("{p}/**")]
        } else {
            vec![p.to_owned()]
        }
    };
    list.into_iter().map(|g| format!("{prefix}{g}")).collect()
}

/// Moves a pattern to another root folder when one contains the other.
fn to_root(g: &Rooted, root: &str) -> Option<String> {
    if g.root == root {
        return Some(g.glob.clone());
    }
    if g.global {
        return Some(g.glob.clone());
    }
    let to_glob = relative(root, &g.root);
    let to_root = relative(&g.root, root);
    let (neg, glob) = g.glob.strip_prefix('!').map_or(("", g.glob.as_str()), |r| ("!", r));
    if is_nested(&to_glob) {
        return Some(format!("{neg}{}", in_folder(&to_glob, glob)));
    }
    is_nested(&to_root).then(|| format!("{neg}{}", rebase(glob, &to_glob, &to_root)))
}

fn rebase(glob: &str, root_to_glob: &str, glob_to_root: &str) -> String {
    let slash = |s: &str| if s.ends_with('/') { s.to_owned() } else { format!("{s}/") };
    if glob.starts_with("**") {
        return glob.to_owned();
    }
    let (up, down) = (slash(root_to_glob), slash(glob_to_root));
    if let Some(rest) = glob.strip_prefix(&escape(&down)) {
        return rest.to_owned();
    }
    let keep = || format!("{up}{}", glob.strip_prefix('/').unwrap_or(glob));
    let parts: Vec<&str> = glob.split('/').collect();
    for (i, seg) in down.split('/').enumerate() {
        let Some(part) = parts.get(i) else { break };
        if seg.is_empty() || *part == "**" {
            return parts[i..].join("/");
        }
        if escape(seg) != *part && *part != "*" {
            break;
        }
    }
    keep()
}

// ---------------------------------------------------------------- matcher

struct Rule {
    /// Number of the glob it comes from.
    index: usize,
    root: String,
    raw: (String, String),
    global: bool,
    negative: bool,
    /// Matching one child of a folder means matching everything below it.
    whole_folder: bool,
    pattern: Pattern,
}

pub struct Matcher {
    rules: Vec<Rule>,
    /// Patterns relative to the root of the matcher.
    pub to_root: Vec<String>,
    dot: bool,
}

pub struct Options<'a> {
    pub root: &'a str,
    pub cwd: &'a str,
    pub dot: bool,
    pub nested: bool,
    pub extend: bool,
}

impl Matcher {
    pub fn new(globs: &[Rooted], o: &Options) -> Matcher {
        let root = dir(o.root, o.cwd);
        let mut rules = vec![];
        let mut rooted = vec![];
        for (index, g) in globs.iter().enumerate() {
            let mut glob = trim_glob(&g.glob);
            let mut base = g.root.clone();
            if let Some(rest) = glob.strip_prefix(CWD) {
                glob = rest.to_owned();
                base = CWD.to_owned();
            }
            if let Some(rest) = base.strip_prefix(CWD) {
                base = dir(&format!("./{}", rest.trim_start_matches('/')), o.cwd);
            }
            let base = dir(&base, &root);
            for pattern in expand(&glob, o.nested, o.extend) {
                let r = Rooted { glob: pattern, root: base.clone(), global: g.global };
                rooted.extend(to_root(&r, &root));
                if r.glob.is_empty() || r.glob.starts_with('#') {
                    continue;
                }
                let body = r.glob.strip_prefix('!').unwrap_or(&r.glob);
                rules.push(Rule {
                    index,
                    root: r.root,
                    raw: (g.glob.clone(), g.root.clone()),
                    global: r.global,
                    negative: r.glob.starts_with('!'),
                    whole_folder: (body.ends_with("/**") || body.ends_with("/**/*") || body == "**") && !body.contains(['(', '[', '?']),
                    pattern: Pattern::new(body, o.dot),
                });
            }
        }
        Matcher { rules, to_root: rooted, dot: o.dot }
    }

    /// Exclude-mode matcher for globs from settings.
    pub fn excluding(globs: &[GlobDef], root: &str, cwd: &str, extend: bool) -> Matcher {
        let list: Vec<Rooted> = globs
            .iter()
            .map(|g| Rooted { global: is_global(&trim_glob(&g.glob)), glob: g.glob.clone(), root: g.root.clone().unwrap_or_else(|| root.to_owned()) })
            .collect();
        Matcher::new(&list, &Options { root, cwd, dot: true, nested: true, extend })
    }

    fn last_match(&self, path: &str) -> Option<usize> {
        let from_top = path.strip_prefix('/').unwrap_or(path);
        let mut last: Option<usize> = None;
        for (i, r) in self.rules.iter().enumerate() {
            let rel = Cell::new(None);
            let nested = || {
                let v = path.strip_prefix(r.root.as_str());
                rel.set(v);
                v
            };
            let hit = if r.global {
                r.pattern.matches(from_top) || !self.dot && nested().is_some_and(|p| r.pattern.matches(p))
            } else {
                nested().is_some_and(|p| r.pattern.matches(p))
            };
            if hit && last.is_none_or(|l| self.rules[l].raw != r.raw) {
                last = Some(i);
            }
        }
        last
    }

    /// Number of the glob that excludes a path.
    pub fn culprit(&self, path: &str) -> Option<usize> {
        self.last_match(path).filter(|i| !self.rules[*i].negative).map(|i| self.rules[i].index)
    }

    pub fn matches(&self, path: &str) -> bool {
        self.last_match(path).is_some_and(|i| !self.rules[i].negative)
    }

    /// True when every file below the folder matches.
    pub fn matches_folder(&self, folder: &str) -> bool {
        let probe = format!("{}/\u{1}\u{1}\u{1}", folder.trim_end_matches('/'));
        self.last_match(&probe).is_some_and(|i| {
            let r = &self.rules[i];
            !r.negative && r.whole_folder && !self.rules[i..].iter().any(|r| r.negative)
        })
    }
}

/// Finds which folders can hold files matching an include pattern.
pub struct Partial(Vec<Vec<Pattern>>, Vec<Vec<bool>>);

impl Partial {
    pub fn new(globs: &[String], dot: bool) -> Partial {
        let split = |g: &String| -> Vec<String> {
            let (mut out, mut depth, mut cur) = (vec![], 0i32, String::new());
            for c in g.chars() {
                match c {
                    '(' | '{' | '[' => depth += 1,
                    ')' | '}' | ']' => depth -= 1,
                    '/' if depth <= 0 => {
                        out.push(std::mem::take(&mut cur));
                        continue;
                    }
                    _ => {}
                }
                cur.push(c);
            }
            out.push(cur);
            out
        };
        let parts: Vec<Vec<String>> = globs.iter().map(split).collect();
        let any = parts.iter().map(|p| p.iter().map(|s| s == "**" || s.contains('/')).collect()).collect();
        Partial(parts.iter().map(|p| p.iter().map(|s| Pattern::new(s, dot)).collect()).collect(), any)
    }

    pub fn may_contain(&self, folder: &str) -> bool {
        let segments: Vec<&str> = folder.split('/').collect();
        self.0.iter().zip(&self.1).any(|(parts, any)| {
            for (i, seg) in segments.iter().enumerate() {
                let Some(p) = parts.get(i) else { return false };
                if !p.matches(seg) {
                    return any[i] && parts[i].nodes.len() != 1;
                }
                if any[i] {
                    return true;
                }
            }
            true
        })
    }
}

/// Leading part of a glob that has no wildcard.
pub fn fixed_base(glob: &str) -> String {
    let parts: Vec<&str> = glob.split('/').collect();
    let n = parts.iter().position(|p| p.contains(['*', '?', '{', '}', '[', ']', '(', ')', '!', '+', '@', '\\'])).unwrap_or(parts.len());
    parts[..n].join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picomatch_syntax() {
        let cases = [
            ("*.js", "a.js", true),
            ("*.js", ".a.js", false),
            ("*.js", "x/a.js", false),
            ("**/*.js", "a.js", true),
            ("**/*.js", "x/y/a.js", true),
            ("**/*.js", "x/.y/a.js", false),
            ("a/**", "a", true),
            ("a/**", "a/b/c", true),
            ("a/**/b", "a/b", true),
            ("a/**/b", "a/x/y/b", true),
            ("a/**/b", "ab", false),
            ("{a,b}/*.{ts,js}", "b/x.ts", true),
            ("f{1..3}", "f2", true),
            ("[a-c]x", "bx", true),
            ("[!a-c]x", "bx", false),
            ("!(a|b)", "a", false),
            ("!(a|b)", "ab", true),
            ("*.!(js)", "a.ts", true),
            ("+(ab)c", "ababc", true),
            ("@(a|b)?(c)", "bc", true),
            ("a?c", "abc", true),
            (".*", ".git", true),
            ("[(]x[)]", "(x)", true),
        ];
        for (glob, path, want) in cases {
            assert_eq!(Pattern::new(glob, false).matches(path), want, "{glob} {path}");
        }
        assert!(Pattern::new("**/*.js", true).matches("x/.y/a.js"));
    }

    #[test]
    fn exclude_rules() {
        let m = |globs: &[&str], path: &str| {
            let defs: Vec<GlobDef> = globs.iter().map(|g| GlobDef { glob: g.to_string(), root: Some("/p".into()), source: None }).collect();
            Matcher::excluding(&defs, "/p", "/p", true).matches(path)
        };
        assert!(m(&["examples.ts"], "/p/a/examples.ts/b.ts"));
        assert!(m(&["/src"], "/p/src/a.ts"));
        assert!(!m(&["/src"], "/p/a/src/b.ts"));
        assert!(!m(&["src/"], "/p/src"));
        assert!(m(&["src/"], "/p/x/src/b.ts"));
        assert!(m(&["*.gitignore"], "/p/.gitignore"));
        assert!(m(&["*.json"], "/p/.vscode/settings.json"));
        assert!(!m(&["*.md", "!README.md"], "/p/README.md"));
        assert!(!m(&["a.ts"], "/other/a.ts"));
    }

    #[test]
    fn rooting() {
        assert_eq!(from_text("./**", "/p").glob, "**");
        let g = from_text("/p/src/*.js", "/p");
        assert_eq!((g.root.as_str(), g.glob.as_str()), ("/p/src/", "/*.js"));
        assert_eq!(to_root(&Rooted { glob: "*.js".into(), root: "/p/src/".into(), global: false }, "/p/").unwrap(), "src/*.js");
        assert_eq!(relative("/a/b/", "/a/c/d"), "../c/d");
    }
}
