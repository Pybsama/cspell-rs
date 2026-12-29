//! Compiled dictionaries: the text formats `TrieXv1` to `TrieXv4` (`.trie`) and the binary format (`.btrie`).
use rustc_hash::{FxHashMap, FxHashSet};

const NONE: u32 = u32::MAX;
const EOW: u32 = 1 << 31;
/// Longest word that is listed, guards against files with loops.
const MAX_WORD: usize = 1000;

type Result<T> = std::result::Result<T, String>;

/// Node 0 is the root. `nodes[n]` holds the first edge of a node and its end-of-word flag.
pub struct Trie {
    nodes: Vec<u32>,
    edges: Vec<(char, u32)>,
    /// Nodes reached with `~`, `+`, `~+`, `!` and `:`.
    loose: Option<u32>,
    part: Option<u32>,
    loose_part: Option<u32>,
    forbidden: Option<u32>,
    suggest: Option<u32>,
}

/// Nodes while a file is read. Edges of a node form a linked list.
struct Builder {
    first: Vec<u32>,
    eow: Vec<bool>,
    edges: Vec<(char, u32, u32)>,
}

impl Builder {
    fn new() -> Self {
        Self { first: vec![], eow: vec![], edges: vec![] }
    }

    fn node(&mut self, eow: bool) -> u32 {
        self.first.push(NONE);
        self.eow.push(eow);
        self.first.len() as u32 - 1
    }

    fn edge(&self, node: u32, c: char) -> Option<u32> {
        let mut e = self.first[node as usize];
        while e != NONE {
            if self.edges[e as usize].0 == c {
                return Some(e);
            }
            e = self.edges[e as usize].2;
        }
        None
    }

    /// Points `c` of `node` to `to` and returns the edge.
    fn set(&mut self, node: u32, c: char, to: u32) -> u32 {
        if let Some(e) = self.edge(node, c) {
            self.edges[e as usize].1 = to;
            return e;
        }
        self.edges.push((c, to, self.first[node as usize]));
        let e = self.edges.len() as u32 - 1;
        self.first[node as usize] = e;
        e
    }

    fn copy(&mut self, node: u32) -> u32 {
        let new = self.node(self.eow[node as usize]);
        let mut e = self.first[node as usize];
        while e != NONE {
            let (c, to, next) = self.edges[e as usize];
            self.edges.push((c, to, self.first[new as usize]));
            self.first[new as usize] = self.edges.len() as u32 - 1;
            e = next;
        }
        new
    }

    /// Edges to `NONE` are dropped.
    fn build(self, root: u32) -> Trie {
        let swap = |n: u32| if n == root { 0 } else if n == 0 { root } else { n };
        let mut nodes = Vec::with_capacity(self.first.len() + 1);
        let mut edges = Vec::with_capacity(self.edges.len());
        for n in 0..self.first.len() as u32 {
            let n = swap(n) as usize;
            let start = edges.len();
            nodes.push(start as u32 | if self.eow[n] { EOW } else { 0 });
            let mut e = self.first[n];
            while e != NONE {
                let (c, to, next) = self.edges[e as usize];
                if to != NONE {
                    edges.push((c, swap(to)));
                }
                e = next;
            }
            edges[start..].sort_unstable_by_key(|e| e.0);
        }
        nodes.push(edges.len() as u32);
        let mut t = Trie { nodes, edges, loose: None, part: None, loose_part: None, forbidden: None, suggest: None };
        t.loose = t.get(0, '~');
        t.part = t.get(0, '+');
        t.loose_part = t.loose.and_then(|n| t.get(n, '+'));
        t.forbidden = t.get(0, '!');
        t.suggest = t.get(0, ':');
        t
    }
}

