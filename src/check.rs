//! Works out the settings of a file and checks it.
use crate::paths::PathText;
use crate::bundled;
use crate::config::{decode, gunzip, read_file};
use crate::dict::{Collection, Dict, DictOptions, Hit, Suggestion, Typos, WordList, find_bundled, word_list_from_text};
use crate::glob::Matcher;
use crate::indoc;
use crate::jsre::{JsRegex, included_ranges};
use crate::settings::{DictDef, LanguageSetting, Settings, Source, WordGroup, Words};
use crate::suggest::{Collector, Found};
use crate::transform::Transformer;
use crate::trie::Trie;
use crate::uni::{self, case_locale, len16, nfc};
use crate::validate::{Issue, Memo, Options, Validator};
use crate::weights::Weights;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};

/// Settings shared by every file that uses the same configuration file.
pub struct FileConfig {
    pub id: usize,
    pub settings: Settings,
    pub overrides: Vec<Matcher>,
    pub ignore: Matcher,
}

/// Everything needed to check a file.
pub struct Prepared {
    id: usize,
    pub enabled: bool,
    pub unknown_words: Option<String>,
    pub max_file_size: Option<String>,
    /// Dictionaries that could not be loaded.
    pub errors: Vec<String>,
    dict: Collection,
    options: Options,
    include: Vec<Arc<JsRegex>>,
    ignore: Vec<Arc<JsRegex>>,
    transformer: Option<Transformer>,
    /// Mistake in the settings that keeps files from being checked.
    pub failure: Option<String>,
    max_problems: usize,
    max_duplicates: usize,
    suggestion_changes: f64,
    suggestion_timeout: u64,
    suggestion_count: usize,
    pub validate_directives: Option<bool>,
    pub about: About,
}

/// What `--verbose` and `--debug` show about the settings of a file.
#[derive(Default)]
pub struct About {
    pub language_id: String,
    pub language: String,
    pub dictionaries: Vec<String>,
}

type Cache<K, V> = Mutex<FxHashMap<K, Arc<OnceLock<V>>>>;

/// Computes each value once, without blocking other keys.
fn cached<K: Hash + Eq, V: Clone>(cache: &Cache<K, V>, key: K, f: impl FnOnce() -> V) -> V {
    let cell = cache.lock().unwrap().entry(key).or_default().clone();
    cell.get_or_init(f).clone()
}

type DictKey = (usize, Option<bool>);
type Loaded = Result<Vec<Arc<Dict>>, String>;
type SettingsKey = (usize, Vec<usize>, Vec<String>);

/// A dictionary as the settings name it.
#[derive(Default)]
pub struct Named {
    pub name: String,
    pub def: Option<Arc<DictDef>>,
    /// Bit of a dictionary in the binary.
    pub bundled: u128,
    pub no_suggest: bool,
    pub dicts: Vec<Arc<Dict>>,
    /// Lists of the settings, for each file.
    pub groups: Vec<(u8, Arc<WordGroup>)>,
    pub error: Option<String>,
}

impl Named {
    /// What this dictionary knows about a word.
    pub fn find(&self, word: &str, ignore_case: bool, compounds: bool) -> Option<Hit> {
        let bundled = self.def.as_ref().filter(|_| self.bundled != 0).and_then(|d| {
            let opts = DictOptions { no_suggest: self.no_suggest, ignore_forbidden: d.ignore_forbidden, rep_map: d.rep_map.clone(), ..Default::default() };
            find_bundled(self.bundled, &opts, word, ignore_case, compounds)
        });
        self.dicts.iter().filter_map(|d| d.explain(word, ignore_case, compounds)).chain(bundled).reduce(Hit::join)
    }

    pub fn size(&self) -> usize {
        let bundled = if self.bundled != 0 { bundled::trie(self.bundled.trailing_zeros() as usize).size() } else { 0 };
        bundled + self.dicts.iter().map(|d| d.size()).sum::<usize>()
    }

