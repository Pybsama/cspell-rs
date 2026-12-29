//! Spelling dictionaries: bundled word lists, custom lists, ignore/flag/suggest lists.
use crate::bundled;
use crate::suggest::{Collector, Options};
use crate::trie::Trie;
use crate::uni::{self, Lang, class, len16, lower, nfc, nfd, remove_accents};
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::sync::{Arc, LazyLock, OnceLock};

type RepMap = Vec<(String, String)>;

/// Options that change how a word list is searched.
#[derive(Clone, Debug)]
pub struct DictOptions {
    pub case_sensitive: bool,
    pub no_suggest: bool,
    pub ignore_forbidden: bool,
    pub use_compounds: bool,
    pub non_strict: bool,
    pub rep_map: RepMap,
    /// Locale with its own rules for upper and lower case.
    pub locale: Option<Lang>,
}

impl Default for DictOptions {
    fn default() -> Self {
        Self { case_sensitive: true, no_suggest: false, ignore_forbidden: false, use_compounds: false, non_strict: true, rep_map: vec![], locale: None }
    }
}

enum Words {
    /// The words and the number of bytes in the longest one.
    Set(FxHashSet<Box<str>>, usize),
    /// Compiled dictionaries, and lists with compounds or replacements.
    Trie(Trie),
}

pub struct WordList {
    words: Words,
    has_forbidden: bool,
    suggestions: FxHashMap<Box<str>, Vec<String>>,
    opts: DictOptions,
    /// The words of a `Set`, built when suggestions are needed.
    search: OnceLock<Trie>,
}

/// `Typos`: flagged words with optional suggestions. `Suggest`: suggestions only.
#[derive(Default)]
pub struct Typos {
    def: FxHashMap<String, Vec<String>>,
    ignore: FxHashSet<String>,
    suggested: FxHashSet<String>,
    special: Option<FxHashSet<String>>,
}

pub enum Dict {
    Words(WordList),
    Ignore(FxHashSet<String>),
    Flag(Typos),
    Suggest(Typos),
    BundledSuggest((usize, usize)),
}

/// Line parser options, see `SimpleDictionaryParser.ts`.
#[derive(Clone, Copy)]
struct ParseOptions {
    alternatives: bool,
    suggestions: bool,
}

