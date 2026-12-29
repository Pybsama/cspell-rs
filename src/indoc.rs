//! In-document directives such as `cspell:ignore foo`, see `InDocSettings.ts`.
use crate::dict::Suggestion;
use crate::settings::{DictDef, Settings, Source};
use crate::suggest::{Collector, Options};
use crate::trie::Trie;
use crate::uni::{is_js_space, trim};
use regex::Regex;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?-u:\b)(?:spell-?checker|c?spell)::?([^\n\r\x{2028}\x{2029}]*)"));
static LOCAL_WORDS: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u:\b)(LocalWords:?[^\n\r\x{2028}\x{2029}]*)"));
static LOCALE_END: LazyLock<Regex> = LazyLock::new(|| re(r"[^A-Za-z0-9_\s,-]|--"));

#[derive(Clone, Copy)]
enum Action {
    Compound,
    CaseSensitive,
    Nothing,
    Words,
    Ignore,
    Flag,
    IgnoreRegExp,
    IncludeRegExp,
    Locale,
    Dictionaries,
}

static PARSERS: LazyLock<Vec<(Regex, bool, Action)>> = LazyLock::new(|| {
    // The flag marks patterns that must not be followed by a dash.
    [
        (r"(?:enable|disable)(?:allow)?CompoundWords\b", true, Action::Compound),
        (r"(?:enable|disable)CaseSensitive\b", true, Action::CaseSensitive),
        (r"enable\b", true, Action::Nothing),
        (r"disable(?:-line|-next(?:-line)?)?\b", true, Action::Nothing),
        (r"words?\b", true, Action::Words),
        (r"ignore(?:-?words?)?\b", true, Action::Ignore),
        (r"(?:flag|forbid)(?:-?words?)?\b", true, Action::Flag),
        (r"ignore_?Reg_?Exp\s+.+$", false, Action::IgnoreRegExp),
        (r"include_?Reg_?Exp\s+.+$", false, Action::IncludeRegExp),
        (r"locale?\b", true, Action::Locale),
        (r"language\s\b", true, Action::Locale),
        (r"dictionar(?:y|ies)\b", true, Action::Dictionaries),
    ]
    .into_iter()
    .map(|(p, dash, a)| (re(&format!("^(?i){p}").replace(r"\b", r"(?-u:\b)")), dash, a))
    .collect()
});

/// The `\b(?!-)` tail lets optional parts of the pattern be dropped until no dash follows.
fn applies(rule: &Regex, no_dash: bool, text: &str) -> bool {
    let Some(m) = rule.find(text) else { return false };
    if !no_dash || !text[m.end()..].starts_with('-') {
        return true;
    }
    false
}