    /// Fixes that the dictionary lists for a word.
    pub fn fixes(&self, word: &str) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        self.dicts.iter().flat_map(|d| d.suggestions(word)).for_each(|s| {
            if !out.contains(&s) {
                out.push(s)
            }
        });
        out
    }

    /// Words of this dictionary alone that are close to a word, with their costs.
    pub fn close_words(&self, word: &str, options: &crate::suggest::Options, ignore_case: bool) -> Vec<Found> {
        let weights = self.def.as_ref().and_then(|d| d.information.as_ref()).map(Weights::new);
        let accept = |_: &str| true;
        let mut found = Collector::new(word, options, &accept, weights.as_ref());
        if self.bundled != 0 && !self.no_suggest {
            found.search(bundled::trie(self.bundled.trailing_zeros() as usize), ignore_case);
        }
        self.dicts.iter().for_each(|d| d.add_close(&mut found, ignore_case));
        found.finish()
    }
}

#[derive(Default)]
pub struct Checker {
    pub language_id: Option<String>,
    pub locale: Option<String>,
    dicts: Cache<DictKey, Loaded>,
    words: Cache<(u8, Vec<usize>), Option<Arc<Dict>>>,
    prepared: Cache<SettingsKey, Arc<Prepared>>,
    patterns: RwLock<FxHashMap<String, Option<Arc<JsRegex>>>>,
    /// Definitions are kept alive so that their addresses stay unique.
    keep: Mutex<Vec<(Option<Arc<DictDef>>, Words)>>,
}

fn locales(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '|' | ';' | ','))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase().chars().filter(char::is_ascii_lowercase).collect())
        .collect()
}

fn id_set(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for id in text.split(['|', ';', ',']).map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn language_matches(s: &LanguageSetting, id: &str, locale: &[String]) -> bool {
    let id_ok = match s.language_id.as_deref() {
        None | Some("" | "*") => true,
        Some(ids) => {
            let ids = id_set(ids);
            ids.iter().any(|i| i == id) || !ids.contains(&format!("!{id}")) && ids.iter().all(|i| i.starts_with('!'))
        }
    };
    id_ok
        && match s.locale.as_deref() {
            None | Some("" | "*") => true,
            Some(l) => locales(l).iter().any(|l| locale.contains(l)),
        }
}

pub fn apply_language(settings: &mut Settings, ids: &[String]) {
    let ids = id_set(&ids.join(","));
    for id in std::iter::once("*").chain(ids.iter().map(String::as_str)) {
        let locale = locales(settings.language.as_deref().unwrap_or("en"));
        let matching: Vec<_> = settings.language_settings.iter().filter(|s| language_matches(s, id, &locale)).cloned().collect();
        for s in matching {
            settings.merge(&s.settings);
        }
    }
}

/// Weighted dictionary references: `!name` turns a dictionary off, `!!name` on again.
struct References(Vec<(String, usize)>);

impl References {
    fn new<'a>(names: impl Iterator<Item = &'a String>) -> Self {
        let mut list: Vec<(String, usize)> = vec![];
        for n in names {
            let name = n.trim_start_matches('!');
            let weight = n.len() - name.len() + 1;
            let name = nfc(uni::trim(name)).into_owned();
            match list.iter_mut().find(|(k, _)| *k == name) {
                Some(e) => e.1 = e.1.max(weight),
                None => list.push((name, weight)),
            }
        }
        References(list)
    }

    fn enabled(&self, name: &str) -> Option<bool> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, w)| w % 2 == 1)
    }
}

/// Names that are turned on, and names that are turned off.
pub fn references(names: &[String]) -> (Vec<String>, Vec<String>) {
    let (on, off): (Vec<_>, Vec<_>) = References::new(names.iter()).0.into_iter().partition(|(_, w)| w % 2 == 1);
    let names = |l: Vec<(String, usize)>| l.into_iter().map(|r| r.0).collect();
    (names(on), names(off))
}