fn index_unquoted_split(line: &str) -> Vec<String> {
    // Quoted text keeps its separators, `\ ` keeps an escaped one.
    let mut out = vec![];
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        let sep = |c: char| uni::is_js_space(c) || c == ',' || c == ';';
        match c {
            '"' if quoted || chars.clone().any(|n| n == '"') => {
                if !quoted {
                    out.push(std::mem::take(&mut cur));
                }
                cur.push('"');
                if quoted {
                    out.push(std::mem::take(&mut cur));
                }
                quoted = !quoted;
            }
            '\\' => {
                if let Some(n) = chars.next_if(|n| sep(*n)) {
                    cur.push(n);
                }
            }
            c if !quoted && sep(c) => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Splits `word->a, b` and `word:a, b` into (prefix, word, suggestions).
fn split_suggestion(line: &str) -> Option<(&str, &str, &str)> {
    let t = line.trim_start_matches(uni::is_js_space);
    let start = t.len() - t.trim_start_matches(['!', ':', '~']).len();
    // The prefix is greedy but gives characters back when nothing else matches.
    for p in (0..=start).rev() {
        let rest = &t[p..];
        let arrow = rest.find("->");
        let colon = rest.find(':');
        let (at, len) = match (arrow, colon) {
            (Some(a), Some(c)) if a < c => (a, 2),
            (Some(a), None) => (a, 2),
            (_, Some(c)) => {
                let hex = rest[c + 1..].bytes().take(2).take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')).count();
                let mut len = 1;
                for n in (1..=hex).rev() {
                    if rest.as_bytes().get(c + 1 + n) == Some(&b':') {
                        len = n + 2;
                        break;
                    }
                }
                (c, len)
            }
            (None, None) => continue,
        };
        return Some((&t[..p], uni::trim(&rest[..at]), &rest[at + len..]));
    }
    None
}

fn strip_quotes_and_keep(word: &str) -> Cow<'_, str> {
    if !word.contains('"') {
        return Cow::Borrowed(word.strip_prefix('=').unwrap_or(word));
    }
    let mut out = String::new();
    let mut rest = word;
    while let Some(a) = rest.find('"') {
        let Some(b) = rest[a + 1..].find('"') else { break };
        out += &rest[..a];
        out += &rest[a + 1..a + 1 + b];
        rest = &rest[a + b + 2..];
    }
    out += rest;
    Cow::Owned(out.strip_prefix('=').map(str::to_owned).unwrap_or(out))
}

fn parse_lines<'a>(lines: impl Iterator<Item = &'a str>, opts: ParseOptions, out: &mut dyn FnMut(String), sug: &mut dyn FnMut(&str, &str)) {
    let mut alternatives = opts.alternatives;
    let mut split = false;
    for raw in lines.flat_map(|l| l.split('\n')) {
        let line = match memchr::memchr(b'#', raw.as_bytes()) {
            None => raw,
            Some(i) => {
                if let Some(d) = raw[i..].find("cspell-dictionary:") {
                    for flag in raw[i + d..].split(|c| uni::is_js_space(c) || c == ',' || c == ';') {
                        match flag {
                            "split" => split = true,
                            "no-split" => split = false,
                            "generate-alternatives" => alternatives = true,
                            "no-generate-alternatives" => alternatives = false,
                            _ => {}
                        }
                    }
                }
                &raw[..i]
            }
        };
        let mut one = |word: &str| {
            let word = uni::trim(word);
            if word.is_empty() {
                return;
            }
            let mut entries: Vec<Cow<str>> = vec![];
            match split_suggestion(word).filter(|_| opts.suggestions) {
                None => entries.push(Cow::Borrowed(word)),
                Some((prefix, w, list)) => {
                    if !prefix.contains(':') {
                        entries.push(Cow::Owned(format!("{prefix}{w}")));
                    }
                    for s in list.split(',').map(uni::trim).filter(|s| !s.is_empty()) {
                        sug(&nfc(w), &nfc(s));
                    }
                    sug(&nfc(w), "");
                }
            }
            for entry in entries {
                let heads = match entry.strip_prefix('*') {
                    Some(t) => vec![t.to_owned(), format!("+{t}")],
                    None => vec![entry.into_owned()],
                };
                for head in heads {
                    let tails = match head.strip_suffix('*') {
                        Some(t) => vec![t.to_owned(), format!("{t}+")],
                        None => vec![head],
                    };
                    for w in tails {
                        let n = nfc(&strip_quotes_and_keep(&w)).into_owned();
                        if alternatives && !w.starts_with(['~', '=', '"', '!']) {
                            let lc = lower(&n).into_owned();
                            let plain = remove_accents(&lc);
                            if plain != n && plain != lc {
                                out(format!("~{plain}"));
                            }
                            if lc != n {
                                out(format!("~{lc}"));
                            }
                        }
                        out(if n.starts_with("~~") { n[1..].to_owned() } else { n });
                    }
                }
            }
        };
        if split {
            index_unquoted_split(line).iter().for_each(|w| one(w));
        } else {
            one(line);
        }
    }
}