impl Trie {
    pub fn from_words<'a>(words: impl Iterator<Item = &'a str>) -> Trie {
        let mut b = Builder::new();
        b.node(false);
        for w in words {
            let mut at = 0;
            for c in w.chars() {
                at = match b.edge(at, c) {
                    Some(e) => b.edges[e as usize].1,
                    None => {
                        let n = b.node(false);
                        b.set(at, c, n);
                        n
                    }
                };
            }
            b.eow[at as usize] = true;
        }
        b.build(0)
    }

    /// Like `from_words` for sorted words; equal endings share their nodes.
    pub fn from_sorted<'a>(words: impl Iterator<Item = &'a str>) -> Trie {
        #[derive(Default)]
        struct Open {
            eow: bool,
            edges: Vec<(char, u32)>,
        }
        let mut b = Builder::new();
        b.node(false);
        let mut known: FxHashMap<(bool, Vec<(char, u32)>), u32> = FxHashMap::default();
        let mut open = vec![Open::default()];
        let mut path: Vec<char> = vec![];
        let mut close = |open: &mut Vec<Open>, path: &mut Vec<char>, to: usize, b: &mut Builder| {
            while path.len() > to {
                let Open { eow, edges } = open.pop().unwrap();
                let id = *known.entry((eow, edges)).or_insert_with_key(|(eow, edges)| {
                    let n = b.node(*eow);
                    for (c, to) in edges {
                        b.edges.push((*c, *to, b.first[n as usize]));
                        b.first[n as usize] = b.edges.len() as u32 - 1;
                    }
                    n
                });
                open.last_mut().unwrap().edges.push((path.pop().unwrap(), id));
            }
        };
        for w in words {
            let same = w.chars().zip(&path).take_while(|(a, b)| a == *b).count();
            close(&mut open, &mut path, same, &mut b);
            for c in w.chars().skip(same) {
                path.push(c);
                open.push(Open::default());
            }
            open.last_mut().unwrap().eow = true;
        }
        close(&mut open, &mut path, 0, &mut b);
        for (c, to) in std::mem::take(&mut open[0].edges) {
            b.set(0, c, to);
        }
        b.build(0)
    }

    pub fn decode(bytes: &[u8]) -> Result<Trie> {
        if bytes.starts_with(b"TrieBlob") {
            return binary(bytes).unwrap_or_else(|| Err("Invalid TrieBlob".to_owned()));
        }
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let (version, radix, data) = header(text)?;
        match version {
            1 => lines_v1(text, radix),
            2 => lines_v2(data, radix),
            3 => stream_v3(data, radix),
            _ => stream_v4(data, radix),
        }
    }

    pub fn eow(&self, node: u32) -> bool {
        self.nodes[node as usize] & EOW != 0
    }

    pub fn children(&self, node: u32) -> &[(char, u32)] {
        let at = |n: usize| (self.nodes[n] & !EOW) as usize;
        &self.edges[at(node as usize)..at(node as usize + 1)]
    }

    pub fn get(&self, node: u32, c: char) -> Option<u32> {
        let list = self.children(node);
        if list.len() <= 8 {
            return list.iter().find(|e| e.0 == c).map(|e| e.1);
        }
        list.binary_search_by_key(&c, |e| e.0).ok().map(|i| list[i].1)
    }

    fn walk(&self, node: Option<u32>, text: &str) -> Option<u32> {
        text.chars().try_fold(node?, |n, c| self.get(n, c))
    }

    fn has_at(&self, node: Option<u32>, word: &str) -> bool {
        self.walk(node, word).is_some_and(|n| self.eow(n))
    }

    pub fn has(&self, word: &str, ignore_case: bool) -> bool {
        self.has_at(Some(0), word) || ignore_case && self.has_at(self.loose, word)
    }

    pub fn is_forbidden(&self, word: &str) -> bool {
        self.has_at(self.forbidden, word)
    }

    /// Nodes of the words without case and accents, and of the compound parts.
    pub fn loose(&self) -> Option<u32> {
        self.loose
    }

    pub fn part(&self) -> Option<u32> {
        self.part
    }

    pub fn loose_part(&self) -> Option<u32> {
        self.loose_part
    }

    pub fn has_compound(&self) -> bool {
        self.part.is_some()
    }

    /// Words made of parts marked with `+`, such as `abc+` and `+def`.
    /// The result says whether the word is forbidden: words found without case or accents have their own list.
    pub fn compound(&self, word: &str, ignore_case: bool, is_lower: bool, check_single: bool) -> Option<bool> {
        let first = [Some(0), self.loose.filter(|_| ignore_case && is_lower)];
        let next = [self.part, self.loose_part.filter(|_| ignore_case)];
        let (exact, single) = self.parts(word, first, next, &|n, _, _| self.get(n, '+').is_some(), &|n, _| self.eow(n))?;
        Some(if single && !check_single {
            false
        } else if exact { self.is_forbidden(word) } else { self.has_at(self.loose.and_then(|n| self.get(n, '!')), word) })
    }

    /// `allowCompoundWords`: any words of at least three letters.
    pub fn legacy_compound(&self, word: &str, ignore_case: bool) -> bool {
        const MIN: usize = 3;
        let roots = [Some(0), self.loose.filter(|_| ignore_case)];
        self.parts(word, roots, roots, &|n, len, left| len >= MIN && left >= MIN && self.eow(n), &|n, len| len >= MIN && self.eow(n)).is_some()
    }

    /// Splits a word into parts, longest first like cspell. The second root ignores case and accents.
    /// Returns whether only the first root was needed, and whether the word is a single part.
    fn parts(&self, word: &str, first: [Option<u32>; 2], next: [Option<u32>; 2], can_split: &dyn Fn(u32, usize, usize) -> bool, can_end: &dyn Fn(u32, usize) -> bool) -> Option<(bool, bool)> {
        let chars: Vec<char> = word.chars().collect();
        let mut seen = vec![[false; 2]; chars.len() + 1];
        let mut stack = vec![(0, 1, true), (0, 0, true)];
        while let Some((from, root, exact)) = stack.pop() {
            if std::mem::replace(&mut seen[from][root], true) {
                continue;
            }
            let Some(mut node) = (if from == 0 { first } else { next })[root] else { continue };
            let exact = exact && root == 0;
            for at in from..chars.len() {
                let Some(n) = self.get(node, chars[at]) else { break };
                node = n;
                let (len, left) = (at + 1 - from, chars.len() - at - 1);
                if left == 0 {
                    if can_end(node, len) {
                        return Some((exact, from == 0));
                    }
                } else if can_split(node, len, left) {
                    stack.extend([(at + 1, 1, exact), (at + 1, 0, exact)]);
                }
            }
        }
        None
    }

    /// First spelling of the word that is in the dictionary, following letters and replacements side by side.
    pub fn replacement<'a>(&self, word: &str, map: &[(&'a str, &'a str)], ignore_case: bool, legacy: bool) -> Option<String> {
        struct Step<'a> {
            pos: usize,
            node: u32,
            len: usize,
            pending: &'a str,
            text: Option<char>,
            prev: usize,
        }
        let min = if legacy { 3 } else { 1 };
        let loose = self.loose.filter(|_| ignore_case);
        let roots = if legacy { [loose, Some(0)] } else { [self.loose_part.filter(|_| ignore_case), self.part] };
        let mut steps: Vec<Step<'a>> = vec![];
        let mut stack: Vec<usize> = vec![];
        let mut seen = FxHashSet::default();
        for node in [loose, Some(0)].into_iter().flatten() {
            stack.push(steps.len());
            steps.push(Step { pos: 0, node, len: 0, pending: "", text: None, prev: usize::MAX });
        }
        while let Some(i) = stack.pop() {
            let Step { pos, node, len, pending, .. } = steps[i];
            let end = pos == word.len() && pending.is_empty();
            if end && len >= min && self.eow(node) {
                let mut out = vec![];
                let mut at = i;
                while at != usize::MAX {
                    out.extend(steps[at].text);
                    at = steps[at].prev;
                }
                return Some(out.into_iter().rev().collect());
            }
            if pending.is_empty() && !seen.insert((pos, len, node)) {
                continue;
            }
            let mut push = |s: Step<'a>| {
                stack.push(steps.len());
                steps.push(s);
            };
            if !end && len >= min && if legacy { self.eow(node) } else { self.get(node, '+').is_some() } {
                for root in roots.into_iter().flatten() {
                    push(Step { pos, node: root, len: 0, pending, text: None, prev: i });
                }
            }
            let (c, pos, pending) = match pending.chars().next() {
                Some(c) => (c, pos, &pending[c.len_utf8()..]),
                None if end => continue,
                None => {
                    // Shorter matches come first in cspell, so they are pushed last.
                    let mut found: Vec<_> = map.iter().filter(|(from, _)| word[pos..].starts_with(from)).collect();
                    found.sort_by_key(|(from, _)| from.len());
                    for (from, to) in found.into_iter().rev() {
                        push(Step { pos: pos + from.len(), node, len, pending: to, text: None, prev: i });
                    }
                    let c = word[pos..].chars().next().unwrap();
                    (c, pos + c.len_utf8(), "")
                }
            };
            if let Some(n) = self.get(node, c) {
                push(Step { pos, node: n, len: (len + 1).min(min), pending, text: Some(c), prev: i });
            }
        }
        None
    }

    /// Suggestions stored as `:word:fix` or `:word:1:fix`.
    pub fn suggestions(&self, word: &str) -> Vec<String> {
        let start = self.walk(self.suggest, word).and_then(|n| self.get(n, ':'));
        let mut out = vec![];
        if let Some(n) = start {
            self.list(n, &mut String::new(), &mut out, &mut 10_000);
        }
        out.iter()
            .map(|s| match s.split_once(':') {
                Some((n, rest)) if (1..=2).contains(&n.len()) && n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => rest.to_owned(),
                _ => s.clone(),
            })
            .collect()
    }

    /// All words. Fails beyond a limit, as a small file can stand for any number of words.
    pub fn words(&self) -> Result<Vec<String>> {
        let (mut out, mut steps) = (vec![], 5_000_000);
        self.list(0, &mut String::new(), &mut out, &mut steps);
        if steps == 0 { Err("Too many words".to_owned()) } else { Ok(out) }
    }

    fn list(&self, node: u32, word: &mut String, out: &mut Vec<String>, steps: &mut usize) {
        if *steps == 0 {
            return;
        }
        *steps -= 1;
        if self.eow(node) {
            out.push(word.clone());
        }
        if word.len() > MAX_WORD {
            return;
        }
        for (c, n) in self.children(node) {
            word.push(*c);
            self.list(*n, word, out, steps);
            word.pop();
        }
    }

    /// Prefixes of up to five UTF-16 units, the size cspell sorts dictionaries by.
    pub fn size(&self) -> usize {
        fn count(t: &Trie, node: u32, len: usize, known: &mut FxHashMap<(u32, usize), usize>) -> usize {
            if let Some(n) = known.get(&(node, len)) {
                return *n;
            }
            let n = t.children(node).iter().fold(0usize, |sum, (c, n)| {
                let len = len + c.len_utf16();
                sum.saturating_add(1).saturating_add(if len < 5 { count(t, *n, len, known) } else { 0 })
            });
            known.insert((node, len), n);
            n
        }
        count(self, 0, 0, &mut FxHashMap::default())
    }
}