fn load_dict(def: &DictDef, no_suggest: Option<bool>) -> Loaded {
    let options = || DictOptions {
        case_sensitive: true,
        no_suggest: no_suggest.or(def.no_suggest).unwrap_or(false) || def.kind.as_deref() == Some("ignore-words"),
        ignore_forbidden: def.ignore_forbidden,
        use_compounds: def.use_compounds,
        non_strict: def.non_strict,
        rep_map: def.rep_map.clone(),
        locale: def.locale.clone(),
    };
    let refs = |l: &[String]| l.to_vec();
    Ok(match &def.source {
        Source::Bundled | Source::Empty => vec![],
        Source::Inline { words, flag, ignore, suggest } => {
            let mut out = vec![];
            if let Some(w) = words {
                out.push(Dict::Words(WordList::new(refs(w).iter().map(String::as_str), options(), true)));
            }
            if let Some(w) = flag {
                out.push(Dict::flag(w.iter().map(String::as_str)));
            }
            if let Some(w) = ignore {
                out.push(Dict::ignore(w.iter().map(String::as_str), def.non_strict));
            }
            if let Some(w) = suggest {
                out.push(Dict::Suggest(Typos::new(w.iter().map(String::as_str))));
            }
            out.into_iter().map(Arc::new).collect()
        }
        Source::File(path) => {
            static COMPILED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)\.b?trie(?-u:\b)").unwrap());
            let failed = |e: &dyn std::fmt::Display| format!("Error: failed to load '{}': {e}", path.show());
            let io = |e: std::io::Error| match e.kind() {
                std::io::ErrorKind::NotFound => format!("Error: ENOENT: no such file or directory, open '{}'", path.show()),
                _ => failed(&e),
            };
            if COMPILED.is_match(&path.text()) || def.file_type == 'T' {
                let bytes = read_file(path).and_then(gunzip).map_err(io)?;
                let trie = Trie::decode(&bytes).map_err(|e| format!("Error: {e}"))?;
                let list = || trie.words().map_err(|e| format!("Error: {e}"));
                return Ok(vec![Arc::new(match def.kind.as_deref() {
                    Some("flag-words") => Dict::flag(list()?.iter().map(String::as_str)),
                    Some("suggest-words") => Dict::Suggest(Typos::new(list()?.iter().map(String::as_str))),
                    _ => Dict::Words(WordList::compiled(trie, options())),
                })]);
            }
            let text = read_file(path).and_then(decode).map_err(io)?;
            let words = word_list_from_text(&text, def.file_type);
            let words = words.iter().map(String::as_str);
            vec![Arc::new(match def.kind.as_deref() {
                Some("flag-words") => Dict::flag(words),
                Some("suggest-words") => Dict::Suggest(Typos::new(words)),
                _ => Dict::Words(WordList::new(words, options(), def.file_type == 'S')),
            })]
        }
    })
}

pub type Context = (String, String, String);

/// Issue with its place in the file.
pub struct Problem {
    /// Byte offset in the text.
    pub start: usize,
    pub row: usize,
    pub col: usize,
    pub text: String,
    /// UTF-16 length in the source.
    pub len: usize,
    pub flagged: bool,
    /// Found by the word splitter, a detail of the JSON report.
    pub split: bool,
    /// `false` when the settings hide this kind of problem.
    pub reported: bool,
    /// Fixes, or the words that `report-simple` found.
    pub fixes: Vec<Suggestion>,
    /// Filled in on request.
    pub suggestions: Vec<Suggestion>,
    /// An unknown directive such as `cspell:wrods`.
    pub directive: bool,
    /// Text before the word, the word and the text after it.
    pub context: Option<Context>,
}

impl Problem {
    /// Has a known fix.
    pub fn fixed(&self) -> bool {
        self.fixes.iter().any(|f| f.fix)
    }
}

impl Checker {
    fn regex(&self, text: &str) -> Option<Arc<JsRegex>> {
        if let Some(r) = self.patterns.read().unwrap().get(text) {
            return r.clone();
        }
        let r = JsRegex::parse(text, "gim").map(Arc::new);
        self.patterns.write().unwrap().insert(text.to_owned(), r.clone());
        r
    }

    /// `resolvePatterns`
    fn resolve(&self, list: &[String], settings: &Settings) -> Vec<Arc<JsRegex>> {
        let find = |name: &str| {
            let name = name.to_lowercase();
            settings.patterns.iter().rev().find(|p| p.name == name)
        };
        let mut seen: FxHashSet<String> = FxHashSet::default();
        let mut out = vec![];
        for name in list {
            if !seen.insert(name.clone()) {
                continue;
            }
            match find(name) {
                None => out.extend(self.regex(name)),
                Some(p) if p.patterns.len() == 1 => out.extend(self.regex(&p.patterns[0])),
                Some(p) => {
                    let mut stack: Vec<String> = p.patterns.iter().rev().cloned().collect();
                    while let Some(n) = stack.pop() {
                        if !seen.insert(n.clone()) {
                            continue;
                        }
                        match find(&n) {
                            None => out.extend(self.regex(&n)),
                            Some(p) if p.patterns.len() == 1 => out.extend(self.regex(&p.patterns[0])),
                            Some(p) => stack.extend(p.patterns.iter().rev().cloned()),
                        }
                    }
                }
            }
        }
        out
    }