impl WordList {
    pub fn new<'a>(lines: impl Iterator<Item = &'a str>, opts: DictOptions, handle_suggestions: bool) -> Self {
        let mut set = FxHashSet::default();
        let mut suggestions: FxHashMap<Box<str>, Vec<String>> = FxHashMap::default();
        let parse = ParseOptions { alternatives: opts.non_strict, suggestions: handle_suggestions };
        parse_lines(
            lines,
            parse,
            &mut |w| {
                set.insert(w.into_boxed_str());
            },
            &mut |w, s| {
                let list = suggestions.entry(w.into()).or_default();
                if !s.is_empty() && !list.iter().any(|x| x == s) {
                    list.push(s.to_owned());
                }
            },
        );
        let has_forbidden = set.iter().any(|w| w.starts_with('!'));
        let has_compound = set.iter().any(|w| w.trim_start_matches('~').starts_with('+'));
        let words = if has_compound || !opts.rep_map.is_empty() {
            Words::Trie(Trie::from_words(set.iter().map(|w| &**w)))
        } else {
            let longest = set.iter().map(|w| w.len()).max().unwrap_or(0);
            Words::Set(set, longest)
        };
        Self { words, has_forbidden, suggestions, opts, search: OnceLock::new() }
    }

    pub fn compiled(trie: Trie, opts: DictOptions) -> Self {
        Self { words: Words::Trie(trie), has_forbidden: true, suggestions: FxHashMap::default(), opts, search: OnceLock::new() }
    }

    fn trie(&self) -> &Trie {
        match &self.words {
            Words::Trie(t) => t,
            Words::Set(set, _) => self.search.get_or_init(|| {
                let mut words: Vec<&str> = set.iter().map(|w| &**w).collect();
                words.sort_unstable();
                Trie::from_sorted(words.into_iter())
            }),
        }
    }

    fn forbidden(&self, word: &str) -> bool {
        self.has_forbidden
            && match &self.words {
                Words::Set(set, _) => set.contains(format!("!{word}").as_str()),
                Words::Trie(t) => t.is_forbidden(word),
            }
    }

    /// Finds one form as written, without trying other cases.
    fn find_as_written(&self, word: &str, ignore_case: bool, legacy: bool) -> Option<bool> {
        let forbidden = || self.opts.ignore_forbidden && self.forbidden(word);
        let mut key = String::with_capacity(word.len() + 1);
        let mut has = |w: &str| match &self.words {
            Words::Set(set, _) => {
                set.contains(w) || ignore_case && {
                    key.clear();
                    key.push('~');
                    key.push_str(w);
                    set.contains(key.as_str())
                }
            }
            // `compound` looks for the other forms.
            Words::Trie(t) => t.has(w, ignore_case && !t.has_compound()),
        };
        if has(word) {
            return Some(forbidden());
        }
        if let Words::Trie(t) = &self.words
            && t.has_compound()
            && let Some(f) = t.compound(word, ignore_case, lower(word) == word, self.opts.ignore_forbidden)
        {
            return Some(f);
        }
        let joined = legacy
            && match &self.words {
                Words::Set(_, longest) => legacy_compound(word, *longest, &mut |a, b| has(&word[a..b]) as u128),
                Words::Trie(t) => t.legacy_compound(word, ignore_case),
            };
        joined.then_some(false)
    }

    fn find_form(&self, word: &str, ignore_case: bool, legacy: bool) -> Option<bool> {
        self.find_as_written(word, ignore_case, legacy).or_else(|| self.find_as_written(&self.replacement(word, ignore_case, legacy)?, ignore_case, legacy))
    }

    /// Spelling of a word after the replacements of the dictionary.
    fn replacement(&self, word: &str, ignore_case: bool, legacy: bool) -> Option<String> {
        let Words::Trie(t) = &self.words else { return None };
        let map: Vec<(&str, &str)> = self.opts.rep_map.iter().flat_map(|(from, to)| from.split('|').filter(|f| !f.is_empty()).map(move |f| (f, to.as_str()))).collect();
        map.iter().any(|(from, _)| word.contains(from)).then(|| t.replacement(word, &map, ignore_case, legacy))?
    }

    fn explain(&self, word: &str, ignore_case: bool, compounds: bool) -> Option<Hit> {
        let has = |key: &str| match &self.words {
            Words::Set(set, _) => set.contains(key),
            Words::Trie(t) => t.has(key, false),
        };
        let compound = matches!(&self.words, Words::Trie(t) if t.has_compound());
        explain(&has, compound, &self.opts, word, ignore_case, compounds, &|w, legacy| self.replacement(w, ignore_case, legacy))
    }

    /// `Some(forbidden)` when the word is in the list.
    fn find(&self, word: &str, ignore_case: bool, compounds: bool) -> Option<bool> {
        for form in outer_forms(word) {
            let alts = searched_forms(&form, &self.opts, ignore_case);
            for legacy in [false, true] {
                if legacy && !(compounds || self.opts.use_compounds) {
                    break;
                }
                if let Some(f) = self.find_form(&form, ignore_case, legacy) {
                    return Some(f);
                }
                if let Some(f) = alts.iter().find_map(|w| self.find_form(w, ignore_case, legacy)) {
                    return Some(f);
                }
            }
        }
        None
    }

    /// Number of trie nodes cspell counts as the size of a word list.
    fn size(&self) -> usize {
        let set = match &self.words {
            Words::Set(set, _) => set,
            Words::Trie(t) => return t.size(),
        };
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        for w in set {
            for (i, c) in w.char_indices().take(5) {
                seen.insert(&w[..i + c.len_utf8()]);
            }
        }
        seen.len()
    }

    fn suggestions(&self, word: &str) -> Vec<String> {
        match &self.words {
            Words::Trie(t) if self.suggestions.is_empty() => t.suggestions(word),
            _ => self.suggestions.get(word).cloned().unwrap_or_default(),
        }
    }
}

/// `+` compounds: `abc+` followed by any number of `+def+` and a final `+ghi`. No part is longer than `longest` bytes.
fn compound(word: &str, longest: usize, has: &mut dyn FnMut(&str, usize, usize, &str) -> bool) -> bool {
    let next = |at: usize| word[at..].char_indices().skip(1).map(move |(i, _)| at + i).take_while(move |e| e - at <= longest);
    let mut stack: Vec<usize> = next(0).filter(|e| has("", 0, *e, "+")).collect();
    stack.reverse();
    let mut seen = FxHashSet::default();
    while let Some(at) = stack.pop() {
        if !seen.insert(at) {
            continue;
        }
        if word.len() - at <= longest && has("+", at, word.len(), "") {
            return true;
        }
        let from = stack.len();
        stack.extend(next(at).filter(|e| has("+", at, *e, "+")));
        stack[from..].reverse();
    }
    false
}

