//! Settings model: parsing of `cspell.json` values and the merge rules of `CSpellSettingsServer.ts`.
use crate::paths::{self, PathText};
use crate::glob::GlobDef;
use crate::uni::{Lang, case_locale};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Words of one configuration file.
#[derive(Debug)]
pub struct WordGroup {
    pub list: Vec<String>,
    pub file: PathBuf,
}

pub type Words = Vec<Arc<WordGroup>>;

#[derive(Debug)]
pub struct Pattern {
    pub name: String,
    pub patterns: Vec<String>,
}

/// Where the words of a dictionary come from.
#[derive(Debug, Clone)]
pub enum Source {
    Bundled,
    File(PathBuf),
    Inline { words: Option<Vec<String>>, flag: Option<Vec<String>>, ignore: Option<Vec<String>>, suggest: Option<Vec<String>> },
    Empty,
}

#[derive(Debug, Clone)]
pub struct DictDef {
    pub name: String,
    pub source: Source,
    /// Also uses the suggestions of this name in the binary.
    pub bundled_suggestions: bool,
    /// `S`, `C`, `W` or `T`.
    pub file_type: char,
    pub kind: Option<String>,
    pub no_suggest: Option<bool>,
    /// New words of the project go here.
    pub add_words: bool,
    pub ignore_forbidden: bool,
    pub use_compounds: bool,
    pub non_strict: bool,
    pub rep_map: Vec<(String, String)>,
    pub locale: Option<Lang>,
    /// `dictionaryInformation`: the language, and which mistakes are likely.
    pub information: Option<Value>,
    /// Configuration file of the definition.
    pub file: PathBuf,
}

#[derive(Debug)]
pub struct Override {
    pub filename: Vec<GlobDef>,
    pub settings: Settings,
}

#[derive(Debug)]
pub struct LanguageSetting {
    pub language_id: Option<String>,
    pub locale: Option<String>,
    pub settings: Settings,
}

/// The `cache` setting; the last configuration file that has one decides.
#[derive(Default, Clone, Debug)]
pub struct CacheSettings {
    pub enabled: Option<bool>,
    pub location: Option<PathBuf>,
    pub metadata: Option<bool>,
}

/// Output of a run: the usual text, or the JSON report with its own settings.
#[derive(Clone, Debug, PartialEq)]
pub enum Reporter {
    Default,
    Json(Value),
    /// Module or file, the folder to find it from, and its settings.
    Script(String, PathBuf, Value),
}

impl Reporter {
    pub fn new(name: &str, dir: &Path, settings: Value) -> Reporter {
        match name {
            "default" => Reporter::Default,
            n if n.contains("@cspell/cspell-json-reporter") => Reporter::Json(settings),
            _ => Reporter::Script(name.to_owned(), dir.to_owned(), settings),
        }
    }
}

/// Item of `substitutions`.
#[derive(Clone, Debug, PartialEq)]
pub enum Substitution {
    Name(String),
    Pair(String, String),
}

/// Name and pairs of `substitutionDefinitions`.
pub type Substitutions = (String, Vec<(String, String)>);