    pub fn setting_words(&self, kind: u8, words: &Words) -> Option<Arc<Dict>> {
        if words.is_empty() {
            return None;
        }
        let key = (kind, words.iter().map(|w| Arc::as_ptr(w) as usize).collect());
        cached(&self.words, key, || {
            self.keep.lock().unwrap().push((None, words.clone()));
            let list = words.iter().flat_map(|w| &w.list).map(String::as_str);
            Some(Arc::new(match kind {
                0 => Dict::Words(WordList::new(list, DictOptions::default(), true)),
                1 => Dict::ignore(list, true),
                2 => Dict::flag(list),
                _ => Dict::Suggest(Typos::new(list)),
            }))
        })
    }

    /// Dictionaries that the settings turn on, by name. The lists of the settings come last.
    pub fn dictionaries(&self, s: &Settings) -> Vec<Named> {
        let quiet = References::new(s.no_suggest_dictionaries.iter());
        let extra: Vec<String> = quiet.0.iter().filter(|(_, w)| w % 2 == 1).map(|(n, _)| n.clone()).collect();
        let refs = References::new(s.dictionaries.iter().chain(&extra));
        let mut defs: Vec<(&Arc<DictDef>, Option<bool>)> = vec![];
        for d in s.dictionary_definitions.iter().filter(|d| refs.enabled(&d.name) == Some(true)) {
            let item = (d, quiet.enabled(&d.name));
            match defs.iter_mut().find(|(o, _)| o.name == d.name) {
                Some(e) => *e = item,
                None => defs.push(item),
            }
        }
        let mut out = vec![];
        for (def, no_suggest) in defs {
            let mut n = Named { name: def.name.clone(), def: Some(def.clone()), ..Default::default() };
            if let Some(r) = bundled::SUGGESTION_DICTS.iter().find(|d| def.bundled_suggestions && d.0 == def.name) {
                n.dicts.push(Arc::new(Dict::BundledSuggest((r.1, r.2))));
            }
            if matches!(def.source, Source::Bundled) {
                n.bundled = bundled::dict_bit(&def.name).unwrap_or(0);
                n.no_suggest = no_suggest.or(def.no_suggest) == Some(true);
                out.push(n);
                continue;
            }
            let loaded = if def.name.starts_with("[in-document") {
                load_dict(def, no_suggest)
            } else {
                cached(&self.dicts, (Arc::as_ptr(def) as usize, no_suggest), || {
                    self.keep.lock().unwrap().push((Some(def.clone()), vec![]));
                    load_dict(def, no_suggest)
                })
            };
            match loaded {
                Ok(d) => n.dicts.extend(d),
                Err(e) => n.error = Some(e),
            }
            out.push(n);
        }
        let lists = [(0, "[words]", &s.words), (0, "[userWords]", &s.user_words), (1, "[ignoreWords]", &s.ignore_words), (2, "[flagWords]", &s.flag_words), (3, "[suggestWords]", &s.suggest_words)];
        out.extend(lists.into_iter().filter(|(_, name, w)| *name != "[userWords]" || !w.is_empty()).map(|(kind, name, w)| Named {
            name: name.into(),
            dicts: self.setting_words(kind, w).into_iter().collect(),
            groups: w.iter().map(|g| (kind, g.clone())).collect(),
            ..Default::default()
        }));
        out
    }

    pub fn collection(&self, s: &Settings, errors: &mut Vec<String>) -> Collection {
        let mut c = Collection { ignore_case: !s.case_sensitive.unwrap_or(false), compounds: s.allow_compound_words.unwrap_or(false), locale: s.language.as_deref().and_then(case_locale), ..Default::default() };
        for n in self.dictionaries(s) {
            c.bundled |= n.bundled;
            c.bundled_no_suggest |= if n.no_suggest { n.bundled } else { 0 };
            c.dicts.extend(n.dicts);
            errors.extend(n.error.map(|e| format!("Dictionary Error with ({}) {e}", n.name)));
        }
        c.sort();
        c
    }