/// `allowCompoundWords`: joined words of at least three letters, all from one dictionary.
fn legacy_compound(word: &str, longest: usize, has: &mut dyn FnMut(usize, usize) -> u128) -> bool {
    const MIN: usize = 3;
    let mut at: Vec<usize> = word.char_indices().map(|(i, _)| i).collect();
    let n = at.len();
    at.push(word.len());
    let mut reach = vec![0u128; n + 1];
    reach[0] = u128::MAX;
    for i in 0..n {
        if reach[i] == 0 {
            continue;
        }
        for j in i + MIN..=n {
            if at[j] - at[i] > longest {
                break;
            }
            if j < n && n - j < MIN {
                continue;
            }
            reach[j] |= reach[i] & has(at[i], at[j]);
        }
    }
    reach[n] != 0
}

fn outer_forms(word: &str) -> Vec<Cow<'_, str>> {
    let mut forms = vec![Cow::Borrowed(word)];
    if !word.is_ascii() {
        for f in [nfc(word), nfd(word)] {
            if !forms.contains(&f) {
                forms.push(f);
            }
        }
    }
    forms
}

/// Other cases of a word to look for.
fn searched_forms(form: &str, opts: &DictOptions, ignore_case: bool) -> Vec<String> {
    if opts.case_sensitive {
        return alternate_forms(form, ignore_case, opts.locale.as_ref());
    }
    let lc = lower(&nfc(form)).into_owned();
    let plain: String = lc.chars().filter(|c| class(*c) & uni::M == 0).collect();
    vec![lc, plain]
}

fn alternate_forms(word: &str, ignore_case: bool, locale: Option<&Lang>) -> Vec<String> {
    let word = nfc(word);
    let lc = uni::lower_in(&word, locale);
    if lc == word {
        return vec![];
    }
    let mut forms = vec![lc.into_owned()];
    if ignore_case {
        // Entries without case are stored with the default rules.
        if locale.is_some() && lower(&word) != forms[0] {
            forms.push(lower(&word).into_owned());
        }
    } else if uni::is_all_upper(&word) {
        let first = word.chars().next().unwrap().len_utf8();
        forms.push(format!("{}{}", &word[..first], uni::lower_in(&word[first..], locale)));
    }
    forms
}

impl Typos {
    pub fn new<'a>(entries: impl Iterator<Item = &'a str>) -> Self {
        let mut t = Self::default();
        for entry in entries {
            for line in entry.split(['\n', ';']).map(uni::trim).filter(|s| !s.is_empty()) {
                let line = nfc(line);
                let (word, sugs) = match split_suggestion(&line) {
                    Some((_, w, s)) => (w.to_owned(), s.split(',').map(uni::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()),
                    None => (line.into_owned(), vec![]),
                };
                if word.is_empty() {
                    continue;
                }
                let list = t.def.entry(word).or_default();
                for s in sugs {
                    if !list.contains(&s) {
                        list.push(s);
                    }
                }
            }
        }
        t.ignore = t.def.keys().filter_map(|k| k.strip_prefix('!')).map(str::to_owned).collect();
        t.suggested = t.def.values().flatten().cloned().collect();
        t
    }

    fn flagged(&self, word: &str) -> bool {
        if self.ignore.contains(word) || self.suggested.contains(word) {
            return false;
        }
        self.def.contains_key(word)
            || self.def.contains_key(&*lower(word))
            || self.special.as_ref().is_some_and(|s| outer_forms(word).iter().any(|w| s.contains(&**w)))
    }

    fn suggestions(&self, word: &str) -> Vec<String> {
        let find = |w: &str| if self.ignore.contains(w) { Some(vec![]) } else { self.def.get(w).cloned() };
        find(word).or_else(|| find(&lower(word))).unwrap_or_default()
    }
}