/// Version, number base and the text after `__DATA__`.
fn header(text: &str) -> Result<(u32, u32, &str)> {
    let unknown = || "Unknown file format".to_owned();
    let mut rows = vec![];
    let mut has_data = false;
    let mut rest = text;
    while !rest.is_empty() {
        let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = tail;
        let line = line.trim();
        if line == "__DATA__" || line == "*" {
            has_data = line != "*";
            break;
        }
        if !line.is_empty() && !line.starts_with('#') {
            rows.push(line);
        }
    }
    let digits = |s: &str| s.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok();
    let version = rows.iter().find_map(|r| digits(r.strip_prefix("TrieXv")?)).ok_or_else(unknown)?;
    if version > 4 {
        return Err(format!("Unsupported version: {version}"));
    }
    let first = rows.first().copied().unwrap_or("");
    let named = first == format!("TrieXv{version}") || version == 4 && first == "TrieXv3";
    let radix = rows.get(1).and_then(|r| r.strip_prefix("base=")?.parse().ok()).filter(|r| (2..=36).contains(r));
    match radix {
        Some(radix) if named && version > 0 && (has_data || version != 3) => Ok((version, radix, rest)),
        _ => Err(unknown()),
    }
}

fn number(text: &str, radix: u32) -> Option<usize> {
    usize::from_str_radix(text, radix).ok()
}