    fn finish(&self, s: &Settings, ids: &[String]) -> Prepared {
        let mut errors = vec![];
        let dict = self.collection(s, &mut errors);
        let (transformer, failure) = Transformer::new(s).map_or_else(|e| (None, Some(e)), |t| (t, None));
        Prepared {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            enabled: s.enabled.unwrap_or(true),
            unknown_words: s.unknown_words.clone(),
            max_file_size: s.max_file_size.clone(),
            errors,
            dict,
            options: Options {
                min_word_length: s.min_word_length.unwrap_or(4),
                ignore_random_strings: s.ignore_random_strings.unwrap_or(true),
                min_random_length: s.min_random_length.unwrap_or(40),
                flag_words: s.flag_words.iter().flat_map(|w| w.list.iter().cloned()).collect(),
            },
            include: self.resolve(&s.include_reg_exp_list, s),
            ignore: self.resolve(&s.ignore_reg_exp_list, s),
            transformer,
            failure,
            max_problems: s.max_number_of_problems.unwrap_or(200),
            max_duplicates: s.max_duplicate_problems.unwrap_or(5),
            suggestion_changes: s.suggestion_num_changes.unwrap_or(3) as f64,
            suggestion_timeout: s.suggestions_timeout.unwrap_or(500) as u64,
            suggestion_count: s.num_suggestions.unwrap_or(5),
            validate_directives: s.validate_directives,
            about: About {
                language_id: id_set(&ids.join(",")).pop().unwrap_or_else(|| "*".into()),
                language: s.language.clone().unwrap_or_else(|| "en".into()),
                dictionaries: s.dictionaries.clone(),
            },
        }
    }

    fn file_settings(&self, config: &FileConfig, overrides: &[usize]) -> Settings {
        let mut s = config.settings.clone();
        for i in overrides {
            s.merge(&config.settings.overrides[*i].settings);
        }
        if self.locale.is_some() {
            s.language = self.locale.clone();
        }
        s
    }

    /// Settings of a file, before looking at its text.
    pub fn prepare(&self, config: &FileConfig, path: &str, detected: &[String]) -> (Arc<Prepared>, SettingsKey) {
        let overrides: Vec<usize> = config.overrides.iter().enumerate().filter(|(_, m)| m.matches(path)).map(|(i, _)| i).collect();
        let key = (config.id, overrides, detected.to_vec());
        let p = cached(&self.prepared, key.clone(), || {
            let mut s = self.file_settings(config, &key.1);
            let ids = self.language_ids(&s, detected);
            apply_language(&mut s, &ids);
            Arc::new(self.finish(&s, &ids))
        });
        (p, key)
    }

    fn language_ids(&self, s: &Settings, detected: &[String]) -> Vec<String> {
        match (&s.language_id, &self.language_id) {
            (Some(ids), _) => ids.clone(),
            (None, Some(id)) => vec![id.clone()],
            _ => detected.to_vec(),
        }
    }

    /// Checks a text. Directives in the text can change the settings.
    pub fn check(&self, config: &FileConfig, base: &(Arc<Prepared>, SettingsKey), text: &str, context: Option<usize>) -> (Vec<Problem>, Arc<Prepared>) {
        let mut prepared = base.0.clone();
        if let Some(doc) = indoc::settings(text) {
            let mut s = self.file_settings(config, &base.1.1);
            let ids = self.language_ids(&s, &base.1.2);
            s.merge(&doc);
            apply_language(&mut s, &ids);
            s.merge(&doc);
            prepared = Arc::new(self.finish(&s, &ids));
        }
        let problems = prepared.run(text, context, !Arc::ptr_eq(&prepared, &base.0));
        (problems, prepared)
    }
}

/// Numbers are never used twice, because `MEMO` outlives a checker.
static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static MEMO: RefCell<FxHashMap<usize, Memo>> = RefCell::default();
}

/// Drops what this thread remembers about words.
pub fn forget_words() {
    MEMO.with_borrow_mut(FxHashMap::clear);
}