impl Dict {
    pub fn ignore<'a>(words: impl Iterator<Item = &'a str>, non_strict: bool) -> Dict {
        let mut list: Vec<String> = vec![];
        let mut sug_keys = vec![];
        let parse = ParseOptions { alternatives: non_strict, suggestions: true };
        parse_lines(words, parse, &mut |w| list.push(w), &mut |w, _| sug_keys.push(w.to_owned()));
        if list.iter().any(|w| w.contains(['*', '+'])) {
            let opts = DictOptions { no_suggest: true, ..Default::default() };
            return Dict::Words(WordList::new(list.iter().map(String::as_str), opts, true));
        }
        Dict::Ignore(list.into_iter().collect())
    }

    pub fn flag<'a>(words: impl Iterator<Item = &'a str>) -> Dict {
        let (mut special, mut plain) = (vec![], vec![]);
        let mut sugs: Vec<(String, String)> = vec![];
        let parse = ParseOptions { alternatives: false, suggestions: true };
        parse_lines(words, parse, &mut |w| if w.contains(['~', '*', '+']) { special.push(w) } else { plain.push(w) }, &mut |w, s| {
            if !s.is_empty() {
                sugs.push((w.to_owned(), s.to_owned()))
            }
        });
        let lines: Vec<String> = plain.into_iter().chain(sugs.into_iter().map(|(w, s)| format!("{w}->{s}"))).collect();
        let mut typos = Typos::new(lines.iter().map(String::as_str));
        if !special.is_empty() {
            typos.special = Some(special.into_iter().collect());
        }
        Dict::Flag(typos)
    }

    fn has(&self, word: &str, ignore_case: bool, compounds: bool) -> bool {
        match self {
            Dict::Words(d) => d.find(word, ignore_case, compounds) == Some(false),
            Dict::Ignore(set) => {
                let w = nfc(word);
                let lc = lower(&w);
                set.contains(&*w) || set.contains(&*lc) || ignore_case && (set.contains(&format!("~{w}")) || set.contains(&format!("~{lc}")))
            }
            _ => false,
        }
    }

    fn no_suggest(&self, word: &str, ignore_case: bool, compounds: bool) -> bool {
        match self {
            Dict::Words(d) => d.opts.no_suggest && self.has(word, ignore_case, compounds),
            Dict::Ignore(_) => self.has(word, ignore_case, compounds),
            Dict::Flag(t) => t.ignore.contains(word) || !t.suggested.contains(word) && ignore_case && t.ignore.contains(&*lower(word)),
            _ => false,
        }
    }

    fn forbidden(&self, word: &str) -> bool {
        match self {
            Dict::Words(d) => !d.opts.ignore_forbidden && d.forbidden(word),
            Dict::Flag(t) => t.flagged(word),
            _ => false,
        }
    }

    /// What the dictionary knows about a word.
    pub fn explain(&self, word: &str, ignore_case: bool, compounds: bool) -> Option<Hit> {
        let hit = |found: &str, forbidden| Some(Hit { found: Some(found.to_owned()), forbidden, no_suggest: !forbidden });
        match self {
            Dict::Words(d) => d.explain(word, ignore_case, compounds),
            Dict::Ignore(set) => {
                let w = nfc(word);
                let lc = lower(&w);
                let form = [&*w, &*lc].into_iter().find(|w| set.contains(*w));
                form.or_else(|| [&*w, &*lc].into_iter().find(|w| ignore_case && set.contains(&format!("~{w}")))).and_then(|w| hit(w, false))
            }
            Dict::Flag(t) => {
                let lc = lower(word);
                if t.ignore.contains(word) {
                    return hit(word, false);
                }
                if ignore_case && !t.suggested.contains(word) && t.ignore.contains(&*lc) {
                    return hit(&lc, false);
                }
                self.forbidden(word).then(|| hit(if t.def.contains_key(word) || !t.def.contains_key(&*lc) { word } else { &lc }, true))?
            }
            _ => None,
        }
    }

    /// Adds the words that are close to the word of a search.
    pub fn add_close(&self, found: &mut Collector, ignore_case: bool) {
        match self {
            Dict::Words(d) if !d.opts.no_suggest => found.search(d.trie(), ignore_case),
            // Flag words with wildcards give no fixes here, as in cspell.
            Dict::Flag(t) if t.special.is_some() => {}
            Dict::Suggest(_) | Dict::BundledSuggest(_) | Dict::Flag(_) => {
                self.suggestions(found.word()).into_iter().enumerate().for_each(|(i, s)| found.add(s, i as i32 + 1, true));
            }
            _ => {}
        }
    }

    pub fn suggestions(&self, word: &str) -> Vec<String> {
        match self {
            Dict::Words(d) => d.suggestions(word),
            Dict::Flag(t) | Dict::Suggest(t) => t.suggestions(word),
            Dict::BundledSuggest(range) => bundled::suggestions(*range, word)
                .or_else(|| bundled::suggestions(*range, &lower(word)))
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            _ => vec![],
        }
    }

    pub fn size(&self) -> usize {
        match self {
            Dict::Words(d) => d.size(),
            Dict::Ignore(s) => s.len(),
            Dict::Flag(t) | Dict::Suggest(t) => t.def.len(),
            Dict::BundledSuggest((a, b)) => b - a,
        }
    }
}

/// What a dictionary knows about a word.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// The word as the dictionary has it; joined words have a mark between their parts.
    pub found: Option<String>,
    pub forbidden: bool,
    pub no_suggest: bool,
}

impl Hit {
    pub fn join(a: Hit, b: Hit) -> Hit {
        let found = if a.forbidden || !b.forbidden && a.found.is_some() { a.found } else { b.found };
        Hit { found, forbidden: a.forbidden || b.forbidden, no_suggest: a.no_suggest || b.no_suggest }
    }
}