#[derive(Default, Clone, Debug)]
pub struct Settings {
    pub version_0_1: bool,
    pub language: Option<String>,
    pub language_id: Option<Vec<String>>,
    pub enabled: Option<bool>,
    pub case_sensitive: Option<bool>,
    pub allow_compound_words: Option<bool>,
    pub min_word_length: Option<usize>,
    pub max_number_of_problems: Option<usize>,
    pub max_duplicate_problems: Option<usize>,
    pub num_suggestions: Option<usize>,
    pub suggestion_num_changes: Option<usize>,
    pub suggestions_timeout: Option<usize>,
    pub ignore_random_strings: Option<bool>,
    pub min_random_length: Option<usize>,
    pub unknown_words: Option<String>,
    pub use_gitignore: Option<bool>,
    pub gitignore_root: Option<Vec<PathBuf>>,
    pub enable_glob_dot: Option<bool>,
    pub fail_fast: Option<bool>,
    pub max_file_size: Option<String>,
    pub no_config_search: Option<bool>,
    pub validate_directives: Option<bool>,
    pub load_default_configuration: Option<bool>,
    pub preset_git: Option<bool>,
    pub preset_worktrees: Option<bool>,
    pub override_globs_match_files_only: Option<bool>,
    pub words: Words,
    pub user_words: Words,
    pub flag_words: Words,
    pub ignore_words: Words,
    pub suggest_words: Words,
    pub ignore_reg_exp_list: Vec<String>,
    pub include_reg_exp_list: Vec<String>,
    pub patterns: Vec<Arc<Pattern>>,
    pub dictionaries: Vec<String>,
    pub no_suggest_dictionaries: Vec<String>,
    pub dictionary_definitions: Vec<Arc<DictDef>>,
    pub language_settings: Vec<Arc<LanguageSetting>>,
    pub overrides: Vec<Arc<Override>>,
    pub files: Vec<GlobDef>,
    pub ignore_paths: Vec<GlobDef>,
    pub substitutions: Vec<Substitution>,
    pub substitution_definitions: Vec<Arc<Substitutions>>,
    /// Names, and whether they are on.
    pub soft_word_breaks: Vec<(String, bool)>,
    pub soft_word_break_definitions: Vec<(String, Vec<String>)>,
    pub use_intl_word_segmentation: Option<bool>,
    pub cache: Option<CacheSettings>,
    pub reporters: Option<Vec<Reporter>>,
    /// Configuration files these settings come from.
    pub sources: Vec<PathBuf>,
    /// Hashes of settings that programs made: their files alone do not say what they are.
    pub computed: Vec<u64>,
    /// Problems found while loading, reported as configuration errors.
    pub errors: Vec<String>,
    /// Settings that are read but have no effect here.
    pub unsupported: Vec<String>,
}

fn extend_unique<T: Clone + PartialEq>(left: &mut Vec<T>, right: &[T]) {
    for r in right {
        if !left.contains(r) {
            left.push(r.clone());
        }
    }
}

fn extend_unique_arc<T>(left: &mut Vec<Arc<T>>, right: &[Arc<T>]) {
    for r in right {
        if !left.iter().any(|l| Arc::ptr_eq(l, r)) {
            left.push(r.clone());
        }
    }
}

/// `{ ...left, ...right }`
fn extend_map<T: Clone>(left: &mut Vec<(String, T)>, right: &[(String, T)]) {
    for r in right {
        match left.iter_mut().find(|l| l.0 == r.0) {
            Some(l) => l.1 = r.1.clone(),
            None => left.push(r.clone()),
        }
    }
}

fn extend_words(left: &mut Words, right: &Words) {
    extend_unique_arc(left, right);
}

impl Settings {
    /// Applies `right` on top of these settings.
    pub fn merge(&mut self, right: &Settings) {
        macro_rules! take { ($($f:ident),*) => { $(if right.$f.is_some() { self.$f = right.$f.clone(); })* } }
        take!(
            language, language_id, enabled, case_sensitive, allow_compound_words, min_word_length, max_number_of_problems, max_duplicate_problems,
            num_suggestions, suggestion_num_changes, suggestions_timeout,
            ignore_random_strings, min_random_length, unknown_words, use_gitignore, gitignore_root, enable_glob_dot, fail_fast, max_file_size,
            no_config_search, validate_directives, load_default_configuration, preset_git, preset_worktrees, override_globs_match_files_only, use_intl_word_segmentation, cache, reporters
        );
        self.substitutions.extend(right.substitutions.iter().cloned());
        extend_unique_arc(&mut self.substitution_definitions, &right.substitution_definitions);
        extend_map(&mut self.soft_word_breaks, &right.soft_word_breaks);
        extend_map(&mut self.soft_word_break_definitions, &right.soft_word_break_definitions);
        extend_words(&mut self.words, &right.words);
        extend_words(&mut self.user_words, &right.user_words);
        extend_words(&mut self.flag_words, &right.flag_words);
        extend_words(&mut self.ignore_words, &right.ignore_words);
        extend_words(&mut self.suggest_words, &right.suggest_words);
        extend_unique(&mut self.ignore_reg_exp_list, &right.ignore_reg_exp_list);
        if !right.include_reg_exp_list.is_empty() {
            self.include_reg_exp_list = right.include_reg_exp_list.clone();
        }
        extend_unique_arc(&mut self.patterns, &right.patterns);
        extend_unique(&mut self.dictionaries, &right.dictionaries);
        extend_unique(&mut self.no_suggest_dictionaries, &right.no_suggest_dictionaries);
        extend_unique_arc(&mut self.dictionary_definitions, &right.dictionary_definitions);
        self.language_settings.extend(right.language_settings.iter().cloned());
        extend_unique(&mut self.files, &right.files);
        // Only two files of version 0.1 replace these lists.
        self.version_0_1 &= right.version_0_1;
        if self.version_0_1 {
            if !right.ignore_paths.is_empty() {
                self.ignore_paths = right.ignore_paths.clone();
            }
            if !right.overrides.is_empty() {
                self.overrides = right.overrides.clone();
            }
        } else {
            extend_unique(&mut self.ignore_paths, &right.ignore_paths);
            extend_unique_arc(&mut self.overrides, &right.overrides);
        }
        extend_unique(&mut self.sources, &right.sources);
        extend_unique(&mut self.computed, &right.computed);
        extend_unique(&mut self.errors, &right.errors);
        extend_unique(&mut self.unsupported, &right.unsupported);
    }
}