/// Lines including their end: `\r\n`, `\n` or `\r`.
fn lines(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let b = text.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= b.len() {
            return None;
        }
        let start = at;
        at = match memchr::memchr2(b'\n', b'\r', &b[at..]) {
            None => b.len(),
            Some(i) => at + i + if b[at + i] == b'\r' && b.get(at + i + 1) == Some(&b'\n') { 2 } else { 1 },
        };
        Some((start, at))
    })
}

impl Prepared {
    /// Words that could replace an unknown word, and whether they are listed as its fix.
    pub fn suggest(&self, word: &str, count: usize) -> Vec<Suggestion> {
        let timeout = std::time::Duration::from_millis(self.suggestion_timeout);
        self.dict.close_words(word, &crate::suggest::Options { count, changes: self.suggestion_changes, timeout, ties: false })
    }

    /// Words that differ in one letter or so, for `report-simple`.
    fn simple(&self, word: &str) -> Vec<Suggestion> {
        let timeout = std::time::Duration::from_millis(100);
        let mut list = self.dict.close_words(word, &crate::suggest::Options { count: 1, changes: 1.8, timeout, ties: true });
        list.truncate(self.suggestion_count);
        list
    }

    fn run(&self, text: &str, context: Option<usize>, one_off: bool) -> Vec<Problem> {
        if one_off {
            return self.run_with(text, context, &mut Memo::default());
        }
        MEMO.with_borrow_mut(|m| self.run_with(text, context, m.entry(self.id).or_default()))
    }

    /// Adds the unknown directives of a text.
    pub fn directives(&self, text: &str, context: Option<usize>, problems: &mut Vec<Problem>) {
        let (mut row, mut seen) = (1, 0);
        let mut found = indoc::unknown(text);
        found.sort_by_key(|f| f.0);
        problems.extend(found.into_iter().map(|(start, word)| {
            row += memchr::memchr_iter(b'\n', &text.as_bytes()[seen..start]).count();
            seen = start;
            let row_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
            Problem {
                start,
                row,
                col: len16(&text[row_start..start]) + 1,
                context: context.map(|n| surroundings(text, row_start, start, (len16(word), len16(word)), n)),
                text: word.to_owned(),
                len: len16(word),
                flagged: false,
                split: false,
                reported: true,
                fixes: vec![],
                suggestions: indoc::similar(word),
                directive: true,
            }
        }));
        problems.sort_by_key(|p| p.start);
    }

    /// Places of a text that count, whole or in more than one line.
    fn ranges(&self, text: &str) -> Vec<(usize, usize)> {
        included_ranges(text, &self.include, &self.ignore, |r| !self.transformer.as_ref().is_some_and(|t| t.replaces() && t.replaces_all(&text[r.0..r.1])))
    }

    /// Places of a text that are checked, for each line.
    pub fn checked(&self, text: &str) -> Vec<(usize, usize)> {
        let ranges = self.ranges(text);
        let mut at = 0;
        let mut out = vec![];
        for (start, end) in lines(text) {
            at += ranges[at..].iter().take_while(|r| r.1 <= start).count();
            out.extend(ranges[at..].iter().take_while(|r| r.0 < end).map(|r| (r.0.max(start), r.1.min(end))).filter(|r| r.0 < r.1));
        }
        out
    }