/// One node per line, `*` marks a word, then `letter + line number` separated by commas.
/// The first line with only `*` starts the data and is node 0.
fn lines_v1(text: &str, radix: u32) -> Result<Trie> {
    let mut b = Builder::new();
    let mut root = b.node(true);
    for line in text.lines().skip_while(|l| l.trim() != "*").skip(1).filter(|l| !l.is_empty()) {
        let (word, line) = line.strip_prefix('*').map_or((false, line), |l| (true, l));
        let mut parts = vec![String::new()];
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => parts.last_mut().unwrap().extend(chars.next()),
                ',' => parts.push(String::new()),
                c => parts.last_mut().unwrap().push(c),
            }
        }
        root = b.node(word);
        for p in parts {
            let Some(c) = p.chars().next() else { continue };
            let to = &p[c.len_utf8()..];
            if let Some(n) = number(if to.is_empty() { "0" } else { to }, radix).filter(|n| *n < root as usize) {
                b.set(root, c, n as u32);
            }
        }
    }
    Ok(b.build(root))
}

/// One node per line: its letter, `*` for a word, then the line numbers of its children.
fn lines_v2(data: &str, radix: u32) -> Result<Trie> {
    let mut b = Builder::new();
    let mut letters = vec![];
    for line in data.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).filter(|l| !l.is_empty()) {
        let letter = line.chars().next().unwrap();
        let rest = &line[letter.len_utf8()..];
        let (word, refs) = rest.strip_prefix('*').map_or((false, rest), |r| (true, r));
        let node = b.node(word);
        for n in refs.split(',').filter_map(|r| number(r, radix)).filter(|n| *n < letters.len()) {
            b.set(node, letters[n], n as u32);
        }
        letters.push(letter);
    }
    if letters.is_empty() {
        b.node(false);
    }
    let root = b.first.len() as u32 - 1;
    Ok(b.build(root))
}