fn split_words(text: &str) -> Vec<String> {
    text.split(|c| is_js_space(c) || c == ',' || c == ';').skip(1).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

fn regexp(text: &str) -> Option<String> {
    let rest = text.trim_start_matches(|c| !is_js_space(c));
    let rest = trim(rest);
    static SLASHED: LazyLock<Regex> = LazyLock::new(|| re(r"/.*/[gimuy]*"));
    static BARE: LazyLock<Regex> = LazyLock::new(|| re(r"((?:[^\s]|\\ )+)"));
    let m = SLASHED.find(rest).or_else(|| BARE.find(rest))?;
    Some(m.as_str().to_owned())
}

/// Cheap test used to skip files without directives.
fn may_have_directives(text: &str) -> bool {
    let b = text.as_bytes();
    memchr::memchr2_iter(b'l', b'L', b).any(|i| {
        let spell = i >= 1 && b[i - 1].eq_ignore_ascii_case(&b'l') && i >= 4 && b[i - 4..i - 1].eq_ignore_ascii_case(b"spe");
        spell || b[i..].starts_with(b"LocalWords")
    })
}

/// Directives that nobody understands, with the place of their name.
pub fn unknown(text: &str) -> Vec<(usize, &str)> {
    if !may_have_directives(text) {
        return vec![];
    }
    let local = LOCAL_WORDS.find_iter(text).filter_map(|m| DIRECTIVE.captures_at(&text[..m.end()], m.start()));
    let found = DIRECTIVE.captures_iter(text).chain(local).filter_map(|c| {
        let m = c.get(1).unwrap();
        let directive = trim(m.as_str());
        let name = directive.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-').map_or(directive, |i| &directive[..i]);
        let known = directive.starts_with("LocalWords:") || PARSERS.iter().any(|(rule, no_dash, _)| applies(rule, *no_dash, directive));
        let start = m.start() + (m.as_str().len() - m.as_str().trim_start_matches(is_js_space).len());
        (!name.is_empty() && !known).then_some((start, name))
    });
    found.collect()
}

/// Directives that could have been meant.
pub fn similar(name: &str) -> Vec<Suggestion> {
    const PREFERRED: [&str; 12] =
        ["enable", "disable", "disable-line", "disable-next-line", "words", "ignore", "forbid", "locale", "dictionary", "dictionaries", "enableCaseSensitive", "disableCaseSensitive"];
    const OTHERS: [&str; 19] = [
        "disable-next", "word", "ignoreWord", "ignoreWords", "ignore-word", "ignore-words", "includeRegExp", "ignoreRegExp", "local", "language", "forbidWord", "forbid-word", "flag", "flagWord", "flag-word",
        "enableCompoundWords", "enableAllowCompoundWords", "disableCompoundWords", "disableAllowCompoundWords",
    ];
    static NAMES: LazyLock<Trie> = LazyLock::new(|| Trie::from_words(PREFERRED.into_iter().chain(OTHERS)));
    let options = Options { count: 10, changes: 5.0, timeout: Duration::from_secs(1), ties: false };
    let mut close = Collector::new(name, &options, &|_| true, None);
    close.search(&NAMES, false);
    let close = close.finish().into_iter().map(|c| c.word).filter(|w| w != "local");
    close.chain(PREFERRED.map(str::to_owned)).take(8).map(|word| Suggestion { word, adjusted: None, fix: false }).collect()
}

pub fn settings(text: &str) -> Option<Settings> {
    if !may_have_directives(text) {
        return None;
    }
    let mut s = Settings::default();
    let (mut words, mut flag, mut ignore) = (vec![], vec![], vec![]);
    let mut any = false;
    let found = DIRECTIVE.captures_iter(text).chain(LOCAL_WORDS.captures_iter(text));
    for text in found.map(|c| trim(c.get(1).unwrap().as_str())) {
        if text.starts_with("LocalWords:") {
            words.extend(split_words(&text["localwords:".len() - 1..].replacen(':', " ", 1)));
            any = true;
            continue;
        }
        for (rule, no_dash, action) in PARSERS.iter() {
            if !applies(rule, *no_dash, text) {
                continue;
            }
            let on = text.as_bytes()[0].eq_ignore_ascii_case(&b'e');
            any = true;
            match action {
                Action::Nothing => {}
                Action::Compound => s.allow_compound_words = Some(on),
                Action::CaseSensitive => s.case_sensitive = Some(on),
                Action::Words => words.extend(split_words(text)),
                Action::Ignore => ignore.extend(split_words(text)),
                Action::Flag => flag.extend(split_words(text)),
                Action::IgnoreRegExp => s.ignore_reg_exp_list.extend(regexp(text)),
                Action::IncludeRegExp => s.include_reg_exp_list.extend(regexp(text)),
                Action::Locale => {
                    let end = LOCALE_END.find(text).map_or(text.len(), |m| m.start());
                    static NAME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)^[a-z][a-z0-9_-]{0,16}[a-z0-9]$"));
                    let list: Vec<&str> =
                        text[..end].split(|c| is_js_space(c) || c == ',').filter(|p| !p.is_empty()).skip(1).take_while(|l| NAME.is_match(l)).collect();
                    if !list.is_empty() {
                        s.language = Some(list.join(","));
                    }
                }
                Action::Dictionaries => s.dictionaries.extend(
                    text.split(|c| is_js_space(c) || c == ',').skip(1).filter(|d| !d.is_empty()).map(str::to_owned),
                ),
            }
            break;
        }
    }
    if !any {
        return None;
    }
    if !words.is_empty() || !flag.is_empty() || !ignore.is_empty() {
        const NAME: &str = "[in-document-dict]";
        let some = |l: Vec<String>| Some(l).filter(|l| !l.is_empty());
        s.dictionaries.push(NAME.to_owned());
        s.dictionary_definitions.push(Arc::new(DictDef {
            name: NAME.to_owned(),
            source: Source::Inline { words: some(words), flag: some(flag), ignore: some(ignore), suggest: None },
            bundled_suggestions: false,
            file_type: 'S',
            kind: None,
            add_words: false,
            no_suggest: None,
            ignore_forbidden: false,
            use_compounds: false,
            non_strict: true,
            rep_map: vec![],
            locale: None,
            information: None,
            file: Default::default(),
        }));
    }
    Some(s)
}