/// Splits a word into entries of a dictionary, longest first, the last part included.
/// Returns the parts with `mark` between them, and whether case and accents were as written.
fn joined(has: &dyn Fn(&str) -> bool, word: &str, ignore_case: bool, legacy: bool) -> Option<(String, bool)> {
    let at: Vec<usize> = word.char_indices().map(|(i, _)| i).chain([word.len()]).collect();
    let n = at.len() - 1;
    let min = if legacy { 3 } else { 1 };
    let mut seen = FxHashSet::default();
    // Start of a part, whether it is searched without case, start of the part before, and whether all was as written.
    let mut steps = vec![(0, false, usize::MAX, true), (0, true, usize::MAX, true)];
    steps.reverse();
    let mut done: Vec<(usize, usize)> = vec![];
    while let Some((from, loose, prev, exact)) = steps.pop() {
        if loose && (!ignore_case || !legacy && from == 0 && lower(word) != word) || !seen.insert((from, loose)) {
            continue;
        }
        let exact = exact && !loose;
        let id = done.len();
        done.push((from, prev));
        let prefix = [if loose { "~" } else { "" }, if from > 0 && !legacy { "+" } else { "" }].concat();
        let mut more = vec![];
        for to in (from + min..=n).rev().filter(|to| *to == n || n - to >= min) {
            let suffix = if to < n && !legacy { "+" } else { "" };
            if !has(&format!("{prefix}{}{suffix}", &word[at[from]..at[to]])) {
                continue;
            }
            if to == n {
                let mut starts = vec![];
                let mut i = id;
                while i != usize::MAX {
                    starts.push(done[i].0);
                    i = done[i].1;
                }
                starts.reverse();
                let ends = starts.iter().skip(1).copied().chain([n]);
                let parts: Vec<&str> = starts.iter().zip(ends).map(|(a, b)| &word[at[*a]..at[b]]).collect();
                return Some((parts.join(if legacy { "+" } else { "•" }), exact));
            }
            more.extend([(to, false, id, exact), (to, true, id, exact)]);
        }
        steps.extend(more.into_iter().rev());
    }
    None
}

/// Looks for a word like `Dict::has`, but slowly and with details. `has` looks for one entry, `replace` for another spelling.
fn explain(has: &dyn Fn(&str) -> bool, compound: bool, opts: &DictOptions, word: &str, ignore_case: bool, compounds: bool, replace: &dyn Fn(&str, bool) -> Option<String>) -> Option<Hit> {
    let written = |w: &str, legacy: bool| -> Option<(String, bool)> {
        if legacy {
            return joined(has, w, ignore_case, true).map(|(text, _)| (text, has(&format!("!{word}"))));
        }
        if has(w) {
            return Some((w.to_owned(), has(&format!("!{}", if opts.ignore_forbidden { w } else { word }))));
        }
        if compound {
            let (text, exact) = joined(has, w, ignore_case, false)?;
            return Some((text, has(&format!("{}!{w}", if exact { "" } else { "~" }))));
        }
        (ignore_case && has(&format!("~{w}"))).then(|| (w.to_owned(), has(&format!("{}!{w}", if opts.ignore_forbidden { "~" } else { "" }))))
    };
    let forms = outer_forms(word);
    let found = forms.iter().find_map(|form| {
        let mut all = vec![form.to_string()];
        all.extend(searched_forms(form, opts, ignore_case));
        let legacy: &[bool] = if compounds || opts.use_compounds { &[false, true] } else { &[false] };
        legacy.iter().find_map(|l| all.iter().find_map(|w| written(w, *l).or_else(|| written(&replace(w, *l)?, *l))))
    });
    let (text, forbidden) = match found {
        Some((text, forbidden)) => (text, forbidden),
        None if has(&format!("!{word}")) => (word.to_owned(), true),
        None => return None,
    };
    (!(opts.ignore_forbidden && forbidden)).then_some(Hit { found: Some(text), forbidden, no_suggest: opts.no_suggest })
}

/// Details from a dictionary in the binary.
pub fn find_bundled(bit: u128, opts: &DictOptions, word: &str, ignore_case: bool, compounds: bool) -> Option<Hit> {
    let has = |key: &str| match key.strip_prefix('~') {
        Some(k) => bundled::lookup(k.as_bytes()).1 & bit != 0,
        None => bundled::lookup(key.as_bytes()).0 & bit != 0,
    };
    let replace = |w: &str, _: bool| (!opts.rep_map.is_empty() && w.contains(['`', '’'])).then(|| w.replace(['`', '’'], "'"));
    explain(&has, SPECIAL.compound & bit != 0, opts, word, ignore_case, compounds, &replace)
}