fn unescape(c: char) -> char {
    match c {
        'n' => '\n',
        'r' => '\r',
        c => c,
    }
}

/// A stream of letters with `$` for a word, `<` to go back and `#n;` to reuse a node.
fn stream_v3(data: &str, radix: u32) -> Result<Trie> {
    let broken = || "Assert Failed".to_owned();
    let mut b = Builder::new();
    b.node(false);
    b.node(true);
    let mut frozen = vec![false, true];
    // Node numbers used by references, in order of their first letter.
    let mut refs = vec![0u32, 1];
    // The edge that led to each open node, and its owner.
    let mut stack: Vec<(u32, u32)> = vec![(0, NONE)];
    // `NONE` is a node without letters yet.
    let mut at = 0;
    let mut back = false;
    let mut chars = data.chars();
    while let Some(c) = chars.next() {
        let mut steps = 0;
        let mut letter = None;
        match c {
            '2'..='9' if back => steps = c as usize - '1' as usize,
            '<' => steps = 1,
            '\n' | '\r' => {
                back = false;
                continue;
            }
            '$' => {
                match at {
                    NONE => b.edges[stack.last().unwrap().1 as usize].1 = 1,
                    n => b.eow[n as usize] = true,
                }
                steps = 1;
            }
            '#' => {
                let text: String = chars.by_ref().take_while(|c| *c != ';').collect();
                let to = number(&text, radix).and_then(|n| refs.get(n + 1).copied()).filter(|_| at == NONE).ok_or_else(broken)?;
                frozen[to as usize] = true;
                let (node, edge) = *stack.last().unwrap();
                b.edges[edge as usize].1 = to;
                at = node;
                back = false;
                continue;
            }
            '\\' => match chars.next() {
                Some('\\') => letter = chars.next().map(unescape),
                c => letter = c,
            },
            c => letter = Some(c),
        }
        if steps > 0 {
            if steps >= stack.len() {
                return Err(broken());
            }
            stack.truncate(stack.len() - steps + 1);
            at = stack.pop().unwrap().0;
            back = true;
            continue;
        }
        back = false;
        let Some(letter) = letter else { break };
        if at == NONE || frozen[at as usize] {
            let new = if at == NONE { b.node(false) } else { b.copy(at) };
            frozen.push(false);
            if at == NONE {
                refs.push(new);
            }
            let edge = stack.last().unwrap().1;
            if edge != NONE {
                b.edges[edge as usize].1 = new;
            }
            at = new;
        }
        let (edge, to) = match b.edge(at, letter) {
            Some(e) => (e, b.edges[e as usize].1),
            None => (b.set(at, letter, NONE), NONE),
        };
        stack.push((at, edge));
        at = to;
    }
    Ok(b.build(0))
}