/// Location used to resolve relative values of a configuration file.
pub struct Origin<'a> {
    pub file: &'a Path,
    pub glob_root: String,
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
        _ => vec![],
    }
}

fn pair(v: &Value) -> Option<(String, String)> {
    Some((v.get(0)?.as_str()?.to_owned(), v.get(1)?.as_str()?.to_owned()))
}

fn words(v: &Value, origin: &Origin) -> Words {
    let list = strings(v);
    if list.is_empty() { vec![] } else { vec![Arc::new(WordGroup { list, file: origin.file.to_owned() })] }
}

fn globs(v: &Value, origin: &Origin) -> Vec<GlobDef> {
    let source = Some(std::sync::Arc::from(&*origin.file.text()));
    let one = |v: &Value| match v {
        Value::String(s) => Some(GlobDef { glob: s.clone(), root: Some(origin.glob_root.clone()), source: source.clone() }),
        Value::Object(o) => {
            Some(GlobDef { glob: o.get("glob")?.as_str()?.to_owned(), root: o.get("root").and_then(Value::as_str).map(str::to_owned), source: source.clone() })
        }
        _ => None,
    };
    match v {
        Value::Array(a) => a.iter().filter_map(one).collect(),
        v => one(v).into_iter().collect(),
    }
}

fn definition(v: &Value, origin: &Origin) -> Option<DictDef> {
    let get = |k: &str| v.get(k).filter(|x| !x.is_null());
    let text = |k: &str| get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let inline = ["words", "flagWords", "ignoreWords", "suggestWords"].iter().any(|k| get(k).is_some());
    let list = |k: &str| get(k).map(strings);
    let mut name = text("name").map(str::to_owned);
    let source = if get("embedded").is_some() {
        Source::Bundled
    } else if inline {
        Source::Inline { words: list("words"), flag: list("flagWords"), ignore: list("ignoreWords"), suggest: list("suggestWords") }
    } else {
        let path = [text("path"), text("file")].into_iter().flatten().collect::<Vec<_>>().join("/");
        if path.is_empty() {
            Source::Empty
        } else {
            name = name.or_else(|| paths::slashes(&path).rsplit('/').next().map(str::to_owned));
            Source::File(resolve_path(&path, origin.file.parent().unwrap_or(Path::new("/"))))
        }
    };
    let mut rep_map: Vec<(String, String)> = get("repMap")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(pair).collect())
        .unwrap_or_default();
    let flag = |k: &str| get(k).and_then(Value::as_bool);
    // Letters that are skipped, such as optional accents.
    let skip = get("dictionaryInformation").and_then(|d| d.get("ignore")?.as_str()).unwrap_or("");
    rep_map.extend(skip.split('|').flat_map(expand_letters).map(|c| (c.to_string(), String::new())));
    Some(DictDef {
        name: name?,
        source,
        bundled_suggestions: get("embeddedSuggestions").is_some(),
        file_type: text("type").and_then(|t| t.chars().next()).filter(|t| "SCWT".contains(*t)).unwrap_or('S'),
        kind: text("kind").map(str::to_owned),
        no_suggest: flag("noSuggest"),
        add_words: flag("addWords").unwrap_or(false),
        ignore_forbidden: flag("ignoreForbiddenWords").unwrap_or(false),
        use_compounds: flag("useCompounds").unwrap_or(false),
        non_strict: flag("supportNonStrictSearches").unwrap_or(true),
        rep_map,
        file: origin.file.to_owned(),
        information: get("dictionaryInformation").cloned(),
        locale: get("dictionaryInformation").and_then(|d| case_locale(d.get("locale")?.as_str()?)),
    })
}