/// Bundled dictionaries with special rules.
struct Special {
    compound: u128,
    ignore_forbidden: u128,
    rep_map: u128,
}

static SPECIAL: LazyLock<Special> = LazyLock::new(|| {
    let settings: serde_json::Value = serde_json::from_str(bundled::DEFAULT_SETTINGS).unwrap();
    let defs = settings["dictionaryDefinitions"].as_array().unwrap();
    let pick = |key: &str| defs.iter().filter(|d| !d[key].is_null()).filter_map(|d| bundled::dict_bit(d["name"].as_str()?)).sum();
    let compound = ["cpp-compound-words", "java", "coding-compound-terms", "zig"].iter().filter_map(|n| bundled::dict_bit(n)).sum();
    Special { compound, ignore_forbidden: pick("ignoreForbiddenWords"), rep_map: pick("repMap") }
});

/// Every dictionary active for a file.
#[derive(Default, Clone)]
pub struct Collection {
    pub bundled: u128,
    pub bundled_no_suggest: u128,
    pub dicts: Vec<Arc<Dict>>,
    pub ignore_case: bool,
    pub compounds: bool,
    /// Language of the file, for the case of suggestions.
    pub locale: Option<Lang>,
}

impl Collection {
    /// Dictionaries of `enabled` that contain one form as written.
    fn bundled_form(enabled: u128, word: &str, ignore_case: bool, legacy: bool) -> u128 {
        let special = &*SPECIAL;
        let get = |w: &[u8]| {
            let (exact, loose) = bundled::lookup(w);
            (exact | if ignore_case { loose } else { 0 }) & enabled
        };
        let mut found = get(word.as_bytes());
        let forbidden = found & special.ignore_forbidden;
        if forbidden != 0 {
            found &= !(bundled::lookup(format!("!{word}").as_bytes()).0 & forbidden);
        }
        if found != 0 {
            return found;
        }
        let compounds = enabled & special.compound;
        if compounds != 0 {
            // One dictionary has to supply all parts, so walk them one at a time.
            let mut key = Vec::with_capacity(word.len() + 2);
            let mut left = compounds;
            while left != 0 {
                let bit = left.isolate_lowest_one();
                left ^= bit;
                let lower_only = lower(word) == word;
                let hit = compound(word, bundled::LONGEST, &mut |p, a, b, s| {
                    key.clear();
                    [p, &word[a..b], s].iter().for_each(|x| key.extend(x.as_bytes()));
                    let (exact, loose) = bundled::lookup(&key);
                    (exact | if ignore_case && (a > 0 || lower_only) { loose } else { 0 }) & bit != 0
                });
                if hit {
                    return bit;
                }
            }
        }
        if legacy && legacy_compound(word, bundled::LONGEST, &mut |a, b| get(&word.as_bytes()[a..b])) {
            return 1;
        }
        if enabled & special.rep_map != 0 && word.contains(['`', '’']) {
            return Self::bundled_form(enabled & special.rep_map, &word.replace(['`', '’'], "'"), ignore_case, legacy);
        }
        0
    }

    fn bundled_has(enabled: u128, word: &str, ignore_case: bool, compounds: bool) -> bool {
        if enabled == 0 {
            return false;
        }
        outer_forms(word).iter().any(|form| {
            let alts = alternate_forms(form, ignore_case, None);
            [false, true].into_iter().take(1 + compounds as usize).any(|legacy| {
                Self::bundled_form(enabled, form, ignore_case, legacy) != 0 || alts.iter().any(|w| Self::bundled_form(enabled, w, ignore_case, legacy) != 0)
            })
        })
    }

    pub fn has(&self, word: &str) -> bool {
        (self.dicts.iter().any(|d| d.has(word, self.ignore_case, self.compounds)) || Self::bundled_has(self.bundled, word, self.ignore_case, self.compounds))
            && !self.is_forbidden(word)
    }

    pub fn is_no_suggest(&self, word: &str) -> bool {
        self.no_suggest(word, self.ignore_case, self.compounds)
    }

    fn no_suggest(&self, word: &str, ignore_case: bool, compounds: bool) -> bool {
        self.dicts.iter().any(|d| d.no_suggest(word, ignore_case, compounds)) || Self::bundled_has(self.bundled_no_suggest, word, ignore_case, compounds)
    }

    pub fn is_forbidden(&self, word: &str) -> bool {
        self.dicts.iter().any(|d| d.forbidden(word)) && !self.no_suggest(word, false, false)
    }

    pub fn suggestions(&self, word: &str) -> Vec<String> {
        let mut list: Vec<String> = vec![];
        for s in self.dicts.iter().flat_map(|d| d.suggestions(word)) {
            if !list.contains(&s) {
                list.push(s);
            }
        }
        list
    }