/// Like version 3, plus an index of references (`@n`), comments and optional `;`.
fn stream_v4(data: &str, radix: u32) -> Result<Trie> {
    let broken = || "Assert Failed".to_owned();
    let mut b = Builder::new();
    let root = b.node(false);
    let end = b.node(true);
    let mut index: Vec<Option<usize>> = vec![];
    let mut data = data;
    if let Some(list) = data.trim_start_matches([' ', '\r', '\n', '\t']).strip_prefix('[') {
        let (list, rest) = list.split_once(']').ok_or_else(broken)?;
        let list: String = list.chars().filter(|c| !c.is_whitespace()).collect();
        index = list.split(',').map(|n| number(n, radix)).collect();
        data = rest;
    }
    let mut nodes = vec![root];
    let mut stack: Vec<(u32, char)> = vec![(root, ' ')];
    let mut back = false;
    let mut chars = data.chars().peekable();
    while let Some(c) = chars.next() {
        let mut steps = 0;
        let mut letter = None;
        match c {
            '2'..='9' if back => steps = c as usize - '1' as usize,
            '<' => steps = 1,
            '\n' | '\r' => {
                back = false;
                continue;
            }
            '$' => {
                let (node, c) = *stack.last().unwrap();
                b.eow[node as usize] = true;
                if b.first[node as usize] == NONE && stack.len() > 1 {
                    let parent = stack[stack.len() - 2].0;
                    b.set(parent, c, end);
                    nodes.pop();
                }
                steps = 1;
            }
            '#' | '@' => {
                nodes.pop();
                let mut text = String::new();
                while let Some(d) = chars.next_if(|d| *d != ';' && (radix != 10 || d.is_ascii_digit())) {
                    text.push(d);
                }
                chars.next_if_eq(&';');
                let n = number(&text, radix);
                let n = if c == '@' { n.and_then(|n| index.get(n).copied().flatten()) } else { n };
                let to = n.and_then(|n| nodes.get(n).copied()).ok_or_else(broken)?;
                let c = stack.last().unwrap().1;
                let parent = stack.iter().rev().nth(1).ok_or_else(broken)?.0;
                b.set(parent, c, to);
                back = false;
                continue;
            }
            '/' => {
                while let Some(c) = chars.next().filter(|c| *c != '/') {
                    if c == '\\' {
                        chars.next();
                    }
                }
                back = false;
                continue;
            }
            '\\' => match chars.next() {
                Some('\\') => letter = chars.next().map(unescape),
                c => letter = c,
            },
            c => letter = Some(c),
        }
        if steps > 0 {
            if steps >= stack.len() {
                return Err(broken());
            }
            stack.truncate(stack.len() - steps);
            back = true;
            continue;
        }
        back = false;
        let Some(letter) = letter else { break };
        let node = b.node(false);
        b.set(stack.last().unwrap().0, letter, node);
        stack.push((node, letter));
        nodes.push(node);
    }
    Ok(b.build(root))
}