/// Letters of a set such as `a-z.`.
pub fn expand_letters(set: &str) -> Vec<char> {
    let mut out: Vec<char> = vec![];
    let mut range = false;
    let mut last = None;
    for c in set.chars() {
        if let Some(from) = last.filter(|_| range) {
            out.extend(from..=c);
            range = false;
        }
        if c == '-' && last.is_some() {
            range = true;
            continue;
        }
        out.push(c);
        last = Some(c);
    }
    if range {
        out.push('-');
    }
    out
}

/// Joins a path from a configuration file with the folder of that file.
pub fn resolve_path(path: &str, dir: &Path) -> PathBuf {
    if path.starts_with(crate::config::VIRTUAL) {
        return path.into();
    }
    let path = path.replace("${cwd}", &paths::cwd().unwrap_or_default());
    let path = expand_env(&path);
    let path = match (path.strip_prefix('~'), paths::home()) {
        (Some(rest), Some(home)) => format!("{}{rest}", home.text()),
        _ => path,
    };
    let path = path.strip_prefix("file://").map(|p| paths::from_address(p).to_owned()).unwrap_or(path);
    crate::glob::normalize(&dir.join(path))
}

/// `${env:NAME}` placeholders.
fn expand_env(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("${env:") {
        let Some(end) = rest[at..].find('}') else { break };
        out += &rest[..at];
        out += &std::env::var(&rest[at + 6..at + end]).unwrap_or_default();
        rest = &rest[at + end + 1..];
    }
    out + rest
}