    /// Words that are close to an unknown word, and whether they come from a list of fixes.
    pub fn close_words(&self, word: &str, options: &Options) -> Vec<Suggestion> {
        enum Part<'a> {
            Bundled(&'static Trie),
            Other(&'a Dict),
        }
        let mut parts: Vec<(usize, Part)> = vec![];
        for i in (0..bundled::DICT_NAMES.len()).filter(|i| (self.bundled & !self.bundled_no_suggest) >> i & 1 == 1) {
            let t = bundled::trie(i);
            parts.push((t.size(), Part::Bundled(t)));
        }
        parts.extend(self.dicts.iter().map(|d| (d.size(), Part::Other(d))));
        parts.sort_by_key(|p| std::cmp::Reverse(p.0));
        let accept = |w: &str| (self.ignore_case || !w.starts_with('~')) && !self.is_forbidden(w) && !self.no_suggest(w, self.ignore_case, false);
        let mut found = Collector::new(word, options, &accept, None);
        for (_, p) in &parts {
            match p {
                Part::Bundled(t) => found.search(t, self.ignore_case),
                Part::Other(d) => d.add_close(&mut found, self.ignore_case),
            }
        }
        let list = found.finish().into_iter().map(|f| (f.word, f.preferred)).collect();
        adjust_words(word, list, self.locale.as_ref(), self.ignore_case)
    }

    /// cspell orders dictionaries by size, which decides the order of suggestions.
    pub fn sort(&mut self) {
        self.dicts.sort_by_cached_key(|d| std::cmp::Reverse(d.size()));
    }
}

/// Word that could replace another one.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub word: String,
    /// The word in the letter case of the text, if that differs.
    pub adjusted: Option<String>,
    /// From a list of fixes.
    pub fix: bool,
}

impl Suggestion {
    pub fn shown(&self) -> &str {
        self.adjusted.as_deref().unwrap_or(&self.word)
    }
}

/// `matchCase` of `suggestions.ts` for fixes.
pub fn adjust_case(original: &str, sugs: Vec<String>, locale: Option<&Lang>) -> Vec<Suggestion> {
    adjust_words(original, sugs.into_iter().map(|s| (s, true)).collect(), locale, true)
}

pub fn adjust_words(original: &str, sugs: Vec<(String, bool)>, locale: Option<&Lang>, ignore_case: bool) -> Vec<Suggestion> {
    let has_caps = |w: &str| w.chars().any(|c| uni::is(c, uni::LU));
    let all_caps = |w: &str| w.chars().all(|c| uni::is(c, uni::LU) || !uni::is(c, uni::L));
    let title = |w: &str| {
        let mut it = w.chars();
        it.next().is_some_and(|c| uni::is(c, uni::LU)) && len16(w) > 1 && it.all(|c| uni::is(c, uni::LL) || !uni::is(c, uni::L))
    };
    let plain = |word, fix| Suggestion { word, adjusted: None, fix };
    let caps = has_caps(original);
    let is_all = caps && all_caps(original);
    if caps && !is_all && !title(original) {
        return sugs.into_iter().map(|(word, fix)| plain(word, fix)).collect();
    }
    let mut known: FxHashSet<String> = sugs.iter().map(|s| s.0.clone()).collect();
    sugs.into_iter()
        .map(|(w, fix)| {
            let alt = if has_caps(&w) {
                if is_all {
                    uni::upper_in(&w, locale)
                } else if ignore_case && !caps && !fix && (title(&w) || all_caps(&w)) {
                    uni::lower_in(&w, locale).into_owned()
                } else {
                    return plain(w, fix);
                }
            } else if is_all {
                uni::upper_in(&w, locale)
            } else {
                match w.chars().next() {
                    Some(c) if caps && uni::is(c, uni::L) => uni::upper_in(c.encode_utf8(&mut [0; 4]), locale) + &w[c.len_utf8()..],
                    _ => return plain(w, fix),
                }
            };
            if known.insert(alt.clone()) { Suggestion { word: w, adjusted: Some(alt), fix } } else { plain(w, fix) }
        })
        .collect()
}

pub fn word_list_from_text(text: &str, kind: char) -> Vec<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines = text.split('\n');
    let clean = lines.clone().map(|l| l.split('#').next().unwrap());
    match kind {
        'C' => clean
            .flat_map(|l| l.split(|c: char| class(c) & (uni::WORD | uni::L | uni::M) == 0 && c != '\'' && c != '’'))
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect(),
        'W' => clean.flat_map(|l| l.split(uni::is_js_space)).filter(|w| !w.is_empty()).map(str::to_owned).collect(),
        _ => lines.map(str::to_owned).collect(),
    }
}