/// `TrieBlob`: 32-bit nodes over UTF-8 bytes, with shared prefixes in a string table.
fn binary(bytes: &[u8]) -> Option<Result<Trie>> {
    let little = bytes.get(8..12)? == [1, 2, 3, 4];
    if !little && bytes[8..12] != [4, 3, 2, 1] {
        return None;
    }
    let u32_at = |d: &[u8], at: usize| {
        let b: [u8; 4] = d.get(at..at + 4)?.try_into().ok()?;
        Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    };
    fn slice(d: &[u8], at: Option<u32>, len: Option<u32>) -> Option<&[u8]> {
        d.get(at? as usize..(at? as usize).checked_add(len? as usize)?)
    }
    if !bytes.get(12..20)?.starts_with(b"00.01.") {
        return Some(Err("Unsupported TrieBlob version".to_owned()));
    }
    let info = bytes.get(36..52)?;
    if info.as_chunks::<2>().0.iter().any(|[k, v]| *v != 0 && b"!~+:".contains(k) && k != v) {
        return Some(Err("Unsupported TrieBlob markers".to_owned()));
    }
    let nodes = slice(bytes, u32_at(bytes, 20), u32_at(bytes, 24))?;
    let table = slice(bytes, u32_at(bytes, 60), u32_at(bytes, 64))?;
    let (mut index, mut text, mut bits, mut wide) = (&[][..], &[][..], 8, true);
    if !table.is_empty() {
        wide = table[0] != 16;
        bits = *table.get(1)? as u32;
        index = slice(table, u32_at(table, 8), u32_at(table, 12))?;
        text = slice(table, u32_at(table, 16), u32_at(table, 20))?;
    }
    let prefix = |n: usize| -> Option<&[u8]> {
        if n == 0 {
            return Some(&[]);
        }
        let v = if wide {
            u32_at(index, n * 4)?
        } else {
            let b = [*index.get(n * 2)?, *index.get(n * 2 + 1)?];
            if little { u16::from_le_bytes(b) as u32 } else { u16::from_be_bytes(b) as u32 }
        };
        let at = v.checked_shr(bits)? as usize;
        text.get(at..at + (v & 1u32.checked_shl(bits)?.wrapping_sub(1)) as usize)
    };
    // A place is a node and the number of prefix bytes that are already read.
    type Place = (u32, u32);
    let next = |(node, pfx): Place| -> Option<Vec<(u8, Place)>> {
        let head = u32_at(nodes, node as usize * 4)?;
        if let Some(b) = prefix((head >> 9) as usize)?.get(pfx as usize) {
            return Some(vec![(*b, (node, pfx + 1))]);
        }
        (1..=head & 255).map(|i| u32_at(nodes, (node + i) as usize * 4).map(|e| (e as u8, (e >> 8, 0)))).collect()
    };
    let is_word = |(node, pfx): Place| Some(u32_at(nodes, node as usize * 4)? & 256 != 0 && prefix((u32_at(nodes, node as usize * 4)? >> 9) as usize)?.len() <= pfx as usize);
    let mut b = Builder::new();
    let mut known: FxHashMap<Place, u32> = FxHashMap::default();
    let root = b.node(is_word((0, 0))?);
    known.insert((0, 0), root);
    let mut open = vec![((0, 0), root)];
    while let Some((place, node)) = open.pop() {
        let mut partial: Vec<(Vec<u8>, Place)> = vec![(vec![], place)];
        while let Some((head, place)) = partial.pop() {
            for (byte, to) in next(place)? {
                let mut head = head.clone();
                head.push(byte);
                match std::str::from_utf8(&head) {
                    Err(_) if head.len() < 4 => partial.push((head, to)),
                    Err(_) => {}
                    Ok(s) => {
                        let n = match known.get(&to) {
                            Some(n) => *n,
                            None => {
                                let n = b.node(is_word(to)?);
                                known.insert(to, n);
                                open.push((to, n));
                                n
                            }
                        };
                        b.set(node, s.chars().next()?, n);
                    }
                }
            }
        }
    }
    Some(Ok(b.build(root)))
}