pub fn parse(v: &Value, origin: &Origin) -> Settings {
    let mut s = Settings::default();
    let Some(map) = v.as_object() else { return s };
    let uint = |v: &Value| v.as_u64().map(|n| n as usize).or_else(|| v.as_f64().map(|f| f.max(0.0) as usize));
    for (key, v) in map {
        match key.as_str() {
            "version" => s.version_0_1 = v.as_str() == Some("0.1") || v.as_f64() == Some(0.1),
            "language" => s.language = v.as_str().map(str::to_owned),
            "languageId" => s.language_id = Some(strings(v)).filter(|l| !l.is_empty()),
            "enabled" => s.enabled = v.as_bool(),
            "caseSensitive" => s.case_sensitive = v.as_bool(),
            "allowCompoundWords" => s.allow_compound_words = v.as_bool(),
            "minWordLength" => s.min_word_length = uint(v),
            "maxNumberOfProblems" => s.max_number_of_problems = uint(v),
            "maxDuplicateProblems" => s.max_duplicate_problems = uint(v),
            "numSuggestions" => s.num_suggestions = uint(v),
            "suggestionNumChanges" => s.suggestion_num_changes = uint(v),
            "suggestionsTimeout" => s.suggestions_timeout = uint(v),
            "ignoreRandomStrings" => s.ignore_random_strings = v.as_bool(),
            "minRandomLength" => s.min_random_length = uint(v),
            "unknownWords" => s.unknown_words = v.as_str().map(str::to_owned),
            "useGitignore" => s.use_gitignore = v.as_bool(),
            "gitignoreRoot" => {
                let dir = origin.file.parent().unwrap_or(Path::new("/"));
                s.gitignore_root = Some(strings(v).iter().map(|p| resolve_path(p, dir)).collect());
            }
            "enableGlobDot" => s.enable_glob_dot = v.as_bool(),
            "failFast" => s.fail_fast = v.as_bool(),
            "maxFileSize" => s.max_file_size = v.as_str().map(str::to_owned).or_else(|| v.as_u64().map(|n| n.to_string())),
            "noConfigSearch" => s.no_config_search = v.as_bool(),
            "validateDirectives" => s.validate_directives = v.as_bool(),
            "loadDefaultConfiguration" => s.load_default_configuration = v.as_bool(),
            "ignorePathPresets" => {
                s.preset_git = v.get("git").and_then(Value::as_bool);
                s.preset_worktrees = v.get("nestedWorktrees").and_then(Value::as_bool);
            }
            "features" => s.override_globs_match_files_only = v.get("overrideGlobsMatchFilesOnly").and_then(Value::as_bool),
            "words" => s.words = words(v, origin),
            "userWords" => s.user_words = words(v, origin),
            "flagWords" => s.flag_words = words(v, origin),
            "ignoreWords" => s.ignore_words = words(v, origin),
            "suggestWords" => s.suggest_words = words(v, origin),
            "ignoreRegExpList" => s.ignore_reg_exp_list = strings(v),
            "includeRegExpList" => s.include_reg_exp_list = strings(v),
            "patterns" => {
                s.patterns = v
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some(Arc::new(Pattern { name: p.get("name")?.as_str()?.to_lowercase(), patterns: strings(p.get("pattern")?) })))
                    .collect()
            }
            "dictionaries" => s.dictionaries = strings(v),
            "noSuggestDictionaries" => s.no_suggest_dictionaries = strings(v),
            "dictionaryDefinitions" => {
                s.dictionary_definitions = v.as_array().into_iter().flatten().filter_map(|d| definition(d, origin).map(Arc::new)).collect()
            }
            "languageSettings" => {
                s.language_settings = v
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|l| {
                        let join = |k: &str| l.get(k).map(strings).filter(|a| !a.is_empty()).map(|a| a.join(","));
                        let mut settings = parse(l, origin);
                        settings.language_id = None;
                        Arc::new(LanguageSetting { language_id: join("languageId"), locale: join("locale").or_else(|| join("local")), settings })
                    })
                    .collect()
            }
            "overrides" => {
                s.overrides = v
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| {
                        let filename = o.get("filename").map(|f| globs(f, origin)).unwrap_or_default();
                        Arc::new(Override { filename, settings: parse(o, origin) })
                    })
                    .collect()
            }
            "files" => s.files = globs(v, origin),
            "ignorePaths" => s.ignore_paths = globs(v, origin),
            "cache" => {
                let dir = origin.file.parent().unwrap_or(Path::new("/"));
                s.cache = v.is_object().then(|| CacheSettings {
                    enabled: v["useCache"].as_bool(),
                    location: v["cacheLocation"].as_str().map(|p| resolve_path(p, dir)),
                    metadata: v["cacheStrategy"].as_str().map(|s| s == "metadata"),
                });
            }
            "reporters" => {
                let dir = origin.file.parent().unwrap_or(Path::new("/"));
                let one = |r: &Value| Reporter::new(r.as_str().or_else(|| r.get(0)?.as_str()).unwrap_or("?"), dir, r.get(1).cloned().unwrap_or(Value::Null));
                s.reporters = v.as_array().map(|a| a.iter().map(one).collect());
            }
            "substitutions" => s.substitutions = v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(|n| Substitution::Name(n.to_owned())).or_else(|| pair(x).map(|(a, b)| Substitution::Pair(a, b)))).collect(),
            "substitutionDefinitions" => {
                let one = |d: &Value| Some(Arc::new((d["name"].as_str()?.to_owned(), d["entries"].as_array()?.iter().filter_map(pair).collect())));
                s.substitution_definitions = v.as_array().into_iter().flatten().filter_map(one).collect();
            }
            "softWordBreaks" => s.soft_word_breaks = v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_bool().unwrap_or(false))).collect(),
            "softWordBreakDefinitions" => s.soft_word_break_definitions = v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), strings(v))).collect(),
            "useIntlWordSegmentation" => s.use_intl_word_segmentation = v.as_bool(),
            "vfs" => v.as_object().into_iter().flatten().for_each(|(url, file)| crate::config::add_virtual(url, file)),
            "parser" | "plugins" => {
                let empty = v.is_null() || v == &Value::Bool(false) || v.as_array().is_some_and(Vec::is_empty);
                if !empty {
                    s.unsupported.push(key.clone());
                }
            }
            _ => {}
        }
    }
    s
}