    fn run_with(&self, text: &str, context: Option<usize>, memo: &mut Memo) -> Vec<Problem> {
        let ranges = self.ranges(text);
        let mut validator = Validator::new(&self.dict, &self.options, memo);
        let mut found: Vec<Issue> = vec![];
        let mut counts: FxHashMap<std::rc::Rc<str>, usize> = FxHashMap::default();
        let mut batch: Vec<Issue> = vec![];
        let mut at = 0;
        'all: for (start, end) in lines(text) {
            while at < ranges.len() && ranges[at].1 <= start {
                at += 1;
            }
            let mut i = at;
            while i < ranges.len() && ranges[i].0 < end {
                let (a, b) = (ranges[i].0.max(start), ranges[i].1.min(end));
                i += 1;
                if a >= b {
                    continue;
                }
                batch.clear();
                match &self.transformer {
                    None => validator.validate(&text[a..b], &mut batch),
                    Some(t) => {
                        let changed = t.apply(&text[a..b]);
                        validator.validate(&changed.text, &mut batch);
                        let mut places = changed.places(&text[a..b]);
                        batch.iter_mut().for_each(|i| (i.start, i.len) = places.origin(i.start, i.len));
                    }
                }
                for mut issue in batch.drain(..) {
                    let n = counts.entry(issue.text.clone()).or_default();
                    *n += 1;
                    if *n > self.max_duplicates {
                        continue;
                    }
                    issue.start += a;
                    found.push(issue);
                    if found.len() >= self.max_problems {
                        break 'all;
                    }
                }
            }
        }
        found.sort_by_key(|i| i.start);
        let (mut row, mut row_start, mut seen) = (1, 0, 0);
        let simple = self.unknown_words.as_deref() == Some("report-simple");
        let mut near: FxHashMap<std::rc::Rc<str>, Vec<Suggestion>> = FxHashMap::default();
        let mut out = Vec::with_capacity(found.len());
        for issue in found {
            for i in memchr::memchr_iter(b'\n', &text.as_bytes()[seen..issue.start]) {
                row += 1;
                row_start = seen + i + 1;
            }
            seen = issue.start;
            out.push(Problem {
                start: issue.start,
                row,
                col: len16(&text[row_start..issue.start]) + 1,
                context: context.map(|n| surroundings(text, row_start, issue.start, (len16(&issue.text), issue.len), n)),
                text: issue.text.to_string(),
                len: issue.len,
                flagged: issue.flagged,
                split: issue.split,
                reported: true,
                fixes: if simple && issue.fixes.is_empty() { near.entry(issue.text.clone()).or_insert_with(|| self.simple(&issue.text)).clone() } else { issue.fixes.to_vec() },
                suggestions: vec![],
                directive: false,
            });
        }
        out
    }
}

/// Text around an issue. The whole line for the largest `range`.
pub fn surroundings(text: &str, row_start: usize, start: usize, lens: (usize, usize), range: usize) -> Context {
    let (left, end, right) = around(text, row_start, start, lens, range);
    (text[left..start].to_owned(), text[start..end].to_owned(), text[end..right].to_owned())
}

/// Start of the context, end of the word and end of the context, see `extractContext.ts`.
/// `lens`: UTF-16 length of the word as shown, which counts for the context, and in the text.
pub fn around(text: &str, row_start: usize, start: usize, lens: (usize, usize), range: usize) -> (usize, usize, usize) {
    let row_end = text[row_start..].find('\n').map_or(text.len(), |n| row_start + n + 1);
    let after = |len: usize| {
        let mut units = 0;
        let word = text[start..row_end].chars().take_while(|c| {
            units += c.len_utf16();
            units <= len
        });
        start + word.map(char::len_utf8).sum::<usize>()
    };
    let (end, word_end) = (after(lens.0), after(lens.1));
    if range == usize::MAX {
        return (row_start, word_end, row_end);
    }
    let row = &text[..row_end];
    let (mut left, mut right) = (start, end);
    let prev = |i: usize| uni::char_before(&text[row_start..], i - row_start);
    let next = |i: usize| uni::char_at(row, i);
    // Cut out of a text as JavaScript sees it: characters of two units are neither letters nor marks.
    let is = |c: Option<char>, mask: u8| c.is_some_and(|c| c.len_utf16() == 1 && uni::is(c, mask));
    let size = |c: Option<char>| c.map_or(0, char::len_utf8);
    for _ in 0..range {
        left -= size(prev(left).filter(|c| *c == '\u{fe0f}'));
        left -= size(prev(left));
        right += size(next(right));
        right += size(next(right).filter(|c| *c == '\u{fe0f}'));
    }
    for _ in 0..range / 2 {
        let mark = if is(prev(left), uni::M) { size(prev(left)) } else { 0 };
        if !is(prev(left - mark), uni::L) {
            break;
        }
        left -= mark + size(prev(left - mark));
    }
    for _ in 0..range / 2 {
        if !is(next(right), uni::L) {
            break;
        }
        right += size(next(right));
        right += size(next(right).filter(|c| is(Some(*c), uni::M)));
    }
    let before = text[left..start].trim_start_matches(uni::is_js_space);
    let after = text[end..right].trim_end_matches(uni::is_js_space);
    (start - before.len(), word_end, word_end.max(end + after.len()))
}
